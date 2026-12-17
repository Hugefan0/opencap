//! docs/spec/data-logger.md section 8 over HTTP: the log groups of a project v2 (read, create, replace and delete with
//! the rules of the config writes), the node's destinations, the status and the backlog of a running logger. The
//! engine is faked here; `opencap-engine/tests/logger_api_e2e.rs` runs the same routes against a real one.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

use opencap_api::{router_with_audit, Auth, EngineView, ReadOnceError, Role, TokenSpec};
use opencap_core::config::load_config;

struct View {
    running: bool,
}

#[async_trait]
impl EngineView for View {
    fn health(&self) -> Value {
        json!({})
    }
    fn channels_summary(&self) -> Value {
        json!({})
    }
    fn device_detail(&self, _: &str) -> Option<Value> {
        None
    }
    fn device_values(&self, _: &str) -> Option<Value> {
        None
    }
    async fn read_once(&self, _: &str) -> Result<Value, ReadOnceError> {
        Err(ReadOnceError::UnknownDevice)
    }
    async fn reload(&self) -> Result<Value, String> {
        Ok(json!({}))
    }
    fn metrics(&self) -> String {
        String::new()
    }
    fn readiness(&self) -> Value {
        json!({})
    }
    fn about(&self) -> Value {
        json!({})
    }
    fn support(&self) -> Value {
        json!({})
    }
    fn logger_status(&self) -> Value {
        if !self.running {
            return json!({"running": false, "reason": "no destination", "destinations": [], "groups": []});
        }
        json!({"running": true,
               "destinations": [{"name": "historian", "type": "postgres", "connected": false, "queued": 2,
                                 "last_error": {"time": "2026-01-01T00:00:00Z", "message": "connection refused"}}],
               "groups": [{"id": "tanks", "destination": "historian", "enabled": true, "tags": 2, "firings": 3,
                           "rows": 6, "last_row": "2026-01-01T00:00:01Z", "error": null}]})
    }
    fn logger_backlog(&self, destination: &str, limit: usize) -> Option<Value> {
        (self.running && destination == "historian").then(|| {
            json!({"destination": destination, "limit_seen": limit, "items": [{"id": 1, "group": "tanks", "rows": 2}],
                   "rejected_recent": []})
        })
    }
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opencap-api-logger-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn project() -> Value {
    json!({"version": 2, "revision": 1, "channels": [{"name": "Plant A", "devices": [
    {"id": "Plant A/PLC1", "channel": "Plant A", "name": "PLC1", "driver": "simulator", "host": "192.0.2.1", "port": 1,
     "tags": [{"name": "LEVEL", "address": "1", "dtype": "float32"}, {"name": "FLOW", "address": "2", "dtype": "float32"}]}]}],
    "log_groups": [
        {"id": "tanks", "select": {"include": ["Plant A/PLC1/*"]}, "trigger": {"kind": "interval", "every_ms": 1000},
         "destination": "historian", "table": "plant.tanks"},
    ]})
}

const NODE: &str = "instance: t
logger:
  destinations:
    historian: {type: postgres, host: 192.0.2.20, database: plant, user_env: PG_USER, password_env: PG_PASSWORD}
    files: {type: csv, directory: data/logs}
";

fn app(d: &Path, running: bool) -> Router {
    let spec = |name: &str, role, env: &str| TokenSpec { name: name.into(), role, token_env: env.into() };
    let auth = Auth::new(
        None,
        &[spec("boss", Role::Admin, "A"), spec("shift", Role::Operator, "O"), spec("wall", Role::Viewer, "V")],
        |e| {
            Some(
                match e {
                    "A" => "adm",
                    "O" => "ope",
                    _ => "view",
                }
                .to_string(),
            )
        },
    )
    .unwrap();
    router_with_audit(Arc::new(View { running }), auth, Some(d.to_path_buf()), Some(d.join("audit.jsonl")))
}

fn setup(name: &str, running: bool) -> (PathBuf, Router) {
    let d = dir(name);
    std::fs::write(d.join("project.json"), serde_json::to_string_pretty(&project()).unwrap()).unwrap();
    std::fs::write(d.join("node.yaml"), NODE).unwrap();
    let a = app(&d, running);
    (d, a)
}

struct Answer {
    status: StatusCode,
    body: Value,
    etag: Option<String>,
    location: Option<String>,
}

async fn call(
    a: &Router,
    method: &str,
    path: &str,
    token: &str,
    body: Option<Value>,
    if_match: Option<&str>,
) -> Answer {
    let mut req = Request::builder()
        .method(method)
        .uri(path.replace(' ', "%20"))
        .header("Host", "127.0.0.1")
        .header("Authorization", format!("Bearer {token}"));
    if let Some(r) = if_match {
        req = req.header("If-Match", r);
    }
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let resp = a.clone().oneshot(req.body(Body::from(body)).unwrap()).await.unwrap();
    let status = resp.status();
    let header = |n: &str| resp.headers().get(n).and_then(|v| v.to_str().ok()).map(str::to_string);
    let (etag, location) = (header("etag"), header("location"));
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    Answer { status, body: serde_json::from_slice(&bytes).unwrap_or(Value::Null), etag, location }
}

async fn get(a: &Router, path: &str) -> Value {
    let r = call(a, "GET", path, "view", None, None).await;
    assert_eq!(r.status, StatusCode::OK, "{path}: {}", r.body);
    r.body
}

async fn post(a: &Router, path: &str, token: &str, body: Value) -> Answer {
    call(a, "POST", path, token, Some(body), None).await
}

fn cleanup(d: &Path) {
    std::fs::remove_dir_all(d).unwrap();
}

fn audit_lines(d: &Path) -> Vec<Value> {
    std::fs::read_to_string(d.join("audit.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test]
async fn groups_are_edited_with_the_rules_of_config_writes() {
    let (d, a) = setup("groups", true);
    let list = get(&a, "/api/v1/logger/groups").await;
    assert_eq!((list["supported"].clone(), list["total"].clone()), (json!(true), json!(1)));
    assert_eq!(list["groups"][0]["table"], "plant.tanks");
    let mut rev = list["revision"].as_str().unwrap().to_string();
    let new = json!({"id": "flow", "select": {"include": ["Plant A/PLC1/FLOW"]},
                     "trigger": {"kind": "on_change", "deadband": 0.5}, "destination": "files", "table": "flow"});
    let path = "/api/v1/logger/groups";
    // roles and the revision
    assert_eq!(call(&a, "POST", path, "ope", Some(new.clone()), Some(&rev)).await.status, StatusCode::FORBIDDEN);
    assert_eq!(call(&a, "POST", path, "view", Some(new.clone()), Some(&rev)).await.status, StatusCode::FORBIDDEN);
    assert_eq!(post(&a, path, "adm", new.clone()).await.status, StatusCode::PRECONDITION_REQUIRED);
    assert_eq!(
        call(&a, "POST", path, "adm", Some(new.clone()), Some("0000")).await.status,
        StatusCode::PRECONDITION_FAILED
    );
    // what the configuration refuses is a 422 that names the field
    for (body, loc) in [
        (
            json!({"id": "x", "select": {"include": ["Plant A/PLC1/*"]}, "trigger": {"kind": "interval", "every_ms": 1000},
                   "destination": "nowhere", "table": "t"}),
            json!(["log_groups", "x"]),
        ),
        (
            json!({"id": "x", "select": {"include": ["Plant A/PLC1/*"]}, "trigger": {"kind": "interval", "every_ms": 5},
                   "destination": "files", "table": "t"}),
            json!(["log_groups", "x", "trigger", "every_ms"]),
        ),
        (
            json!({"id": "x", "select": {"include": ["*"]}, "trigger": {"kind": "interval", "every_ms": 1000},
                   "destination": "files", "table": "bad name"}),
            json!(["log_groups", "x", "table"]),
        ),
        (
            json!({"id": "x", "select": {"include": ["*"]}, "destination": "files", "table": "t",
                   "trigger": {"kind": "condition", "when": {"tag": "Plant A/PLC1/*", "op": ">", "value": 1}}}),
            json!(["log_groups", "x", "trigger", "when"]),
        ),
        (
            json!({"id": "x", "select": {"include": ["*"]}, "destination": "files", "table": "t",
                   "trigger": {"kind": "interval", "every_ms": 1000},
                   "run": {"start": {"tag": "Plant A/PLC1/RUN", "op": ">", "value": "high"}}}),
            json!(["log_groups", "x", "run", "start"]),
        ),
    ] {
        let r = call(&a, "POST", path, "adm", Some(body.clone()), Some(&rev)).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {}", r.body);
        let got = r.body["detail"][0]["loc"].as_array().unwrap();
        assert!(got.starts_with(loc.as_array().unwrap()), "{body}: {}", r.body);
    }
    // a field this version does not know is refused, not dropped
    let mut odd = new.clone();
    odd["sql"] = json!("drop table x");
    assert_eq!(call(&a, "POST", path, "adm", Some(odd), Some(&rev)).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(get(&a, "/api/v1/logger/groups").await["total"], 1);

    let made = call(&a, "POST", path, "adm", Some(new.clone()), Some(&rev)).await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    assert_eq!(made.location.as_deref(), Some("/api/v1/logger/groups/flow"));
    rev = made.body["revision"].as_str().unwrap().to_string();
    assert_eq!(call(&a, "POST", path, "adm", Some(new.clone()), Some(&rev)).await.status, StatusCode::CONFLICT);
    let one = call(&a, "GET", "/api/v1/logger/groups/flow", "view", None, None).await;
    assert_eq!((one.body["trigger"]["deadband"].clone(), one.etag), (json!(0.5), Some(format!("\"{rev}\""))));

    let mut changed = new.clone();
    changed["trigger"] = json!({"kind": "on_change", "deadband": 2.0, "heartbeat_ms": 60000});
    let put = call(&a, "PUT", "/api/v1/logger/groups/flow", "adm", Some(changed), Some(&rev)).await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.body);
    rev = put.body["revision"].as_str().unwrap().to_string();
    let other_id = json!({"id": "other", "select": {"include": ["*"]}, "trigger": {"kind": "on_change"},
                          "destination": "files", "table": "t"});
    assert_eq!(
        call(&a, "PUT", "/api/v1/logger/groups/flow", "adm", Some(other_id), Some(&rev)).await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let gone = call(&a, "DELETE", "/api/v1/logger/groups/flow", "adm", None, Some(&rev)).await;
    assert_eq!(gone.status, StatusCode::OK, "{}", gone.body);
    rev = gone.body["revision"].as_str().unwrap().to_string();
    assert_eq!(
        call(&a, "DELETE", "/api/v1/logger/groups/flow", "adm", None, Some(&rev)).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(call(&a, "GET", "/api/v1/logger/groups/flow", "view", None, None).await.status, StatusCode::NOT_FOUND);
    let actions: Vec<String> = audit_lines(&d).iter().map(|l| l["action"].as_str().unwrap().to_string()).collect();
    assert_eq!(actions, ["logger.group.create", "logger.group.update", "logger.group.delete"]);

    // the project still loads and the last group is the one that was there
    let loaded = load_config(&d).unwrap();
    assert_eq!(loaded.log_groups.len(), 1);
    drop(a);
    cleanup(&d);
}

#[tokio::test]
async fn destinations_show_where_and_never_a_secret() {
    let (d, a) = setup("dest", true);
    let r = call(&a, "GET", "/api/v1/logger/destinations", "view", None, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let items = r.body["destinations"].as_array().unwrap();
    let names: Vec<&str> = items.iter().map(|d| d["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["files", "historian"]);
    let hist = items.iter().find(|d| d["name"] == "historian").unwrap();
    assert_eq!(
        (hist["type"].clone(), hist["target"].clone(), hist["used_by"].clone(), hist["running"].clone()),
        (json!("postgres"), json!("192.0.2.20:5432/plant"), json!(["tanks"]), json!(true))
    );
    assert_eq!(hist["status"]["last_error"]["message"], "connection refused");
    let files = items.iter().find(|d| d["name"] == "files").unwrap();
    assert_eq!((files["running"].clone(), files["used_by"].clone()), (json!(false), json!([])));
    let text = r.body.to_string();
    assert!(!text.contains("PG_USER") && !text.contains("PG_PASSWORD"), "no variable name leaves the node: {text}");
    // destinations cannot be changed here
    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        let r = call(&a, method, "/api/v1/logger/destinations", "adm", Some(json!({})), None).await;
        assert!(matches!(r.status, StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_FOUND), "{method}: {}", r.status);
    }
    drop(a);
    cleanup(&d);
}

#[tokio::test]
async fn status_and_backlog_of_a_running_logger() {
    let (d, a) = setup("status", true);
    let s = get(&a, "/api/v1/logger/status").await;
    assert_eq!((s["running"].clone(), s["groups"][0]["rows"].clone()), (json!(true), json!(6)));
    let b = get(&a, "/api/v1/logger/destinations/historian/backlog?limit=7").await;
    assert_eq!((b["limit_seen"].clone(), b["items"][0]["group"].clone()), (json!(7), json!("tanks")));
    assert_eq!(get(&a, "/api/v1/logger/destinations/historian/backlog").await["limit_seen"], 50);
    for q in ["limit=0", "limit=501", "limit=x"] {
        let r =
            call(&a, "GET", &format!("/api/v1/logger/destinations/historian/backlog?{q}"), "view", None, None).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{q}");
    }
    let r = call(&a, "GET", "/api/v1/logger/destinations/nope/backlog", "view", None, None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    // nothing without a token
    let r = a
        .clone()
        .oneshot(
            Request::builder().uri("/api/v1/logger/status").header("Host", "127.0.0.1").body(Body::empty()).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    drop(a);
    cleanup(&d);
}

#[tokio::test]
async fn an_engine_without_a_logger_and_a_v1_config() {
    let (d, a) = setup("off", false);
    let s = get(&a, "/api/v1/logger/status").await;
    assert_eq!((s["running"].clone(), s["reason"].clone()), (json!(false), json!("no destination")));
    let r = call(&a, "GET", "/api/v1/logger/destinations/historian/backlog", "view", None, None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    drop(a);
    cleanup(&d);

    let d = dir("v1");
    std::fs::write(d.join("poller.yaml"), "instance: t\n").unwrap();
    std::fs::write(d.join("devices.json"), r#"{"version": 1, "channels": []}"#).unwrap();
    let a = app(&d, false);
    let list = get(&a, "/api/v1/logger/groups").await;
    assert_eq!((list["supported"].clone(), list["groups"].clone()), (json!(false), json!([])));
    let rev = list["revision"].as_str().unwrap();
    let body = json!({"id": "x", "select": {"include": ["*"]}, "trigger": {"kind": "on_change"},
                      "destination": "d", "table": "t"});
    assert_eq!(
        call(&a, "POST", "/api/v1/logger/groups", "adm", Some(body), Some(rev)).await.status,
        StatusCode::CONFLICT
    );
    assert!(!d.join("project.json").exists());
    let dest = get(&a, "/api/v1/logger/destinations").await;
    assert_eq!(dest["destinations"], json!([]));
    drop(a);
    cleanup(&d);
}

#[tokio::test]
async fn condition_triggers_and_run_windows_are_stored_as_written() {
    let (d, a) = setup("conditions", true);
    let list = get(&a, "/api/v1/logger/groups").await;
    let rev = list["revision"].as_str().unwrap().to_string();
    let path = "/api/v1/logger/groups";
    let body = json!({
        "id": "hot-pump", "select": {"include": ["Plant A/PLC1/FLOW"]}, "destination": "files", "table": "hot",
        "trigger": {"kind": "condition", "mode": "while_true", "every_ms": 2000,
                    "when": {"and": [{"tag": "Plant A/PLC1/RUN", "op": "==", "value": true},
                                     {"tag": "Plant A/PLC1/FLOW", "op": ">=", "value": 80.5}]}},
        "run": {"start": {"tag": "Plant A/PLC1/RUN", "op": "==", "value": 1},
                "stop": {"or": [{"tag": "Plant A/PLC1/FLOW", "op": "<", "value": 5},
                                {"tag": "Plant A/PLC1/MODE", "op": "!=", "value": "auto"}]}}});
    let made = call(&a, "POST", path, "adm", Some(body.clone()), Some(&rev)).await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let one = call(&a, "GET", "/api/v1/logger/groups/hot-pump", "view", None, None).await;
    assert_eq!(one.status, StatusCode::OK);
    // what was written comes back as it was (an integer stays an integer, nothing is added)
    assert_eq!(one.body["trigger"], body["trigger"]);
    assert_eq!(one.body["run"], body["run"]);
    // a change of the condition is a replace like any other
    let rev = made.body["revision"].as_str().unwrap().to_string();
    let mut changed = body.clone();
    changed["trigger"] = json!({"kind": "condition", "when": {"tag": "Plant A/PLC1/RUN", "op": "==", "value": true}});
    changed.as_object_mut().unwrap().remove("run");
    let put = call(&a, "PUT", "/api/v1/logger/groups/hot-pump", "adm", Some(changed), Some(&rev)).await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.body);
    let one = call(&a, "GET", "/api/v1/logger/groups/hot-pump", "view", None, None).await;
    assert_eq!(
        one.body["trigger"],
        json!({"kind": "condition", "when": {"tag": "Plant A/PLC1/RUN", "op": "==", "value": true}})
    );
    assert!(one.body.get("run").is_none(), "{}", one.body);
    drop(a);
    cleanup(&d);
}
