//! Long actions (D-784): `Prefer: respond-async`, `GET /api/v1/jobs/{id}`, the limit, and who may read a job. How long a
//! job is kept is tested where the jobs are (`src/jobs.rs`), on a clock of its own.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Semaphore;

use opentag_api::{BrowseFailure, BrowseTarget, EngineView};
use opentag_core::config::DType;
use opentag_core::driver::{BrowseNode, BrowseRequest, BrowseResult};
use opentag_testkit::wait::eventually;

use crate::client::{password, people, Api, Dir, ADMIN, VIEWER};

/// A browse waits here until the test lets it go.
struct Slow(Semaphore);

#[async_trait]
impl EngineView for Slow {
    async fn browse_device(&self, target: BrowseTarget, _: BrowseRequest) -> Result<BrowseResult, BrowseFailure> {
        self.0.acquire().await.expect("never closed").forget();
        match target {
            BrowseTarget::Device(id) if id.ends_with("/DOWN") => Err(BrowseFailure::Failed("connect failed".into())),
            _ => Ok(BrowseResult {
                nodes: vec![BrowseNode::tag("Count", None, "Count", "Count", Some(DType::Int32))],
                truncated: false,
                notes: Vec::new(),
            }),
        }
    }
}

fn slow() -> Arc<Slow> {
    Arc::new(Slow(Semaphore::new(0)))
}

const BROWSE: &str = "/api/v1/devices/Line 1/PLC/browse";

/// Start a job and give back its address.
async fn start(a: &Api, who: &str, path: &str, body: Value) -> String {
    let answer = a.post(path).by(who).header("Prefer", "respond-async").json(body).await;
    assert_eq!(answer.status, 202, "{}", answer.body);
    let href = answer.header("location").to_string();
    assert_eq!((&answer.body["href"], &answer.body["state"]), (&json!(href), &json!("running")));
    assert_eq!(answer.header("preference-applied"), "respond-async");
    href
}

async fn ended(a: &Api, who: &str, href: &str) -> Value {
    let mut job = Value::Null;
    for _ in 0..10_000 {
        job = a.get(href).by(who).await.expect(200);
        if job["state"] != "running" {
            return job;
        }
        tokio::task::yield_now().await;
    }
    panic!("the job does not end: {job}");
}

#[tokio::test]
async fn a_browse_that_asks_not_to_wait_is_a_job_with_the_answer_of_the_browse() {
    let engine = slow();
    let a = Api::bare(engine.clone(), people());
    let href = start(&a, ADMIN, BROWSE, json!({"depth": 2})).await;
    assert!(href.starts_with("/api/v1/jobs/"), "{href}");
    let job = a.get(&href).by(ADMIN).await.expect(200);
    assert_eq!((&job["state"], &job["result"], &job["ttl_s"]), (&json!("running"), &Value::Null, &json!(30)));

    engine.0.add_permits(2);
    let job = ended(&a, ADMIN, &href).await;
    assert_eq!((&job["state"], &job["error"], &job["action"]), (&json!("done"), &Value::Null, &json!("browse")));
    // without the header it waits, as before, and answers what the job holds
    let now = a.post(BROWSE).by(ADMIN).json(json!({"depth": 2})).await.expect(200);
    assert_eq!(job["result"], now);

    for ttl in [json!(0), json!(301), json!("x")] {
        let body = json!({"ttl_s": ttl});
        a.post(BROWSE).by(ADMIN).header("Prefer", "respond-async").json(body).await.expect(422);
    }
    a.get("/api/v1/jobs/nope").by(ADMIN).await.expect(404);
}

#[tokio::test]
async fn a_job_that_fails_says_why() {
    let engine = slow();
    engine.0.add_permits(1);
    let a = Api::bare(engine, people());
    let href = start(&a, ADMIN, "/api/v1/devices/Line 1/DOWN/browse", json!({"ttl_s": 300})).await;
    let job = ended(&a, ADMIN, &href).await;
    assert_eq!(
        (&job["state"], &job["error"], &job["ttl_s"]),
        (&json!("failed"), &json!("connect failed"), &json!(300))
    );
}

#[tokio::test]
async fn one_browse_more_than_may_run_is_told_to_come_back() {
    let engine = slow();
    let a = Api::bare(engine.clone(), people());
    let mut jobs = Vec::new();
    for _ in 0..4 {
        jobs.push(start(&a, ADMIN, BROWSE, json!({})).await);
    }
    let refused = a.post(BROWSE).by(ADMIN).header("Prefer", "respond-async").json(json!({})).await;
    assert_eq!((refused.status.as_u16(), refused.header("retry-after")), (429, "2"), "{}", refused.body);
    engine.0.add_permits(5);
    ended(&a, ADMIN, &jobs[0]).await;
    start(&a, ADMIN, BROWSE, json!({})).await;
}

/// D-764: what a job found is of the station of its device.
#[tokio::test]
async fn a_job_is_read_only_with_its_permission_at_the_station_of_its_device() {
    let channel = |name: &str| {
        json!({"name": name, "devices": [{"id": format!("{name}/PLC"), "channel": name, "name": "PLC",
               "driver": "simulator", "host": "192.0.2.1", "port": 1, "tags": []}]})
    };
    let project = json!({"version": 2, "channels": [channel("Line 1"), channel("Line 2")]});
    let d = Dir::with_project(&project, "instance: t\n");
    let engine = slow();
    engine.0.add_permits(100);
    let a = Api::of(engine.clone(), &d);
    for (name, station, right) in [("eve", "Line 1", "edit"), ("max", "Line 2", "edit"), ("ray", "Line 2", "read")] {
        let user = json!({"name": name, "stations": {station: [right]}, "password": password(name),
                          "change_password": false});
        a.post("/api/v1/users").by(ADMIN).json(user).await.expect(201);
    }

    let there = start(&a, "max", "/api/v1/devices/Line 2/PLC/browse", json!({})).await;
    assert_eq!(ended(&a, "max", &there).await["started_by"], "max");
    a.get(&there).by(ADMIN).await.expect(200);
    for other in ["eve", "ray", VIEWER] {
        let refused = a.get(&there).by(other).await.expect(404);
        assert!(!refused.to_string().contains("Line 2"), "{other}: {refused}");
    }

    // a device that is not saved is of no station: only who asked
    let device = json!({"device": {"driver": "modbus_tcp"}});
    let unsaved = start(&a, "max", "/api/v1/devices/browse", device).await;
    assert_eq!(ended(&a, "max", &unsaved).await["device"], Value::Null);
    a.get(&unsaved).by(ADMIN).await.expect(404);
    a.get(&unsaved).by("eve").await.expect(404);
    eventually("the browses have been made", 20, || engine.0.available_permits() == 98).await;
}

#[tokio::test]
async fn the_paths_of_plug_ins_are_reserved_and_serve_nothing() {
    let a = Api::bare(slow(), people());
    for path in ["/api/v1/plugins", "/api/v1/plugins/sink/x"] {
        a.get(path).by(ADMIN).await.expect(404);
    }
}
