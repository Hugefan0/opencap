//! docs/spec/alarms.md section 8 over HTTP: the active list, the history, acknowledgement (roles, audit, refusals) and
//! the definitions of a project v2.

use std::sync::Arc;

use opentag_alarms::{Now, Service};
use opentag_api::{router, ApiOptions, EngineView};
use opentag_core::config::load_config;
use opentag_core::value::{TagValue, Value as Tv};
use serde_json::{json, Value};

use crate::client::{detail, people, put_document, revision, Api, Dir, ADMIN, OPERATOR, VIEWER};

const DEVICE: &str = "Plant A/PLC1";
const DEFINITIONS: &str = "/api/v1/alarms/definitions";

/// An engine with this alarm service, or with a file that cannot be opened.
struct Alarms(Option<Arc<Service>>);

impl EngineView for Alarms {
    fn alarms(&self) -> Result<Arc<Service>, String> {
        self.0.clone().ok_or_else(|| "the alarm file cannot be opened: no space".into())
    }
}

fn project() -> Value {
    json!({"version": 2, "revision": 1, "channels": [{"name": "Plant A", "devices": [
    {"id": DEVICE, "channel": "Plant A", "name": "PLC1", "driver": "simulator", "host": "192.0.2.1", "port": 1,
     "tags": [{"name": "LEVEL", "address": "1", "dtype": "float32"}, {"name": "TRIP", "address": "2", "dtype": "bool"}]}]}],
    "derived": [{"id": "twice", "path": "Derived/Calc/TWICE", "dtype": "float64", "inputs": {"a": "Plant A/PLC1/LEVEL"},
                 "expression": "a * 2"}],
    "alarms": [
        {"id": "level", "tag": "Plant A/PLC1/LEVEL", "type": "limit", "limits": {"hi": {"value": 80}}},
        {"id": "trip", "tag": "Plant A/PLC1/TRIP", "type": "digital", "severity": 900},
    ]})
}

/// The directory comes first, so that it is dropped last: Windows refuses to delete a file that is open.
fn setup() -> (Dir, Arc<Service>, Api) {
    let d = Dir::with_project(&project(), "instance: t\n");
    let loaded = load_config(&d).unwrap();
    let s = Service::open(&d.join("alarms.sqlite"), &loaded.poller.alarms).unwrap();
    s.configure(&loaded.alarms, &loaded.channels, &loaded.poller.alarms, Now::real());
    let a = Api::of(Arc::new(Alarms(Some(s.clone()))), &d);
    (d, s, a)
}

fn feed(s: &Service, tag: &str, v: Tv) {
    let now = Now::real();
    s.observe(DEVICE, [(tag, &TagValue::good(v, now.utc))], now);
}

#[tokio::test]
async fn list_acknowledge_and_history() {
    let (d, s, a) = setup();
    let empty = a.read("/api/v1/alarms").await;
    assert_eq!((&empty["supported"], &empty["total"]), (&json!(true), &json!(0)));
    assert_eq!(empty["summary"]["highest_severity"], Value::Null);
    feed(&s, "LEVEL", Tv::Float(85.0));
    feed(&s, "TRIP", Tv::Bool(true));
    let list = a.read("/api/v1/alarms").await;
    assert_eq!(list["total"], 2);
    let first = &list["items"][0];
    assert_eq!(
        (&first["key"], &first["state"], &first["priority"], &first["tag"]),
        (&json!("trip:state"), &json!("active"), &json!("critical"), &json!("Plant A/PLC1/TRIP"))
    );
    assert_eq!(list["summary"]["unacknowledged"], 2);
    let filtered = a.read("/api/v1/alarms?tag=level&state=active,unacked_cleared&limit=1").await;
    assert_eq!((&filtered["total"], &filtered["items"][0]["key"]), (&json!(1), &json!("level:hi")));
    for bad in ["state=on", "min_severity=0", "sort=colour", "order=up", "limit=0", "offset=-1"] {
        a.get(&format!("/api/v1/alarms?{bad}")).by(VIEWER).await.expect(422);
    }

    // a viewer may not acknowledge; an operator may, and nothing else an operator posts is let through
    let ack = || a.post("/api/v1/alarms/level:hi/ack");
    ack().by(VIEWER).json(json!({})).await.expect(403);
    for path in [DEFINITIONS, "/api/v1/reload", "/api/v1/streams"] {
        a.post(path).by(OPERATOR).json(json!({})).await.expect(403);
    }
    ack().by(OPERATOR).json(json!({"who": "x"})).await.expect(422);
    ack().by(OPERATOR).json(json!({"comment": "c".repeat(501)})).await.expect(422);
    ack().by(OPERATOR).json(json!({"occurrence": 9})).await.expect(409);
    a.post("/api/v1/alarms/nope:hi/ack").by(OPERATOR).json(json!({})).await.expect(404);
    assert!(d.audited().is_empty(), "a refused acknowledgement is not audited");

    let done = ack().by(OPERATOR).json(json!({"occurrence": 1, "comment": "checking"})).await.expect(200);
    assert_eq!((&done["state"], &done["ack_by"]), (&json!("acknowledged"), &json!("shift")));
    assert!(done["ack_at"].is_string());
    ack().by(OPERATOR).json(json!({})).await.expect(409);
    let line = &d.audited()[0];
    assert_eq!(
        (&line["action"], &line["who"], &line["role"], &line["target"]),
        (&json!("alarm.ack"), &json!("shift"), &json!("operator"), &json!("level:hi"))
    );
    assert_eq!((&line["detail"]["occurrence"], &line["detail"]["comment"]), (&json!(1), &json!("checking")));
    assert!(line["ts"].is_string());

    // no body at all is fine for ack-all
    let ack_all = || a.post("/api/v1/alarms/ack-all");
    let all = ack_all().by(ADMIN).await.expect(200);
    assert_eq!((&all["acknowledged"], &all["keys"]), (&json!(1), &json!(["trip:state"])));
    assert_eq!(d.actions(), ["alarm.ack", "alarm.ack_all"]);
    ack_all().by(OPERATOR).json(json!({"min_severity": 1500})).await.expect(422);
    assert_eq!(ack_all().by(OPERATOR).json(json!({})).await.expect(200)["acknowledged"], 0);
    assert_eq!(d.audited().len(), 2, "nothing to do: nothing audited");

    feed(&s, "LEVEL", Tv::Float(10.0));
    let h = a.read("/api/v1/alarms/history?limit=2").await;
    assert_eq!(h["items"][0]["event"], "cleared");
    assert_eq!((&h["items"][1]["event"], &h["items"][1]["who"]), (&json!("acknowledged"), &json!("boss")));
    let before = h["next_before"].as_i64().unwrap();
    let rest = a.read(&format!("/api/v1/alarms/history?before={before}")).await;
    assert_eq!((rest["items"].as_array().unwrap().len(), &rest["next_before"]), (3, &Value::Null));
    let one =
        a.read("/api/v1/alarms/history?alarm=level&event=activated&min_severity=600&from=2020-01-01T00:00:00Z").await;
    assert_eq!(one["items"].as_array().unwrap().len(), 1);
    let none = a.read("/api/v1/alarms/history?to=2020-01-01T00:00:00%2B05:30").await;
    assert_eq!(none["items"], json!([]));
    for bad in ["from=yesterday", "event=raised", "limit=1001", "before=x"] {
        a.get(&format!("/api/v1/alarms/history?{bad}")).by(VIEWER).await.expect(422);
    }
}

#[tokio::test]
async fn an_acknowledgement_that_cannot_be_audited_is_not_made() {
    let (d, s, _) = setup();
    // the audit path is a directory: nothing can be appended
    std::fs::create_dir(d.join("audit-dir")).unwrap();
    let (config_dir, audit_path) = (Some(d.to_path_buf()), Some(d.join("audit-dir")));
    let options = ApiOptions { config_dir, audit_path, ..Default::default() };
    let a = Api::new(router(Arc::new(Alarms(Some(s.clone()))), people(), options));
    feed(&s, "TRIP", Tv::Bool(true));
    a.post("/api/v1/alarms/trip:state/ack").by(OPERATOR).json(json!({})).await.expect(503);
    a.post("/api/v1/alarms/ack-all").by(OPERATOR).json(json!({})).await.expect(503);
    assert_eq!(a.read("/api/v1/alarms").await["summary"]["unacknowledged"], 1);
}

#[tokio::test]
async fn definitions_are_edited_with_the_rules_of_config_writes() {
    let (d, _s, a) = setup();
    let list = a.read(DEFINITIONS).await;
    assert_eq!((&list["supported"], &list["total"], &list["problems"]), (&json!(true), &json!(2), &json!([])));
    let rev = revision(&list);
    let new = json!({"id": "low", "tag": "Plant A/PLC1/LEVEL", "type": "limit", "limits": {"lo": {"value": 5}}});
    let post = |body: &Value| a.post(DEFINITIONS).json(body.clone());
    post(&new).by(OPERATOR).at(&rev).await.expect(403);
    post(&new).by(ADMIN).await.expect(428);
    post(&new).by(ADMIN).at("0000").await.expect(412);
    for (body, loc) in [
        (json!({"id": "x", "tag": "Plant A/PLC1/NOPE", "type": "digital"}), json!(["alarms", "x", "tag"])),
        (
            json!({"id": "x", "tag": "Plant A/PLC1/TRIP", "type": "limit", "limits": {"hi": {"value": 1}}}),
            json!(["alarms", "x", "tag"]),
        ),
        (
            json!({"id": "x", "tag": "Plant A/PLC1/LEVEL", "type": "limit", "limits": {"hi": {"value": 1, "severity": 2000}}}),
            json!(["alarms", "x", "limits", "hi", "severity"]),
        ),
    ] {
        let refused = post(&body).by(ADMIN).at(&rev).await.expect(422);
        assert_eq!(refused["detail"][0]["loc"], loc, "{body}: {refused}");
    }
    let made = post(&new).by(ADMIN).at(&rev).await;
    assert_eq!(made.header("Location"), "/api/v1/alarms/definitions/low");
    let rev = revision(&made.expect(201));
    post(&new).by(ADMIN).at(&rev).await.expect(409);
    let low = "/api/v1/alarms/definitions/low";
    let one = a.get(low).by(VIEWER).await;
    assert_eq!(one.header("ETag"), format!("\"{rev}\""));
    assert_eq!(one.expect(200)["limits"]["lo"]["value"], 5.0);

    let mut changed = new.clone();
    changed["on_delay_ms"] = json!(2000);
    let put = a.put(low).by(ADMIN).at(&rev).json(changed).await.expect(200);
    let gone = a.delete(low).by(ADMIN).at(&revision(&put)).await.expect(200);
    a.delete(low).by(ADMIN).at(&revision(&gone)).await.expect(404);
    a.get(low).by(VIEWER).await.expect(404);
    assert_eq!(d.actions(), ["alarm.create", "alarm.update", "alarm.delete"]);

    // a derived tag's path is a tag like any other
    let derived = json!({"id": "twice", "tag": "Derived/Calc/TWICE", "type": "limit", "limits": {"hi": {"value": 1}}});
    a.edit("POST", DEFINITIONS, derived).await.expect(201);
    assert!(load_config(&d).unwrap().warnings.iter().all(|w| !w.contains("alarm ")));

    // a tag that disappears by hand leaves the definition listed with its problem, and the project still loads
    let mut project = d.project();
    project["channels"][0]["devices"][0]["tags"].as_array_mut().unwrap().pop();
    put_document(&d, "project.json", project.to_string());
    assert_eq!(a.read(DEFINITIONS).await["problems"][0]["id"], "trip");
    assert!(load_config(&d).unwrap().warnings.iter().any(|w| w.contains("alarm trip")));
}

#[tokio::test]
async fn a_directory_without_a_project_and_an_engine_without_alarms() {
    let d = Dir::with_the_old_layout();
    let a = Api::of(Arc::new(Alarms(None)), &d);
    let list = a.read(DEFINITIONS).await;
    assert_eq!((&list["supported"], &list["definitions"]), (&json!(false), &json!([])));
    let new = json!({"id": "x", "tag": "a/b/c", "type": "digital"});
    a.post(DEFINITIONS).by(ADMIN).at(&revision(&list)).json(new).await.expect(409);
    assert!(!d.join("project.json").exists());
    for (method, path) in
        [("GET", "/api/v1/alarms"), ("GET", "/api/v1/alarms/history"), ("POST", "/api/v1/alarms/ack-all")]
    {
        let refused = a.ask(method, path).by(ADMIN).await.expect(503);
        assert!(detail(&refused).contains("no space"), "{refused}");
    }
}
