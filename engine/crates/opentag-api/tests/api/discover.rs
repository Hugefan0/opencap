//! The search for devices (D-755): who may start it and see what it found, what refuses it before anything is sent, what the audit
//! log has of it, and what the project adds to the devices that were found. The engine is faked: nothing here sends anything.

use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use opentag_api::{
    router, ApiOptions, DiscoveredDevice, DiscoveryFailure, DiscoveryRequest, DiscoveryRun, DiscoveryState, EngineView,
};
use opentag_core::discover::{Found, Range};
use serde_json::{json, Map, Value};

use crate::client::{auth_in, detail, people, Api, Ask, Dir, ADMIN, OPERATOR, VIEWER};
use crate::openapi_drift::contract;

const DISCOVER: &str = "/api/v1/channels/Line 1/discover";
const METHODS: [&str; 4] = ["GET", "HEAD", "POST", "DELETE"];

/// An engine that never asks the network. `run` is its last search.
#[derive(Default)]
struct Plant {
    run: Mutex<Option<DiscoveryRun>>,
    /// Why it starts no search, if it does not.
    refuses: Mutex<Option<DiscoveryFailure>>,
    /// The audit log of the node, to look at when the first question would go out.
    log: Mutex<String>,
    /// The entries that were in it at that time.
    entries_before_the_first_question: Mutex<Vec<usize>>,
}

impl Plant {
    fn set(&self, change: impl FnOnce(&mut DiscoveryRun)) {
        change(self.run.lock().unwrap().as_mut().expect("a search was started"));
    }

    /// Has a search been started?
    fn is_untouched(&self) -> bool {
        self.run.lock().unwrap().is_none()
    }
}

#[async_trait]
impl EngineView for Plant {
    fn drivers(&self) -> Vec<Value> {
        let driver = |name: &str, looks: bool| json!({"name": name, "supports_discovery": looks});
        vec![driver("ab_logix", true), driver("modbus_tcp", false)]
    }

    fn discovery_start(
        &self,
        request: DiscoveryRequest,
        record: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<DiscoveryRun, DiscoveryFailure> {
        if let Some(why) = self.refuses.lock().unwrap().clone() {
            return Err(why);
        }
        record().map_err(DiscoveryFailure::Audit)?;
        let log = std::fs::read_to_string(&*self.log.lock().unwrap()).unwrap_or_default();
        let entries = log.lines().filter(|line| line.contains("discovery.start")).count();
        self.entries_before_the_first_question.lock().unwrap().push(entries);
        let run = DiscoveryRun {
            request,
            state: DiscoveryState::Running,
            started_at: Utc.with_ymd_and_hms(2027, 1, 11, 8, 0, 0).unwrap(),
            elapsed: Duration::ZERO,
            asked: 0,
            devices: Vec::new(),
        };
        *self.run.lock().unwrap() = Some(run.clone());
        Ok(run)
    }

    fn discovery_state(&self, channel: &str) -> Option<DiscoveryRun> {
        self.run.lock().unwrap().clone().filter(|run| run.request.channel == channel)
    }

    async fn discovery_cancel(&self, channel: &str, _who: &str) -> Option<DiscoveryRun> {
        let mut last = self.run.lock().unwrap();
        let runs = |run: &&mut DiscoveryRun| run.request.channel == channel && run.state == DiscoveryState::Running;
        let run = last.as_mut().filter(runs)?;
        run.state = DiscoveryState::Cancelled;
        Some(run.clone())
    }
}

/// `Line 1` has a device at 192.0.2.9 and one at 192.0.2.12, with a blank before and after the address. `Line 2` has another one at
/// 192.0.2.9, and one at 192.0.2.4.
fn project() -> Value {
    let device = |channel: &str, name: &str, host: &str| {
        json!({"id": format!("{channel}/{name}"), "channel": channel, "name": name, "driver": "simulator", "host": host,
               "port": 1, "tags": []})
    };
    json!({"version": 2, "channels": [
        {"name": "Line 1", "devices": [device("Line 1", "Fan_9", "192.0.2.9"), device("Line 1", "pump_12", " 192.0.2.12 ")]},
        {"name": "Line 2", "devices": [device("Line 2", "Mixer_20", "192.0.2.9"), device("Line 2", "Valve", "192.0.2.4")]}]})
}

fn setup() -> (Dir, Api, Arc<Plant>) {
    let d = Dir::with_project(&project(), "instance: t\n");
    let plant = Arc::new(Plant::default());
    *plant.log.lock().unwrap() = d.join("audit.jsonl").display().to_string();
    let a = Api::of(plant.clone(), &d);
    (d, a, plant)
}

fn body() -> Value {
    json!({"driver": "ab_logix", "range": "192.0.2.0/28", "timeout_ms": 2000})
}

fn start(a: &Api) -> Ask {
    a.post(DISCOVER).by(ADMIN).json(body())
}

fn found(host: [u8; 4], product: &str) -> DiscoveredDevice {
    let identity = Map::from_iter([("product_name".to_string(), json!(product))]);
    let found = Found { identity, driver: "ab_logix", params: Map::new(), hint: None };
    DiscoveredDevice { host: Ipv4Addr::from(host), port: 44818, found }
}

#[tokio::test]
async fn only_an_admin_may_look_for_devices_and_see_what_was_found() {
    let (d, a, plant) = setup();
    start(&a).await.expect(202);
    for who in [OPERATOR, VIEWER] {
        for method in METHODS {
            let refused = a.ask(method, DISCOVER).by(who).json(body()).await;
            assert_eq!(refused.status, 403, "{who} {method}");
            assert!(method == "HEAD" || refused.body["reason"] == "role", "{who} {method}: {}", refused.body);
        }
        a.get("/api/v1/channels/Line 1").by(who).await.expect(200);
    }
    a.get(DISCOVER).await.expect(401);
    a.get(DISCOVER).by(ADMIN).await.expect(200);
    a.ask("HEAD", DISCOVER).by(ADMIN).await.expect(200);
    assert_eq!(plant.run.lock().unwrap().as_ref().unwrap().state, DiscoveryState::Running, "nobody has ended it");
    assert_eq!(d.actions(), ["discovery.start"]);
}

#[tokio::test]
async fn without_any_account_nobody_looks_for_devices_or_sees_what_was_found() {
    let d = Dir::with_project(&project(), "");
    let plant = Arc::new(Plant::default());
    let a = Api::with(plant.clone(), auth_in(&d), &d);
    a.get("/api/v1/channels/Line 1").await.expect(200);
    for method in METHODS {
        let refused = a.ask(method, DISCOVER).json(body()).await;
        assert_eq!(refused.status, 403, "{method}");
        assert!(method == "HEAD" || refused.body["reason"] == "no_accounts", "{method}: {}", refused.body);
    }
    assert!(plant.is_untouched());
}

#[tokio::test]
async fn a_search_is_started_and_followed_to_its_end() {
    let (d, a, plant) = setup();
    let idle = a.get(DISCOVER).by(ADMIN).await.expect(200);
    let nothing = json!({"channel": "Line 1", "state": "idle", "driver": null, "range": null, "started_at": null,
                         "elapsed_ms": 0, "addresses": 0, "asked": 0, "limit_reached": false, "error": null, "devices": []});
    assert_eq!(idle, nothing);

    let mut expected = json!({"channel": "Line 1", "state": "running", "driver": "ab_logix", "range": "192.0.2.0/28",
                              "started_at": "2027-01-11T08:00:00Z", "elapsed_ms": 0, "addresses": 14, "asked": 0,
                              "limit_reached": false, "error": null, "devices": []});
    assert_eq!(start(&a).await.expect(202), expected);
    let request = plant.run.lock().unwrap().as_ref().unwrap().request.clone();
    let range = Range::parse("192.0.2.0/28").unwrap();
    let (channel, driver, timeout) = ("Line 1".into(), "ab_logix".into(), Duration::from_secs(2));
    assert_eq!(request, DiscoveryRequest { channel, driver, range, timeout, who: ADMIN.into() });

    let entry = &d.audited()[0];
    assert_eq!((&entry["action"], &entry["target"]), (&json!("discovery.start"), &json!("Line 1")));
    assert_eq!((&entry["who"], &entry["role"], &entry["via"]), (&json!(ADMIN), &json!("admin"), &json!("api")));
    let asked_for = json!({"driver": "ab_logix", "range": "192.0.2.0/28", "addresses": 14, "timeout_ms": 2000});
    assert_eq!(entry["detail"], asked_for);
    assert_eq!(*plant.entries_before_the_first_question.lock().unwrap(), [1], "it is recorded before it is done");

    // a driver this engine does not have is named all the same
    let identity = json!({"vendor": "Rockwell Automation/Allen-Bradley", "product_name": "1761-NET-ENI", "product_code": 166,
                          "device_type": 12, "revision": "3.21", "serial": 1623261166_u32});
    plant.set(|run| {
        run.state = DiscoveryState::Done;
        (run.asked, run.elapsed) = (14, Duration::from_millis(13_400));
        let found = Found {
            identity: identity.as_object().unwrap().clone(),
            driver: "ab_pccc",
            params: Map::from_iter([("micro800".into(), json!(true))]),
            hint: Some("slot"),
        };
        run.devices.push(DiscoveredDevice { host: Ipv4Addr::new(192, 0, 2, 3), port: 44818, found });
    });
    expected["state"] = json!("done");
    expected["asked"] = json!(14);
    expected["elapsed_ms"] = json!(13_400);
    expected["devices"] = json!([{"host": "192.0.2.3", "port": 44818, "driver": "ab_pccc", "name": "1761-NET-ENI_3",
        "params": {"micro800": true}, "hint": "slot", "present": null, "identity": identity}]);
    assert_eq!(a.get(DISCOVER).by(ADMIN).await.expect(200), expected);

    // another channel has no search
    let other = a.get("/api/v1/channels/Line 2/discover").by(ADMIN).await.expect(200);
    assert_eq!((&other["channel"], &other["state"]), (&json!("Line 2"), &json!("idle")));
    assert_eq!(d.actions(), ["discovery.start"], "to look at it is no entry");
}

#[tokio::test]
async fn a_search_that_cannot_ask_says_why() {
    let (_d, a, plant) = setup();
    let long = json!({"driver": "ab_logix", "range": "192.168.0.0/16"});
    let started = a.post(DISCOVER).by(ADMIN).json(long).await.expect(202);
    assert_eq!((&started["addresses"], &started["limit_reached"]), (&json!(256), &json!(true)));
    let timeout = plant.run.lock().unwrap().as_ref().unwrap().request.timeout;
    assert_eq!(timeout, Duration::from_millis(2500), "the default");
    plant.set(|run| run.state = DiscoveryState::Failed("Permission denied (os error 13)".into()));
    let failed = a.get(DISCOVER).by(ADMIN).await.expect(200);
    assert_eq!((&failed["state"], &failed["error"]), (&json!("failed"), &json!("Permission denied (os error 13)")));
}

#[tokio::test]
async fn what_is_wrong_with_the_request_is_said_before_anything_is_done() {
    let (d, a, plant) = setup();
    let with = |key: &str, value: Value| {
        let mut body = body();
        body[key] = value;
        body
    };
    for (body, field, text) in [
        (with("range", json!("8.8.8.0/24")), "range", "8.8.8.0/24 is not a private network"),
        (with("range", json!("100.64.0.0/24")), "range", "100.64.0.0/24 is not a private network"),
        (with("range", json!("plc.example")), "range", "is not a range of addresses"),
        (with("range", json!("192.0.2.1:44818")), "range", "leave out the port"),
        (with("range", json!(5)), "range", "range has to be text"),
        (with("range", json!(null)), "range", "range is required"),
        (with("driver", json!("nope")), "driver", "unknown driver \"nope\""),
        (with("driver", json!(null)), "driver", "driver is required"),
        (with("timeout_ms", json!(499)), "timeout_ms", "the timeout has to be 500 to 5000 ms, not 499"),
        (with("timeout_ms", json!(5001)), "timeout_ms", "the timeout has to be 500 to 5000 ms, not 5001"),
        (with("timeout_ms", json!(-1)), "timeout_ms", "has to be a whole number of milliseconds"),
        (with("timeout_ms", json!("2000")), "timeout_ms", "has to be a whole number of milliseconds"),
        (with("pace_ms", json!(1)), "pace_ms", "there is no such field here"),
    ] {
        let refused = a.post(DISCOVER).by(ADMIN).json(body.clone()).await.expect(422);
        let fault = &refused["detail"][0];
        assert_eq!(fault["loc"], json!(["body", field]), "{body}: {refused}");
        assert!(fault["msg"].as_str().unwrap().contains(text), "{body}: {refused}");
    }
    a.post(DISCOVER).by(ADMIN).body("{").await.expect(422);
    a.post(DISCOVER).by(ADMIN).await.expect(422);

    // `enip` can look for devices in another build, and this engine does not have it
    for driver in ["modbus_tcp", "enip"] {
        let refused = a.post(DISCOVER).by(ADMIN).json(with("driver", json!(driver))).await.expect(409);
        assert_eq!(detail(&refused), format!("{driver}: this driver cannot look for devices"));
    }
    for method in ["GET", "POST"] {
        let unknown = a.ask(method, "/api/v1/channels/Line 3/discover").by(ADMIN).json(body()).await.expect(404);
        assert_eq!(detail(&unknown), "unknown channel 'Line 3'");
    }
    a.put(DISCOVER).by(ADMIN).json(body()).await.expect(405);
    assert!(plant.is_untouched());
    assert!(d.audited().is_empty(), "nothing of a refusal is recorded");
}

#[tokio::test]
async fn a_body_that_is_too_large_is_refused_as_the_contract_says() {
    let (_d, a, plant) = setup();
    a.post(DISCOVER).by(ADMIN).body(vec![b' '; (1 << 20) + 1]).await.expect(413);
    let answers = &contract()["paths"]["/api/v1/channels/{channel}/discover"]["post"]["responses"];
    assert!(answers["413"].is_object(), "{answers}");
    assert!(plant.is_untouched());
}

#[tokio::test]
async fn a_search_that_the_engine_refuses_is_not_recorded() {
    let (d, a, plant) = setup();
    // the refusal comes before the entry, so it is the answer also when nothing can be recorded
    std::fs::create_dir(d.join("audit.jsonl")).unwrap();
    for (failure, text) in [
        (DiscoveryFailure::Running("Line 2".into()), "a search is running for channel \"Line 2\""),
        (
            DiscoveryFailure::NotActive,
            "this node is not the active one of its pair: look for devices on the active node",
        ),
        (DiscoveryFailure::Stopping, "the engine is stopping"),
        (DiscoveryFailure::Unsupported("not in this engine".into()), "not in this engine"),
    ] {
        *plant.refuses.lock().unwrap() = Some(failure);
        assert_eq!(detail(&start(&a).await.expect(409)), text);
    }
    assert!(plant.is_untouched());
}

#[tokio::test]
async fn a_search_that_cannot_be_recorded_is_not_started() {
    let (d, a, plant) = setup();
    std::fs::create_dir(d.join("audit.jsonl")).unwrap();
    let refused = start(&a).await.expect(503);
    assert!(detail(&refused).starts_with("the audit log cannot be written, nothing was done: "), "{refused}");
    assert!(plant.is_untouched());

    // a log that is not kept records without a failure, and that is no record
    let options = ApiOptions { config_dir: Some(d.to_path_buf()), ..Default::default() };
    let a = Api::new(router(plant.clone(), people(), options));
    *plant.refuses.lock().unwrap() = Some(DiscoveryFailure::Unsupported("the engine is not asked".into()));
    let refused = start(&a).await.expect(503);
    let text = "this node keeps no audit log (api.audit_log is empty), so it does not look for devices";
    assert_eq!(detail(&refused), text);
    assert!(plant.is_untouched());
}

#[tokio::test]
async fn a_cancel_ends_the_search_of_its_channel_and_is_recorded() {
    let (d, a, plant) = setup();
    let cancel = |path: &str| a.delete(path).by(ADMIN);
    let nothing = cancel(DISCOVER).await.expect(200);
    assert_eq!((&nothing["state"], nothing.get("warning")), (&json!("idle"), None));
    assert!(d.audited().is_empty(), "nothing was ended");

    start(&a).await.expect(202);
    plant.set(|run| run.asked = 3);
    cancel("/api/v1/channels/Line 2/discover").await.expect(200);
    assert_eq!(a.get(DISCOVER).by(ADMIN).await.expect(200)["state"], "running", "it is the one of another channel");
    let ended = cancel(DISCOVER).await.expect(200);
    assert_eq!((&ended["state"], &ended["asked"]), (&json!("cancelled"), &json!(3)));
    assert_eq!(cancel(DISCOVER).await.expect(200), ended, "it stays as it ended");
    assert_eq!(d.actions(), ["discovery.start", "discovery.cancel"]);
    let entry = &d.audited()[1];
    assert_eq!((&entry["who"], &entry["target"]), (&json!(ADMIN), &json!("Line 1")));
    assert_eq!(entry["detail"], json!({"driver": "ab_logix", "range": "192.0.2.0/28", "asked": 3}));
}

#[tokio::test]
async fn a_cancel_that_cannot_be_recorded_ends_the_search_and_says_so() {
    let (d, a, plant) = setup();
    start(&a).await.expect(202);
    std::fs::remove_file(d.join("audit.jsonl")).unwrap();
    std::fs::create_dir(d.join("audit.jsonl")).unwrap();
    let ended = a.delete(DISCOVER).by(ADMIN).await.expect(200);
    assert_eq!(ended["state"], "cancelled");
    assert!(ended["warning"].as_str().unwrap().starts_with("not written to the audit log: "), "{ended}");
    assert_eq!(plant.run.lock().unwrap().as_ref().unwrap().state, DiscoveryState::Cancelled);
}

/// The search uses nothing of the project, so it goes on, and whoever started it can end it.
#[tokio::test]
async fn a_search_can_be_ended_when_its_channel_is_gone_or_the_project_cannot_be_read() {
    let (d, a, _) = setup();
    start(&a).await.expect(202);
    a.edit("DELETE", "/api/v1/channels/Line 1", None).await.expect(200);
    a.get(DISCOVER).by(ADMIN).await.expect(404);
    assert_eq!(a.delete(DISCOVER).by(ADMIN).await.expect(200)["state"], "cancelled");

    let other = "/api/v1/channels/Line 2/discover";
    a.post(other).by(ADMIN).json(body()).await.expect(202);
    std::fs::write(d.join("opentag.db"), "not a database").unwrap();
    a.get(other).by(ADMIN).await.expect(409);
    assert_eq!(a.delete(other).by(ADMIN).await.expect(200)["state"], "cancelled");
    let actions = ["discovery.start", "channel.delete", "discovery.cancel", "discovery.start", "discovery.cancel"];
    assert_eq!(d.actions(), actions);
}

#[tokio::test]
async fn without_a_project_or_in_an_engine_without_it_there_is_no_search() {
    let bare = Api::bare(Arc::new(Plant::default()), people());
    for method in ["GET", "POST", "DELETE"] {
        let refused = bare.ask(method, DISCOVER).by(ADMIN).json(body()).await.expect(503);
        assert_eq!(detail(&refused), "the configuration API needs a config directory", "{method}");
    }

    /// An engine that has the driver, and leaves the search to the defaults.
    struct Without;
    impl EngineView for Without {
        fn drivers(&self) -> Vec<Value> {
            Plant::default().drivers()
        }
    }
    let d = Dir::with_project(&project(), "");
    let a = Api::of(Arc::new(Without), &d);
    assert_eq!(detail(&start(&a).await.expect(409)), "looking for devices is not offered by this engine");
    for method in ["GET", "DELETE"] {
        assert_eq!(a.ask(method, DISCOVER).by(ADMIN).await.expect(200)["state"], "idle");
    }
    assert!(d.audited().is_empty());
}

#[tokio::test]
async fn each_device_has_a_free_name_that_the_project_takes_and_says_whether_the_project_has_it() {
    let (_d, a, plant) = setup();
    start(&a).await.expect(202);
    let devices = [
        // `pump_12` is taken in this channel, by the device with this address
        found([192, 0, 2, 12], "PUMP 5"),
        // the first of the two devices with this address, and a name that is taken
        found([192, 0, 2, 9], "Fan/A"),
        // the name is taken in another channel only
        found([192, 0, 2, 20], "Mixer 7"),
        // two alike, whose addresses end alike
        found([198, 51, 100, 7], "PowerFlex 525"),
        found([203, 0, 113, 7], "powerflex 40"),
        // a device of another channel has the address
        found([192, 0, 2, 4], ""),
        found([192, 0, 2, 5], "   "),
        found([192, 0, 2, 6], "?!."),
        found([192, 0, 2, 7], "_System"),
        found([192, 0, 2, 8], "Größe"),
    ];
    plant.set(|run| run.devices = devices.into());
    let shown = a.get(DISCOVER).by(ADMIN).await.expect(200);
    let of = |key: &str| shown["devices"].as_array().unwrap().iter().map(|d| d[key].clone()).collect::<Vec<_>>();
    let names = [
        "PUMP_12_2",
        "Fan_9_2",
        "Mixer_20",
        "PowerFlex_7",
        "powerflex_7_2",
        "device_4",
        "device_5",
        "device_6",
        "System_7",
        "Gre_8",
    ];
    assert_eq!(of("name"), names);
    let mut present = vec![Value::Null; names.len()];
    (present[0], present[1], present[5]) = (json!("Line 1/pump_12"), json!("Line 1/Fan_9"), json!("Line 2/Valve"));
    assert_eq!(of("present"), present);

    // each can be added as it is, and is in the project from the next answer on
    for device in shown["devices"].as_array().unwrap() {
        let mut new = json!({"tags": []});
        for key in ["name", "driver", "host", "port", "params"] {
            new[key] = device[key].clone();
        }
        a.edit("POST", "/api/v1/channels/Line 1/devices", new).await.expect(201);
    }
    let after = a.get(DISCOVER).by(ADMIN).await.expect(200);
    assert_eq!(after["devices"][2]["present"], "Line 1/Mixer_20");
    assert_eq!(after["devices"][2]["name"], "Mixer_20_2");
}
