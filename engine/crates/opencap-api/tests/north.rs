//! `/api/v1/{modbus,iec104,dnp3}-server/status` and `/api/v1/north-servers` over HTTP (D-610): any authenticated role reads,
//! nothing writes, an engine without the server answers 404. The engine is faked here; the servers themselves and the numbers
//! they report are tested in `engine/north/*/tests` and `engine/crates/opencap-engine/tests`.

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

use opencap_api::{router_with_audit, Auth, EngineView, ReadOnceError, Role, TokenSpec};

/// A view with a Modbus server that runs and an IEC 104 server that failed to start; it has no DNP3 server.
struct View;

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
    fn north_server_status(&self, name: &str) -> Option<Value> {
        match name {
            "modbus" => {
                Some(json!({"name": "modbus", "enabled": true, "running": true, "port": 1502, "last_error": null,
                "points": {"mapped": 3, "unresolved": 0, "unresolved_list": []},
                "connections": {"current": 1, "max": 16, "listed": [{"peer": "10.0.0.7:50000", "requests": 12}]},
                "requests": {"answered": 11, "refused": 1, "refused_commands": 1}}))
            }
            "iec104" => Some(json!({"name": "iec104", "enabled": true, "running": false, "port": 2404,
                "last_error": "cannot listen on 0.0.0.0:2404: Address already in use (os error 98)"})),
            _ => None,
        }
    }
    fn north_servers(&self) -> Value {
        json!({"items": [
            {"name": "opcua", "enabled": false, "running": false, "port": 4840, "connections": 0},
            {"name": "modbus", "enabled": true, "running": true, "port": 1502, "connections": 1, "points": 3},
            {"name": "iec104", "enabled": true, "running": false, "port": 2404, "connections": 0},
            {"name": "dnp3", "enabled": false, "running": false, "port": 20000, "connections": 0}]})
    }
}

fn router() -> Router {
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
    router_with_audit(Arc::new(View), auth, None, None)
}

async fn call(a: &Router, method: &str, path: &str, token: Option<&str>) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path).header("Host", "127.0.0.1");
    if let Some(t) = token {
        req = req.header("Authorization", format!("Bearer {t}"));
    }
    let resp = a.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn every_role_reads_the_status_of_a_server() {
    let a = router();
    for who in ["view", "ope", "adm"] {
        let (code, body) = call(&a, "GET", "/api/v1/modbus-server/status", Some(who)).await;
        assert_eq!(code, StatusCode::OK, "{who}");
        assert_eq!(body["running"], true);
        assert_eq!(body["connections"]["listed"][0]["peer"], "10.0.0.7:50000");
        assert_eq!(body["requests"]["refused_commands"], 1);
    }
    // a server that failed to start says why
    let (code, body) = call(&a, "GET", "/api/v1/iec104-server/status", Some("view")).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(body["running"], false);
    assert!(body["last_error"].as_str().unwrap().contains("Address already in use"), "{body}");
}

#[tokio::test]
async fn a_server_the_engine_does_not_have_is_a_404_that_names_it() {
    let a = router();
    let (code, body) = call(&a, "GET", "/api/v1/dnp3-server/status", Some("view")).await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    assert!(body["detail"].as_str().unwrap().contains("dnp3"), "{body}");
}

#[tokio::test]
async fn the_list_has_the_four_servers_in_order() {
    let a = router();
    let (code, body) = call(&a, "GET", "/api/v1/north-servers", Some("view")).await;
    assert_eq!(code, StatusCode::OK);
    let names: Vec<&str> = body["items"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["opcua", "modbus", "iec104", "dnp3"]);
    assert_eq!(body["items"][1]["connections"], 1);
    assert_eq!(body["items"][0]["port"], 4840);
}

#[tokio::test]
async fn a_token_is_needed_and_nothing_can_be_written() {
    let a = router();
    for path in [
        "/api/v1/modbus-server/status",
        "/api/v1/iec104-server/status",
        "/api/v1/dnp3-server/status",
        "/api/v1/north-servers",
    ] {
        assert_eq!(call(&a, "GET", path, None).await.0, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(call(&a, "GET", path, Some("wrong")).await.0, StatusCode::UNAUTHORIZED, "{path}");
        // the settings of these servers are in node.yaml: a write finds no route, and a non-admin is refused first
        for method in ["PUT", "POST", "PATCH", "DELETE"] {
            assert_eq!(
                call(&a, method, path, Some("view")).await.0,
                StatusCode::FORBIDDEN,
                "{method} {path} as a viewer"
            );
            assert_eq!(
                call(&a, method, path, Some("ope")).await.0,
                StatusCode::FORBIDDEN,
                "{method} {path} as an operator"
            );
            assert_eq!(
                call(&a, method, path, Some("adm")).await.0,
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} {path} as an admin"
            );
        }
    }
}
