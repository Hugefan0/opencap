//! A device as it runs, and what can be asked of it: values, status, plan, identity, a read, a test, a browse, a field
//! check.

use std::future::IntoFuture;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use opentag_api::{EngineView, ReadOnceError};
use opentag_testkit::wait::eventually;
use serde_json::{json, Value};
use tokio::sync::Semaphore;

use crate::client::{detail, people, Api, Dir, ADMIN, OPERATOR, VIEWER};
use crate::engine::{api, Engine, DEV};

#[tokio::test]
async fn the_older_routes_answer_as_the_new_ones_do() {
    let (a, _) = api();
    for (old, new) in [(format!("/devices/{DEV}"), format!("/api/v1/devices/{DEV}/status"))] {
        let detail = a.read(&new).await;
        assert_eq!(detail["id"], DEV);
        assert_eq!(a.read(&old).await, detail);
    }
    let read_once = |prefix: &str| a.post(&format!("{prefix}/devices/{DEV}/read-once"));
    for prefix in ["", "/api/v1"] {
        assert_eq!(a.read(&format!("{prefix}/devices/{DEV}/values")).await["FLOW_1"]["value"], 1.5);
        assert_eq!(read_once(prefix).by(ADMIN).await.expect(200)["FLOW_1"]["value"], 2.0);
        read_once(prefix).by(VIEWER).await.expect(403);
    }
}

#[tokio::test]
async fn an_unknown_device_is_a_404_that_names_it() {
    let (a, _) = api();
    for (path, text) in [
        ("/devices/NOPE/X", "unknown device 'NOPE/X'"),
        ("/devices/NOPE/X/values", "unknown device 'NOPE/X'"),
        ("/api/v1/devices/NOPE/X/status", "device 'NOPE/X' is not polled"),
        ("/api/v1/devices/NOPE/X/values", "device 'NOPE/X' is not polled"),
        ("/api/v1/devices/NOPE/X/plan", "device 'NOPE/X' is not polled"),
        ("/api/v1/devices/NOPE/X/identity", "device 'NOPE/X' is not polled"),
    ] {
        assert_eq!(detail(&a.get(path).by(VIEWER).await.expect(404)), text, "{path}");
    }
    for (path, text) in [
        ("/devices/NOPE/X/read-once", "unknown device 'NOPE/X'"),
        ("/api/v1/devices/NOPE/X/read-once", "device 'NOPE/X' is not polled"),
    ] {
        assert_eq!(detail(&a.post(path).by(ADMIN).await.expect(404)), text, "{path}");
    }
}

#[tokio::test]
async fn the_values_have_their_dtype_and_the_system_tags_on_request() {
    let (a, _) = api();
    let values = a.read(&format!("/api/v1/devices/{DEV}/values")).await;
    assert_eq!(values["FLOW_1"]["dtype"], "float32");
    assert!(values.get("_System._Error").is_none());
    let values = a.read(&format!("/api/v1/devices/{DEV}/values?include_system=true")).await;
    assert_eq!((&values["FLOW_1"]["dtype"], &values["_System._Error"]["dtype"]), (&json!("float32"), &json!("bool")));
    // `tag`, once for each: only these, and a name that is not there is left out
    let names = async |query: &str| {
        let values = a.read(&format!("/api/v1/devices/{DEV}/values?{query}")).await;
        values.as_object().unwrap().iter().map(|(name, v)| format!("{name}:{}", v["dtype"])).collect::<Vec<_>>()
    };
    assert_eq!(names("tag=FLOW_1&tag=NONE").await, ["FLOW_1:\"float32\""]);
    assert!(names("tag=NONE&tag=_System._Error").await.is_empty());
    assert_eq!(names("tag=_System._Error&include_system=true").await, ["_System._Error:\"bool\""]);
    // the older route never had the dtype
    let values = a.read(&format!("/devices/{DEV}/values?include_system=true")).await;
    assert!(values["FLOW_1"].get("dtype").is_none() && values.get("_System._Error").is_some(), "{values}");
}

#[tokio::test]
async fn the_plan_has_the_requests_of_a_cycle() {
    let (a, _) = api();
    assert_eq!(a.read(&format!("/api/v1/devices/{DEV}/plan")).await["blocks"], 1);
}

#[tokio::test]
async fn the_identity_of_a_connected_device_is_asked_for_once() {
    let (a, engine) = api();
    let identity = format!("/api/v1/devices/{DEV}/identity");
    let refresh = format!("{identity}?refresh=true");
    let asked = || engine.identity_asks.load(Ordering::SeqCst);
    // not connected: that is an answer, and nothing to keep
    for _ in 0..2 {
        let answer = a.read(&identity).await;
        assert_eq!((&answer["connected"], &answer["cached"]), (&json!(false), &json!(false)));
    }
    assert_eq!(asked(), 2);
    engine.connected.store(true, Ordering::SeqCst);
    let answer = a.read(&identity).await;
    assert_eq!((&answer["identity"]["vendor"], &answer["cached"]), (&json!("ACME"), &json!(false)));
    let answer = a.read(&identity).await;
    assert_eq!((&answer["cached"], &answer["age_s"]), (&json!(true), &json!(0)));
    assert_eq!(asked(), 3);
    // to ask again is a request to the device: for an admin
    for who in [VIEWER, OPERATOR] {
        a.get(&refresh).by(who).await.expect(403);
    }
    assert_eq!(a.get(&refresh).by(ADMIN).await.expect(200)["cached"], false);
    assert_eq!(asked(), 4);
    // a device that does not say: the answer has the reason
    let answer = a.read("/api/v1/devices/Site 001/BOOM/identity").await;
    assert_eq!((&answer["connected"], &answer["error"]), (&json!(true), &json!("the identity request timed out")));
}

/// A device that takes its time to say who it is, or that does not say.
struct Asked {
    times: AtomicUsize,
    go_on: Semaphore,
    fails: bool,
}

#[async_trait]
impl EngineView for Asked {
    async fn device_identity(&self, _id: &str) -> Result<Value, ReadOnceError> {
        self.times.fetch_add(1, Ordering::SeqCst);
        self.go_on.acquire().await.unwrap().forget();
        if self.fails {
            return Err(ReadOnceError::Failed("no answer".into()));
        }
        Ok(json!({"connected": true, "identity": {"vendor": "ACME"}}))
    }
}

/// Every question takes the time of a poll: what one client has asked is the answer of the others, also when it leaves.
#[tokio::test]
async fn who_a_device_is_gets_asked_once_for_everybody() {
    for fails in [false, true] {
        let engine = Arc::new(Asked { times: AtomicUsize::new(0), go_on: Semaphore::new(0), fails });
        let api = Api::bare(engine.clone(), people());
        let ask = || tokio::spawn(api.get("/api/v1/devices/P/PLC/identity").by(VIEWER).into_future());
        let first = ask();
        eventually("the device is asked", 20, || engine.times.load(Ordering::SeqCst) == 1).await;
        let others: Vec<_> = (0..20).map(|_| ask()).collect();
        first.abort();
        assert!(first.await.is_err(), "the first client is gone");
        engine.go_on.add_permits(100);
        for other in others {
            let said = other.await.unwrap().expect(200);
            assert_eq!((&said["cached"], said.get("error").is_some()), (&json!(true), fails), "{said}");
        }
        assert_eq!(engine.times.load(Ordering::SeqCst), 1, "fails: {fails}");
    }
}

#[tokio::test]
async fn an_unsaved_device_is_tested_by_an_admin() {
    let (a, _) = api();
    let test = |who: &str| a.post("/api/v1/devices/test").by(who);
    let device = json!({"host": "192.0.2.1", "driver": "modbus_tcp"});
    test(VIEWER).json(device.clone()).await.expect(403);
    assert_eq!(test(ADMIN).json(device).await.expect(200)["echo"], "192.0.2.1");
    test(ADMIN).body("{").await.expect(422);
    let refused = test(ADMIN).json(json!({"driver": "bad"})).await.expect(422);
    assert_eq!(detail(&refused), "device: unknown driver");
}

#[tokio::test]
async fn a_browse_marks_what_the_device_reads_already() {
    let tag = |name: &str, address: &str, dtype: &str| json!({"name": name, "address": address, "dtype": dtype});
    let project = json!({"version": 2, "channels": [{"name": "Site 001", "devices": [
        {"id": "Site 001/PLC", "channel": "Site 001", "name": "PLC", "driver": "modbus_tcp", "host": "192.0.2.1",
         "port": 502, "tags": [tag("Count", "Count", "int32"), tag("R1", "1", "int16")]}]}]});
    let d = Dir::with_project(&project, "instance: t\n");
    let a = Api::of(Arc::new(Engine::default()), &d);
    let plc = "/api/v1/devices/Site 001/PLC/browse";
    a.get(plc).by(VIEWER).await.expect(403);
    a.post(plc).by(VIEWER).json(json!({})).await.expect(403);

    let found = a.get(&format!("{plc}?depth=2&limit=7&parent=Program:Main")).by(ADMIN).await.expect(200);
    assert_eq!((&found["truncated"], &found["parent"]), (&json!(true), &json!("Program:Main")));
    assert_eq!(found["notes"], json!(["limit 7"]));
    let nodes = &found["nodes"];
    assert_eq!(nodes[0]["kind"], "folder");
    assert_eq!((&nodes[1]["present"], &nodes[1]["tag"]), (&json!(true), &json!("Count")), "a tag reads this address");
    assert!(nodes[2].get("present").is_none(), "{found}");
    assert_eq!(a.post(plc).by(ADMIN).json(json!({"depth": 3})).await.expect(200)["depth"], 3);

    for (query, status) in [("depth=99", 422), ("limit=0", 422)] {
        a.get(&format!("{plc}?{query}")).by(ADMIN).await.expect(status);
    }
    a.get("/api/v1/devices/Site 001/NOPE/browse").by(ADMIN).await.expect(404);
    let refused = a.get("/api/v1/devices/Site 001/S7/browse").by(ADMIN).await.expect(409);
    assert!(detail(&refused).contains("s7:"), "{refused}");
    a.get("/api/v1/devices/Site 001/DOWN/browse").by(ADMIN).await.expect(502);

    // a device that is not saved yet, as the wizard has it
    let unsaved = |body| a.post("/api/v1/devices/browse").by(ADMIN).json(body);
    assert_eq!(unsaved(json!({"device": {"driver": "x"}})).await.expect(200)["device"], "");
    unsaved(json!({"device": {"driver": "bad"}})).await.expect(422);
    unsaved(json!({})).await.expect(422);
}

#[tokio::test]
async fn a_field_check_is_for_an_admin_and_its_settings_have_bounds() {
    let (a, _) = api();
    let check = |device: &str| a.post(&format!("/api/v1/devices/Site 001/{device}/field-check"));
    check("PLC").by(VIEWER).json(json!({})).await.expect(403);
    assert_eq!(check("PLC").by(ADMIN).await.expect(200)["report"]["cycles"], 10);
    let done = check("PLC").by(ADMIN).json(json!({"cycles": 100, "redact_names": true})).await.expect(200);
    assert_eq!((&done["report"]["cycles"], &done["report"]["redact_names"]), (&json!(100), &json!(true)));
    assert_eq!(done["log"], json!(["pass config"]));
    for bad in [r#"{"cycles": 0}"#, r#"{"cycles": 101}"#, r#"{"cycles": "ten"}"#, r#"{"expect": 5}"#, "{"] {
        check("PLC").by(ADMIN).body(bad).await.expect(422);
    }
    let refused = check("PLC").by(ADMIN).json(json!({"expect": "bad"})).await.expect(422);
    assert!(detail(&refused).contains("row 1"), "{refused}");
    check("NOPE").by(ADMIN).json(json!({})).await.expect(404);
    check("NOCHECK").by(ADMIN).json(json!({})).await.expect(409);
}
