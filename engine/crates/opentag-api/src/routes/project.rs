//! `/api/v1/project`: the project as a whole. It is exported, checked and described here; its parts are edited where they
//! are, and [`import`](super::import) brings a KEPServerEX project in.

use std::sync::OnceLock;

use axum::extract::State;
use axum::http::header;
use axum::routing::get;
use axum::Router;
use serde_json::{json, Value};

use opentag_core::config::audit::AuditFilter;

use crate::answer::{self, Answer};
use crate::extract::Caller;
use crate::params::Params;
use crate::state::App;
use crate::work::off_runtime;

use super::devices::keep_seen;
use super::node::{pending_for, ELSEWHERE};

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/project", get(export))
        .route("/api/v1/project/status", get(summary))
        .route("/api/v1/project/revisions", get(revisions))
        .route("/api/v1/project/pending", get(pending))
        .route("/api/v1/project/schema", get(schema))
        .route("/api/v1/project/validate", get(validate))
}

/// The whole project; `?download=true` as a file.
async fn export(State(app): State<App>, params: Params) -> Answer {
    off_runtime(move || {
        let project = app.reader()?.export()?;
        let revision = project["revision"].as_str().unwrap_or_default();
        let name = format!("attachment; filename=\"opentag-config-{revision}.json\"");
        let mut answer = answer::revised(project)?;
        if params.flag("download") {
            answer::put_header(&mut answer, header::CONTENT_DISPOSITION, &name);
        }
        Ok(answer)
    })
    .await
}

async fn summary(State(app): State<App>, caller: Caller) -> Answer {
    off_runtime(move || {
        let reader = app.reader()?;
        let mut summary = reader.summary()?;
        if caller.sees_only().is_some() {
            // of the node only that it is there, and the counts of what the caller sees
            // a project that cannot be read has none
            let mut devices = reader.list_devices(None).map_or(Value::Null, |mut found| found["devices"].take());
            let mut channels = reader.list_channels().map_or(Value::Null, |mut found| found["channels"].take());
            keep_seen(&caller, &mut devices, "id");
            keep_seen(&caller, &mut channels, "name");
            let devices = devices.as_array().map_or(&[][..], Vec::as_slice);
            let tags: u64 = devices.iter().filter_map(|device| device["tags"].as_u64()).sum();
            let channels = channels.as_array().map_or(0, Vec::len);
            summary["counts"] = json!({"channels": channels, "devices": devices.len(), "tags": tags, "excluded": 0});
            summary["config_dir"] = json!("");
            summary["files"] = json!({});
            summary["errors"] = json!([]);
            summary["warnings"] = json!([]);
            if summary["error"].is_string() {
                summary["error"] = json!(ELSEWHERE);
            }
        }
        answer::revised(summary)
    })
    .await
}

/// The revisions made through the API, the newest first: the entries of the audit log that changed files.
async fn revisions(State(app): State<App>, params: Params) -> Answer {
    off_runtime(move || {
        let reader = app.reader()?;
        let limit = params.int("limit", 1..=500)?.unwrap_or(50);
        let entries = app.audit.tail(limit * 4, 0, &AuditFilter::default());
        let changes = entries.iter().filter(|e| e.get("revision").is_some() && e.get("files").is_some());
        let revisions: Vec<Value> = changes
            .take(limit)
            .map(|e| {
                json!({"revision": e["revision"], "ts": e["ts"], "who": e["who"], "action": e["action"],
                       "target": e["target"], "files": e["files"]})
            })
            .collect();
        answer::json(json!({"current": reader.revision(), "revisions": revisions}))
    })
    .await
}

/// Is what is on disk what runs, and what would a reload do?
async fn pending(State(app): State<App>, caller: Caller) -> Answer {
    off_runtime(move || answer::json(pending_for(&app, &caller))).await
}

/// `?site=&verbose=`: what `opentag-engine check` says, as JSON.
async fn validate(State(app): State<App>, params: Params) -> Answer {
    off_runtime(move || answer::json(app.view.validate(params.text("site"), params.flag("verbose")))).await
}

/// The JSON Schemas of what a client edits: `channel`, `device`, `tag`, `publish`.
async fn schema() -> Answer {
    static SCHEMAS: OnceLock<Value> = OnceLock::new();
    answer::json(SCHEMAS.get_or_init(schemas).clone())
}

/// Each is the definition of `schema/project.schema.json` with all of them beside it (`$defs`), so its `$ref`s resolve.
fn schemas() -> Value {
    let project: Value =
        serde_json::from_str(include_str!("../../../../../schema/project.schema.json")).expect("the project schema");
    let of = |name: &str| {
        let mut schema = project["$defs"][name].clone();
        schema["$defs"] = project["$defs"].clone();
        schema
    };
    json!({"channel": of("Channel"), "device": of("Device"), "tag": of("Tag"), "publish": of("PublishCfg")})
}
