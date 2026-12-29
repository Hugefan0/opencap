//! `/api/v1/config`: the versions of the configuration, what each changed, and going back to one; and `/api/v1/node/settings`, the
//! settings of the node (ADR-0024). The settings are shown to whoever has the permission `node.settings` and to nobody else, here too.

use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Map, Value};

use opentag_core::config::config_revision;
use opentag_core::config::diff::Differences;
use opentag_core::config::loader::{NODE_FILE, PROJECT_FILE};
use opentag_core::config::restore::{compare, Writes};
use opentag_core::config::settings_edit::{read_settings, NewSettings, Rights};
use opentag_core::config::store::{self, Documents, StoreError, Version};
use opentag_core::config::writes::Outcome;
use opentag_core::config::Permission;

use crate::answer::{self, Answer, Problem};
use crate::extract::{Caller, Edit, JsonBody};
use crate::fields::{required, Fields};
use crate::params::Params;
use crate::state::App;
use crate::work::{blocking, off_runtime};

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/node/settings", get(settings).put(replace_settings).patch(change_settings))
        .route("/api/v1/config/versions", get(versions))
        .route("/api/v1/config/versions/{id}", get(version))
        .route("/api/v1/config/versions/{id}/files/{name}", get(document))
        .route("/api/v1/config/versions/{id}/restore", post(restore))
}

fn rights(caller: &Caller) -> Rights {
    Rights { may: caller.role.may(), is_local: false }
}

// ------------------------------------------------------------------------------------------------ settings

async fn settings(State(app): State<App>) -> Answer {
    off_runtime(move || answer::revised(read_settings(app.reader()?.dir())?)).await
}

/// `{text}`: all of it, as it is to be written.
async fn replace_settings(State(app): State<App>, caller: Caller, edit: Edit, body: axum::body::Bytes) -> Answer {
    let mut fields = Fields::of(&body)?;
    let text = required("text", fields.text("text")?)?;
    fields.end()?;
    let rights = rights(&caller);
    let done = edit.run("the change", move |writer, audit, actor, if_match| {
        writer.change_settings(audit, actor, rights, &NewSettings::Text(&text), if_match)
    });
    written(app, done.await?).await
}

/// `{"mqtt.port": 8883, "log_level": null}`: these settings and no others, `null` for the default.
async fn change_settings(State(app): State<App>, caller: Caller, edit: Edit, JsonBody(body): JsonBody) -> Answer {
    let Value::Object(values) = body else {
        return Err(Problem::invalid(&["body"], "must be an object of settings"));
    };
    let rights = rights(&caller);
    let done = edit.run("the change", move |writer, audit, actor, if_match| {
        writer.change_settings(audit, actor, rights, &NewSettings::Values(&values), if_match)
    });
    written(app, done.await?).await
}

/// The answer of a change of the settings: that of every change, and `restart_needed`, the blocks that a reload does not
/// put in force, as `GET /project/pending` says them (D-784).
async fn written(app: App, done: Outcome) -> Answer {
    let waits = off_runtime(move || app.view.config_status()["restart_needed"].take()).await;
    let mut body = done.body();
    body["restart_needed"] = if waits.is_array() { waits } else { json!([]) };
    answer::revised(body)
}

// ------------------------------------------------------------------------------------------------ versions

fn problem(e: StoreError) -> Problem {
    let status = match &e {
        StoreError::NotFound => return Problem::new(StatusCode::NOT_FOUND, "there is no such version (any more)"),
        StoreError::Altered(_) => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    Problem::new(status, e.to_string())
}

fn row(v: &Version) -> Value {
    json!({"id": v.id, "time": v.time, "who": v.who, "role": v.role, "via": v.via, "action": v.action, "target": v.target,
           "revision": v.revision()})
}

/// The newest first, 50 or `limit` at a time; `before` is the last number of the page before.
async fn versions(State(app): State<App>, params: Params) -> Answer {
    let limit = params.int("limit", 1..=200)?.unwrap_or(50);
    let before = params.number("before", 1..=i64::MAX)?;
    let found = blocking("the read of the history", move || {
        let found = store::versions(app.reader()?.dir(), before, limit + 1);
        found.map_err(problem)
    });
    let mut found = found.await??;
    let more = found.len() > limit;
    found.truncate(limit);
    answer::json(json!({"versions": found.iter().map(row).collect::<Vec<_>>(), "more": more}))
}

fn differences(found: Differences) -> Value {
    json!({"changes": found.list, "more": found.more})
}

/// One version: what it changed, and what would be different if it were in force again. Of the settings of the node nothing is said to
/// whoever may not see them.
async fn version(State(app): State<App>, caller: Caller, Path(id): Path<String>) -> Answer {
    let id = number(&id)?;
    let sees_node = caller.role.has(Permission::NodeSettings);
    let read = blocking("the read of the version", move || {
        let dir = app.reader()?.dir();
        let (version, then) = store::documents(dir, id).map_err(problem)?;
        let before = store::versions(dir, Some(id), 1).map_err(problem)?;
        let before = match before.first() {
            Some(before) => store::documents(dir, before.id).map_err(problem)?.1,
            None => Documents { project: None, node: None },
        };
        // read first: with somebody saving in between, going back with it is refused
        let current_revision = config_revision(dir);
        let current = store::current(dir).map_err(problem)?;
        let (_, now) = store::documents(dir, current.id).map_err(problem)?;
        let told = |old: &Documents, new: &Documents| {
            let found = compare(old, new);
            let node = if sees_node { differences(found.node) } else { Value::Null };
            json!({"project": differences(found.project), "node": node, "writes": found.writes})
        };
        let mut body = row(&version);
        body["changed"] = told(&before, &then);
        body["to_go_back"] = told(&now, &then);
        body["current_revision"] = json!(current_revision);
        body["in_force"] = json!(version.revision() == current.revision());
        Ok::<_, Problem>(body)
    });
    answer::json(read.await??)
}

fn number(id: &str) -> Result<i64, Problem> {
    id.parse().map_err(|_| problem(StoreError::NotFound))
}

/// `project.json` or `node.yaml` of a version, for a backup or another node.
async fn document(State(app): State<App>, caller: Caller, Path((id, name)): Path<(String, String)>) -> Answer {
    let id = number(&id)?;
    let (permission, kind) = match name.as_str() {
        PROJECT_FILE => (Permission::EditProject, "application/json"),
        NODE_FILE => (Permission::NodeSettings, "application/yaml"),
        _ => return Err(Problem::new(StatusCode::NOT_FOUND, "a version has project.json and node.yaml")),
    };
    caller.must_have(permission)?;
    let wanted = name.clone();
    let text = blocking("the read of the version", move || {
        let (_, documents) = store::documents(app.reader()?.dir(), id).map_err(problem)?;
        let text = documents.texts().into_iter().find(|(name, _)| *name == wanted).map(|(_, text)| text);
        text.ok_or_else(|| problem(StoreError::NotFound))
    });
    let mut answer = ([(header::CONTENT_TYPE, kind)], text.await??).into_response();
    answer::put_header(&mut answer, header::CONTENT_DISPOSITION, &format!("attachment; filename=\"{name}\""));
    Ok(answer)
}

/// `{writes?: "as_now" | "as_then"}`. 409 with the places in `errors` when the version allows other PLC writes and the body does not say
/// which are to hold.
async fn restore(caller: Caller, edit: Edit, Path(id): Path<String>, JsonBody(body): JsonBody) -> Answer {
    let id = number(&id)?;
    let body: Map<String, Value> = match body {
        Value::Object(body) if body.keys().all(|key| key == "writes") => body,
        _ => return Err(Problem::invalid(&["body"], "must be an object with nothing but writes")),
    };
    let writes = match body.get("writes").unwrap_or(&Value::Null) {
        Value::Null => None,
        Value::String(word) if word == "as_now" => Some(Writes::AsNow),
        Value::String(word) if word == "as_then" => Some(Writes::AsThen),
        _ => return Err(Problem::invalid(&["body", "writes"], "must be as_now or as_then")),
    };
    let rights = rights(&caller);
    edit.make(move |writer, audit, actor, if_match| writer.restore(audit, actor, rights, id, writes, if_match)).await
}
