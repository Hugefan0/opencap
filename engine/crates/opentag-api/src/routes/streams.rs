//! `/api/v1/streams` (RFC 0006): the streams of the project, a dry run of one, and what the running ones do. No id of a
//! stream starts with `_`, so `_status` and `_preview` are free.

use std::cell::RefCell;
use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};

use opentag_core::config::load_config;
use opentag_core::config::loader::from_json;
use opentag_core::config::streams::StreamSpec;
use opentag_streams::catalog::{Catalog, CatalogTag};
use opentag_streams::preview::{preview as dry_run, LiveValue, PreviewInput};
use opentag_streams::shape::ShapeLimits;

use crate::answer::{self, Answer, Problem};
use crate::extract::{not_recorded, Act, Caller, Edit, JsonBody};
use crate::params::Params;
use crate::state::App;
use crate::view::{StreamFailure, StreamOp};
use crate::work::{blocking, off_runtime};

use super::lists;
use opentag_core::time::Timestamp;

mod copy;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/streams", get(lists::all::<StreamSpec>).post(create))
        .route(
            "/api/v1/streams/{id}",
            get(lists::one::<StreamSpec>)
                .put(lists::replace::<StreamSpec>)
                .patch(lists::change::<StreamSpec>)
                .delete(lists::remove::<StreamSpec>),
        )
        .route("/api/v1/streams/_copy", get(copy::plan))
        .route("/api/v1/streams/_preview", post(preview))
        .route("/api/v1/streams/_status", get(status))
        .route("/api/v1/streams/{id}/metrics", get(metrics))
        .route("/api/v1/streams/{id}/outbox", get(outbox))
        .route("/api/v1/streams/{id}/dead", get(dead).delete(clear_dead))
        .route("/api/v1/streams/{id}/pause", post(pause))
        .route("/api/v1/streams/{id}/resume", post(resume))
        .route("/api/v1/streams/{id}/test-publish", post(test_publish))
}

/// Add a stream: the one in the body, or a copy of a built-in output when the body has `copy_of`.
async fn create(caller: Caller, State(app): State<App>, edit: Edit, JsonBody(body): JsonBody) -> Answer {
    if body.get("copy_of").is_some() {
        return copy::create(caller, app, edit, body).await;
    }
    lists::create::<StreamSpec>(edit, JsonBody(body)).await
}

// -------------------------------------------------------------------------------------------------- the dry run

/// What a stream would send now. The body has the `stream`, saved or not, and may have a `frame` in place of the live
/// values. A stream that is wrong is no error of the request: the answer is a 200 with `ok: false` and the `errors` by
/// stage, for the editor to show.
async fn preview(State(app): State<App>, body: Bytes) -> Answer {
    app.reader()?;
    let body = JsonBody::parse(&body)?;
    let stream = body.get("stream").filter(|stream| stream.is_object());
    let stream = stream.ok_or_else(|| Problem::invalid(&["body", "stream"], "the body needs a \"stream\" object"))?;
    match from_json::<StreamSpec>(stream.clone()) {
        Ok(spec) => answer::json(make(app, spec, supplied_frame(&body)).await?),
        Err(why) => answer::json(json!({
            "ok": false, "stream": stream.get("id"), "select": null, "frame": null, "messages": [], "warnings": [],
            "errors": [{"stage": "spec", "message": why}],
        })),
    }
}

fn supplied_frame(body: &Value) -> Option<Value> {
    body.get("frame").filter(|frame| !frame.is_null()).cloned()
}

/// The dry run of `spec` with the configuration on disk, which is what a reload would run, and the values of now.
async fn make(app: App, spec: StreamSpec, supplied_frame: Option<Value>) -> Result<Value, Problem> {
    let made = blocking("the preview", move || {
        let dir = app.reader()?.dir();
        let loaded = load_config(dir).map_err(|why| {
            Problem::new(StatusCode::CONFLICT, format!("the configuration on disk cannot be loaded: {why}"))
        })?;
        let connections: Vec<(String, String)> =
            loaded.poller.connections.iter().map(|(name, c)| (name.clone(), c.kind().to_string())).collect();
        let devices = RefCell::new(HashMap::<String, Option<Value>>::new());
        let live = |tag: &CatalogTag| {
            let mut devices = devices.borrow_mut();
            if tag.stored.is_some() {
                return live_value(system_value(&app, &mut devices, tag)?);
            }
            let values = devices.entry(tag.device_id.clone()).or_insert_with(|| app.view.device_values(&tag.device_id));
            live_value(values.as_ref()?.get(&tag.tag)?)
        };
        let mut catalog = Catalog::from_channels(&loaded.channels);
        if spec.select.wants_system() {
            let of_node = app.view.system_tag_names("_System.");
            catalog = catalog
                .with_system_tags(&loaded.channels)
                .with_node_tags(of_node.iter().map(|(path, dtype)| (path.as_str(), *dtype)));
        }
        Ok(dry_run(&PreviewInput {
            spec: &spec,
            catalog: &catalog,
            connections: &connections,
            supplied_frame,
            live: &live,
            now: Timestamp::now(),
            limits: ShapeLimits::from_node(&loaded.poller.streams.script),
            project_dir: Some(dir),
        }))
    });
    made.await?
}

fn live_value(value: &Value) -> Option<LiveValue> {
    Some(LiveValue {
        value: value["value"].clone(),
        quality: value["quality"].as_str().unwrap_or("bad_comm").to_string(),
        ts: value["source_ts"].as_str().map(str::to_string),
    })
}

/// What a system tag says now. `seen` keeps the folders that were asked for, by their name in the tag store.
fn system_value<'a>(app: &App, seen: &'a mut HashMap<String, Option<Value>>, tag: &CatalogTag) -> Option<&'a Value> {
    let (folder, name) = tag.slot();
    let values = seen.entry(folder.to_string()).or_insert_with(|| {
        let mut found = app.view.system_tags(&format!("{folder}."));
        let items = found["items"].as_array_mut()?.drain(..);
        let by_name =
            |item: Value| Some((item["path"].as_str()?.strip_prefix(folder)?.strip_prefix('.')?.to_string(), item));
        Some(Value::Object(items.filter_map(by_name).collect()))
    });
    values.as_ref()?.get(name)
}

// ------------------------------------------------------------------------------------------ the running streams

impl From<StreamFailure> for Problem {
    fn from(failure: StreamFailure) -> Self {
        match failure {
            StreamFailure::NotFound => Self::new(
                StatusCode::NOT_FOUND,
                "no such stream in the running configuration (reload after creating it)",
            ),
            StreamFailure::Unavailable(why) => Self::new(StatusCode::CONFLICT, why),
            StreamFailure::Audit(why) => not_recorded(&why),
            StreamFailure::Invalid(why) => Self::new(StatusCode::UNPROCESSABLE_ENTITY, why),
        }
    }
}

async fn status(State(app): State<App>) -> Answer {
    answer::json(blocking("the status of the streams", move || app.view.streams_status()).await?)
}

async fn metrics(State(app): State<App>, Path(id): Path<String>) -> Answer {
    let numbers = blocking("the numbers of the stream", move || app.view.stream_metrics(&id)).await?;
    answer::json(numbers.ok_or(StreamFailure::NotFound)?)
}

/// `?limit=`, at most 1000. One that is no number is as if it was left out.
fn limit(params: &Params, default: usize) -> usize {
    params.get("limit").and_then(|limit| limit.parse().ok()).unwrap_or(default).min(1000)
}

/// The outbox of the stream's connection, the number of its dead letters and the newest of them (`?limit=`, default 20).
async fn outbox(State(app): State<App>, Path(id): Path<String>, params: Params) -> Answer {
    let limit = limit(&params, 20);
    let found = blocking("the read of the outbox", move || app.view.stream_outbox(&id, limit)).await?;
    answer::json(found.ok_or(StreamFailure::NotFound)?)
}

/// The dead letters of the stream, the newest first (`?limit=`, default 100).
async fn dead(State(app): State<App>, Path(id): Path<String>, params: Params) -> Answer {
    let limit = limit(&params, 100);
    let found = blocking("the read of the dead letters", move || app.view.stream_dead(&id, limit)).await?;
    answer::json(found.ok_or(StreamFailure::NotFound)?)
}

async fn control(act: Act, id: String, op: StreamOp) -> Answer {
    let action = format!("stream.{}", op.name());
    act.run("the stream action", action, id, move |engine, id, record| engine.stream_control(id, &op, record)).await
}

/// The stream sends nothing until a resume: what it makes is dropped and counted. A reload keeps the pause, a restart does
/// not.
async fn pause(Path(id): Path<String>, act: Act) -> Answer {
    control(act, id, StreamOp::Pause).await
}

async fn resume(Path(id): Path<String>, act: Act) -> Answer {
    control(act, id, StreamOp::Resume).await
}

async fn clear_dead(Path(id): Path<String>, act: Act) -> Answer {
    control(act, id, StreamOp::ClearDead).await
}

/// Make one message of the saved stream, as the dry run does, and send it where the stream sends: its connection, topic,
/// QoS and retain flag. The body may have a `frame`. 409 when the stream does not run, 422 when the dry run makes no
/// message.
async fn test_publish(State(app): State<App>, Path(id): Path<String>, act: Act, body: Bytes) -> Answer {
    app.reader()?;
    let supplied = if body.is_empty() { None } else { supplied_frame(&JsonBody::parse(&body)?) };
    let (find, wanted) = (app.clone(), id.clone());
    let (_, spec) = off_runtime(move || lists::find::<StreamSpec>(&find, &wanted)).await?;
    let made = make(app, spec, supplied).await?;
    let wrong = |text: &str| Problem::new(StatusCode::UNPROCESSABLE_ENTITY, text);
    let message = &made["messages"][0];
    if message.is_null() || made["ok"] != true {
        let body = json!({"detail": "the dry run of this stream makes no message to send", "preview": made});
        return Err(Problem::with_body(StatusCode::UNPROCESSABLE_ENTITY, body));
    }
    if message["payload_encoding"] != "utf8" {
        return Err(wrong("the message is not text the preview can show; not sent"));
    }
    if message["truncated"] == true {
        return Err(wrong("the message is larger than the preview shows; not sent"));
    }
    let send = StreamOp::TestPublish {
        topic: message["topic"].as_str().unwrap_or_default().to_string(),
        key: message["key"].as_str().map(str::to_string),
        payload: message["payload"].as_str().unwrap_or_default().as_bytes().to_vec(),
    };
    control(act, id, send).await
}
