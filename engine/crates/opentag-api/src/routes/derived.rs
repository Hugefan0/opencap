//! `/api/v1/derived` (docs/spec/derived-tags.md): the derived tags of the project, a draft tried out on the live values,
//! what the engine runs of them, and the total of a totalizer. No id of a derived tag starts with `_`.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};

use opentag_core::config::derived::{split_tag_path, DerivedKind, DerivedSpec};
use opentag_core::config::list_edit::patched;
use opentag_core::config::loader::from_json;
use opentag_core::config::DType;
use opentag_streams::derived::{check, preview as evaluate, Reading};

use crate::answer::{self, Answer, Problem};
use crate::extract::{not_recorded, Act, Edit, JsonBody};
use crate::state::{App, AppState};
use crate::view::DerivedFailure;
use crate::work::off_runtime;

use super::lists;
use opentag_core::time::Timestamp;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/derived", get(lists::all::<DerivedSpec>).post(create))
        .route(
            "/api/v1/derived/{id}",
            get(lists::one::<DerivedSpec>).put(replace).patch(change).delete(lists::remove::<DerivedSpec>),
        )
        .route("/api/v1/derived/_preview", post(preview))
        .route("/api/v1/derived/_state", get(state))
        .route("/api/v1/derived/{id}/reset-total", post(reset_total))
}

// -------------------------------------------------------------------------------------------- a tag that compiles

/// The dtype of an input, as the engine runs it. An input it does not know makes the tag a script: the safe side.
fn dtype_of(app: &AppState, path: &str) -> Option<DType> {
    let (channel, device, tag) = split_tag_path(path)?;
    let dtypes = app.view.device_dtypes(&format!("{channel}/{device}"), false)?;
    DType::parse(dtypes.get(tag)?.as_str()?)
}

/// 422 for a definition that has everything it needs and that the script engine cannot compile: a mistake in the
/// syntax, with its line and column, or a name that does not exist. One that is wrong as a document is left to the
/// writer, which says what is wrong with it.
async fn must_compile(app: &AppState, definition: &Value) -> Result<(), Problem> {
    let Ok(spec) = from_json::<DerivedSpec>(definition.clone()) else { return Ok(()) };
    if spec.validate(&format!("derived[0] ({})", spec.id)).is_err() {
        return Ok(());
    }
    match check(&spec, &|path: &str| dtype_of(app, path)).await.error {
        None => Ok(()),
        Some(why) => {
            let field = if spec.kind == DerivedKind::Script { "script" } else { "expression" };
            Err(Problem::invalid(&["derived", &spec.id, field], why))
        }
    }
}

async fn create(State(app): State<App>, edit: Edit, JsonBody(body): JsonBody) -> Answer {
    must_compile(&app, &body).await?;
    lists::create::<DerivedSpec>(edit, JsonBody(body)).await
}

async fn replace(State(app): State<App>, Path(id): Path<String>, edit: Edit, JsonBody(body): JsonBody) -> Answer {
    // the body may leave out the id
    let mut definition = body.clone();
    if let Some(fields) = definition.as_object_mut() {
        fields.entry("id").or_insert_with(|| json!(id));
    }
    must_compile(&app, &definition).await?;
    lists::replace::<DerivedSpec>(Path(id), edit, JsonBody(body)).await
}

async fn change(State(app): State<App>, Path(id): Path<String>, edit: Edit, JsonBody(patch): JsonBody) -> Answer {
    let (stored, wanted) = (app.clone(), id.clone());
    let stored = off_runtime(move || lists::find::<DerivedSpec>(&stored, &wanted)).await;
    // the patch may also be what repairs an entry that does not load: then there is nothing to compile yet
    if let Ok((_, stored)) = stored {
        must_compile(&app, &patched(&stored, &patch)).await?;
    }
    lists::change::<DerivedSpec>(Path(id), edit, JsonBody(patch)).await
}

/// Try a draft: the `derived` of the body, evaluated on the values of now. A draft that does not parse or compile is a 200
/// with `ok: false` and the `errors` by stage.
async fn preview(State(app): State<App>, JsonBody(body): JsonBody) -> Answer {
    let draft = body.get("derived").filter(|draft| draft.is_object());
    let draft = draft.ok_or_else(|| Problem::invalid(&["body", "derived"], "the body needs a \"derived\" object"))?;
    let spec = from_json::<DerivedSpec>(draft.clone())
        .and_then(|spec| spec.validate(&format!("derived[0] ({})", spec.id)).map(|()| spec));
    let spec = match spec {
        Ok(spec) => spec,
        Err(why) => {
            return answer::json(json!({"ok": false, "engine": null, "result": null, "inputs": [],
                                       "errors": [{"stage": "spec", "message": why}]}))
        }
    };
    let mut devices: HashMap<String, Option<Value>> = HashMap::new();
    let mut readings: Vec<(String, Reading)> = Vec::new();
    for path in spec.inputs.values() {
        let Some((channel, device, tag)) = split_tag_path(path) else { continue };
        let id = format!("{channel}/{device}");
        let values = devices.entry(id).or_insert_with_key(|id| app.view.device_values(id));
        let value = values.as_ref().and_then(|values| values.get(tag));
        readings.push((path.clone(), value.map_or_else(Reading::never, Reading::from_json)));
    }
    let dtype_of = |path: &str| dtype_of(&app, path);
    let (compiled, result) = evaluate(&spec, &readings, &dtype_of, Timestamp::now()).await;
    let reading_of = |path: &str| readings.iter().find(|(p, _)| p == path).map(|(_, reading)| reading.to_json());
    let inputs: Vec<Value> = spec
        .inputs
        .iter()
        .map(|(name, path)| json!({"name": name, "path": path, "reading": reading_of(path)}))
        .collect();
    let failed =
        [("compile", compiled.error.clone()), ("evaluate", result.as_ref().and_then(|result| result.error.clone()))];
    let errors: Vec<Value> =
        failed.into_iter().filter_map(|(stage, why)| why.map(|why| json!({"stage": stage, "message": why}))).collect();
    answer::json(json!({"ok": compiled.error.is_none(), "engine": compiled.engine,
                        "result": result.map(|result| result.to_json()), "inputs": inputs, "errors": errors}))
}

// ------------------------------------------------------------------------------------------------ the running tags

/// What the engine runs of the derived tags, and what it could not build.
async fn state(State(app): State<App>) -> Answer {
    answer::json(app.view.derived_state())
}

impl From<DerivedFailure> for Problem {
    fn from(failure: DerivedFailure) -> Self {
        match failure {
            DerivedFailure::NotFound => Self::new(
                StatusCode::NOT_FOUND,
                "no such derived tag in the running configuration (reload after creating it)",
            ),
            DerivedFailure::NotATotalizer(why) => Self::new(StatusCode::CONFLICT, why),
            DerivedFailure::Invalid(why) => Self::invalid(&["body", "value"], why),
            DerivedFailure::Audit(why) => not_recorded(&why),
            DerivedFailure::Persist(why) => Self::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!(
                    "the total was reset, but the state file could not be written \
                     (the next periodic write tries again): {why}"
                ),
            ),
        }
    }
}

/// Put the total of a totalizer back to 0, or to the `value` of the body; the state file is written at once. It does not
/// change the project, so there is no `If-Match`, and a standby takes it: its total is its own. 409 for a tag that is no
/// totalizer.
async fn reset_total(Path(id): Path<String>, act: Act, body: Bytes) -> Answer {
    let value = total(&body)?;
    let done = act.run("the reset", "derived.reset_total", id, move |engine, id, record| {
        engine.derived_reset_total(id, value, record)
    });
    done.await
}

fn total(body: &[u8]) -> Result<f64, Problem> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(0.0);
    }
    let body = JsonBody::parse(body)?;
    let fields = body.as_object().ok_or_else(|| Problem::invalid(&["body"], "the body must be a JSON object"))?;
    if let Some(other) = fields.keys().find(|name| *name != "value") {
        let text = "unknown field: the body is empty or {\"value\": number}";
        return Err(Problem::invalid(&["body", other], text));
    }
    let Some(value) = fields.get("value") else { return Ok(0.0) };
    let value = value.as_f64().filter(|n| n.is_finite());
    value.ok_or_else(|| Problem::invalid(&["body", "value"], "must be a finite number"))
}
