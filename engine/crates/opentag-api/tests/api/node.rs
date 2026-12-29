//! What the node says about itself, and the reload.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use opentag_api::EngineView;
use serde_json::{json, Value};

use crate::client::{empty_project, Api, Dir, ADMIN, VIEWER};
use crate::engine::api;

#[tokio::test]
async fn about_is_open_and_support_is_not() {
    let (a, _) = api();
    assert_eq!(a.get("/api/v1/about").await.expect(200)["engine"], "rust");
    a.get("/api/v1/support").await.expect(401);
    assert_eq!(a.read("/api/v1/support").await["config_revision"], "0123456789abcdef");
}

#[tokio::test]
async fn the_status_is_what_the_other_routes_say_in_one_answer() {
    let (a, _) = api();
    let status = a.read("/api/v1/status").await;
    assert_eq!(status["health"], a.get("/health").await.expect(200));
    assert_eq!(status["channels"], a.read("/channels").await);
    assert_eq!(status["config"], a.read("/api/v1/project/pending").await);
    assert_eq!((&status["config"]["pending_reload"], &status["config"]["available"]), (&json!(false), &json!(false)));
}

#[tokio::test]
async fn a_reload_knows_who_asked_for_it_and_from_where() {
    let (a, engine) = api();
    for path in ["/api/v1/reload", "/reload"] {
        let done = a.post(path).by(ADMIN).await.expect(200);
        let nothing = json!([]);
        assert_eq!(
            done,
            json!({"started": nothing, "restarted": ["X"], "stopped": nothing, "unchanged": nothing, "who": "boss", "via": "api"})
        );
        let done = a.post(path).by(ADMIN).header("X-OpenTag-Client", "ui").await.expect(200);
        assert_eq!(done["via"], "ui");
    }
    assert_eq!(engine.reloads.load(Ordering::SeqCst), 4);
}

async fn events(a: &Api, query: &str) -> (Vec<String>, Value) {
    let page = a.read(&format!("/api/v1/events{query}")).await;
    let name = |event: &Value| event["event"].as_str().unwrap().to_string();
    (page["items"].as_array().unwrap().iter().map(name).collect(), page)
}

#[tokio::test]
async fn the_events_are_the_newest_first_with_filters_and_pages() {
    let (a, _) = api();
    assert_eq!(events(&a, "").await.0, ["mqtt_disconnected", "device.offline", "device.online"]);
    let (names, page) = events(&a, "?severity=warning&limit=1").await;
    assert_eq!(names, ["mqtt_disconnected"]);
    let before = page["next_before"].as_u64().unwrap();
    assert_eq!(events(&a, &format!("?severity=warning&before={before}")).await.0, ["device.offline"]);
    assert_eq!(events(&a, "?source=device&since=2026-01-01T00:00:02Z").await.0, ["device.offline"]);
    for bad in ["limit=x", "severity=loud", "since=yesterday", "before=-1"] {
        a.get(&format!("/api/v1/events?{bad}")).by(VIEWER).await.expect(422);
    }
    a.get("/api/v1/events").await.expect(401);
}

/// A standby copies the project of the active node, so an edit made here would be lost at the next copy (RFC 0003 §8).
#[tokio::test]
async fn a_standby_refuses_every_change_of_the_project_and_names_the_active_node() {
    struct Standby;
    impl EngineView for Standby {
        fn standby_peer(&self) -> Option<String> {
            Some("192.0.2.7:8080".into())
        }
    }
    let dir = Dir::with_project(&empty_project(), "");
    let api = Api::of(Arc::new(Standby), &dir);
    let before = dir.text("project.json");
    for (method, path) in [
        ("POST", "/api/v1/channels"),
        ("PATCH", "/api/v1/devices/Line 1/PLC"),
        ("POST", "/api/v1/devices/Line 1/PLC/tags"),
        ("POST", "/api/v1/devices/Line 1/PLC/tags:generate"),
        ("POST", "/api/v1/devices/Line 1/PLC/groups"),
        ("DELETE", "/api/v1/devices/Line 1/PLC/groups/Pumps"),
        ("POST", "/api/v1/project/import"),
    ] {
        let said = api.ask(method, path).by(ADMIN).json(json!({"name": "FLOW_1"})).await.expect(409);
        assert!(said["detail"].as_str().unwrap().contains("(192.0.2.7:8080)"), "{method} {path}: {said}");
    }
    assert_eq!(dir.text("project.json"), before);
    // a question to a device, and what only this node has, is its own affair
    api.post("/api/v1/devices/Line 1/PLC/read-once").by(ADMIN).await.expect(404);
}

/// It has many system tags, and lists them in no order.
struct Large;

impl EngineView for Large {
    fn system_tags(&self, prefix: &str) -> Value {
        let item = |(path, dtype): (String, &str)| json!({"path": path, "dtype": dtype, "value": 1});
        json!({"items": self.system_tag_names(prefix).into_iter().map(item).collect::<Vec<_>>(), "revision": "r"})
    }

    fn system_tag_names(&self, prefix: &str) -> Vec<(String, &'static str)> {
        let all = (0..700).rev().map(|n| format!("Line.D{n:03}._System._Error")).chain(["_System._Time".to_string()]);
        all.filter(|path| path.starts_with(prefix)).map(|path| (path, "bool")).collect()
    }
}

#[tokio::test]
async fn the_system_tags_come_whole_or_a_page_at_a_time() {
    let d = Dir::with_project(&empty_project(), "instance: t\n");
    let a = Api::of(Arc::new(Large), &d);
    let get = async |query: &str| a.read(&format!("/api/v1/system/tags{query}")).await;
    let paths = |page: &Value| -> Vec<String> {
        page["items"].as_array().unwrap().iter().map(|i| i["path"].as_str().unwrap().to_string()).collect()
    };
    // as it always was: all of them, and nothing about pages
    for (query, n) in [("", 701), ("?prefix=", 701), ("?prefix=Line.D00", 10), ("?sort=path", 701)] {
        let whole = get(query).await;
        assert_eq!((paths(&whole).len(), whole.as_object().unwrap().len()), (n, 2), "{query}");
        assert_eq!((&whole["items"][0]["value"], &whole["revision"]), (&json!(1), &json!("r")));
    }
    assert_eq!(get("?prefix=nothing").await, json!({"items": [], "revision": "r"}));
    let page = get("?limit=2&offset=699").await;
    assert_eq!(paths(&page), ["Line.D699._System._Error", "_System._Time"], "sorted by path");
    let numbers = |page: &Value| ["total", "limit", "offset"].map(|name| page[name].as_u64().unwrap());
    assert_eq!((numbers(&page), &page["revision"]), ([701, 2, 699], &json!("r")));
    assert_eq!(page["items"][0], json!({"path": "Line.D699._System._Error", "dtype": "bool", "value": 1}));
    assert_eq!(numbers(&get("?offset=0").await), [701, 500, 0], "a page has 500 by default");
    let page = get("?q=D01&prefix=Line.&limit=3").await;
    assert_eq!((numbers(&page), paths(&page)[0].as_str()), ([10, 3, 0], "Line.D010._System._Error"));
    assert_eq!(numbers(&get("?q=_TIME").await)[0], 1, "whatever the case");
    assert_eq!(numbers(&get("?q=nothing").await), [0, 500, 0]);
    // the page where a tag is
    let page = get("?limit=100&at=Line.D345._System._Error").await;
    assert_eq!((numbers(&page), paths(&page)[45].as_str()), ([701, 100, 300], "Line.D345._System._Error"));
    assert_eq!(numbers(&get("?limit=100&offset=200&at=Line.Gone").await), [701, 100, 200]);
    assert!(paths(&get("?offset=5000").await).is_empty());
    for query in ["?limit=0", "?limit=10001", "?limit=x", "?offset=-1", &format!("?q={}", "x".repeat(201))] {
        a.get(&format!("/api/v1/system/tags{query}")).by(VIEWER).await.expect(422);
    }
}
