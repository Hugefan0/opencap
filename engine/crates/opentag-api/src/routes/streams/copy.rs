//! `copy_of`: a built-in output of the node as a stream of the project (RFC 0006 §8). `GET /streams/_copy` says what would be
//! made and what it would not do as the original does, `POST /streams` with `copy_of` makes it. The copy is disabled and
//! the original goes on; the answer says how one is switched for the other.

use axum::extract::State;
use axum::http::{header, StatusCode};
use serde_json::{json, Value};

use opentag_core::config::loader::load_revision;
use opentag_core::config::streams::StreamSpec;
use opentag_core::config::Permission;
use opentag_streams::copy::{self, Over, Part, Plan, Refused};

use crate::answer::{self, Answer, Problem};
use crate::extract::{Caller, Edit};
use crate::params::Params;
use crate::state::App;
use crate::work::blocking;

/// The body of a copy: these keys and no other, so nobody thinks that a `trigger` next to `copy_of` counts.
struct Asked {
    /// `_default`.
    copy_of: String,
    /// The id of the new stream; without one it gets the first free `mqtt-copy`.
    id: Option<String>,
    name: Option<String>,
    /// A device of the part that is copied; needed when the devices send in different ways.
    device: Option<String>,
    /// The MQTT connection the copy sends over; without one the one that has the address and login of the original.
    connection: Option<String>,
}

impl Asked {
    fn of(body: &Value) -> Result<Self, Problem> {
        const KEYS: [&str; 5] = ["copy_of", "id", "name", "device", "connection"];
        let keys = body.as_object().into_iter().flat_map(|body| body.keys());
        if let Some(key) = keys.into_iter().find(|key| !KEYS.contains(&key.as_str())) {
            let text =
                format!("unknown field `{key}`: a copy takes {}; change the stream after it is made", KEYS.join(", "));
            return Err(Problem::invalid(&["body", key], text));
        }
        let text = |key: &str| match body.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(Problem::invalid(&["body", key], format!("{key} must be a text"))),
        };
        let copy_of =
            text("copy_of")?.ok_or_else(|| Problem::invalid(&["body", "copy_of"], "copy_of names no output"))?;
        let (id, name, device) = (text("id")?, text("name")?, text("device")?);
        Ok(Self { copy_of, id, name, device, connection: text("connection")? })
    }
}

const SWITCH: &str = "The copy is disabled and the built-in output goes on as before. To change over: set publish.enabled to \
                      false for the copied devices (PATCH /api/v1/devices/{id}, or \"Publish data\" in the device's publish \
                      settings), enable the stream, and reload once. While both run, subscribers get every message twice.";

fn refused(at: &str) -> impl Fn(Refused) -> Problem + '_ {
    move |no: Refused| Problem::invalid(&[at, no.field], no.why)
}

fn planned(app: &App, at: &str, copy_of: &str, connection: Option<&str>) -> Result<(String, Plan), Problem> {
    copy::check_source(copy_of).map_err(refused(at))?;
    let (revision, loaded) = load_revision(app.reader()?.dir()).map_err(|why| {
        Problem::new(StatusCode::CONFLICT, format!("the configuration on disk cannot be loaded: {why}"))
    })?;
    Ok((revision, copy::plan(&loaded, connection).map_err(refused(at))?))
}

/// `?copy_of=_default&connection=`: the streams a copy would be, one for each way the devices send, with their differences.
pub(super) async fn plan(State(app): State<App>, params: Params) -> Answer {
    let made = blocking("the plan of the copy", move || {
        let of = params.get("copy_of").unwrap_or(copy::DEFAULT);
        planned(&app, "query", of, params.get("connection").filter(|name| !name.is_empty()))
    });
    let (revision, plan) = made.await??;
    let mut plan = copy::to_json(&plan);
    (plan["note"], plan["revision"]) = (json!(SWITCH), json!(revision));
    answer::revised(plan)
}

pub(super) async fn create(caller: Caller, app: App, edit: Edit, body: Value) -> Answer {
    let asked = Asked::of(&body)?;
    let made = blocking("the plan of the copy", move || {
        let (_, plan) = planned(&app, "body", &asked.copy_of, asked.connection.as_deref())?;
        let part = plan.part(asked.device.as_deref()).map_err(refused("body"))?;
        let mut stream = part.stream.clone();
        stream.id = asked.id.unwrap_or(stream.id);
        stream.name = asked.name.or(stream.name);
        let told = told(&plan, part);
        Ok::<_, Problem>((stream, plan.over, told))
    });
    let (stream, over, told) = made.await??;
    if over.new.is_some() && !caller.role.has(Permission::NodeSettings) {
        let text = "no connection of the node has the address and login of the built-in MQTT output, and making one needs the \
                    permission node.settings: have one made, or name another in \"connection\"";
        return Err(Problem::because(StatusCode::FORBIDDEN, "role", text));
    }
    let place = format!("/api/v1/streams/{}", stream.id);
    let stream = json!(stream);
    let done = edit.run("the change", move |writer, audit, actor, if_match| match over {
        Over { name, new: Some(connection) } => {
            writer.create_stream_and_connection(audit, actor, &stream, (&name, &connection), if_match)
        }
        Over { new: None, .. } => writer.create_item::<StreamSpec>(audit, actor, &stream, if_match),
    });
    let mut body = done.await?.body();
    body["copy"] = told;
    let mut answer = answer::revised(body)?;
    *answer.status_mut() = StatusCode::CREATED;
    answer::put_header(&mut answer, header::LOCATION, &place);
    Ok(answer)
}

/// What the answer says about the copy next to what every edit answers.
fn told(plan: &Plan, part: &Part) -> Value {
    json!({
        "copy_of": copy::DEFAULT, "devices": part.devices, "connection": copy::over_json(&plan.over),
        "differences": copy::differences_json(part), "left_out": copy::left_out_json(plan),
        "other_parts": plan.parts.len() - 1, "note": SWITCH,
    })
}
