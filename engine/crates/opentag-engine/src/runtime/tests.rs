//! Tests that run the engine: over a project of their own, with a device or without.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use opentag_api::EngineView;
use opentag_core::config::{load_revision, SerializationMode};
use opentag_core::value::Value as V;
use opentag_testkit::wait::eventually;

use super::agent::NorthAgent;
use super::*;

/// A Modbus TCP server that answers every read with zeros until `stop` is set; then it
/// refuses new connections and closes the open ones (a killed PLC).
async fn fake_modbus(port: u16, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
    tokio::spawn(async move {
        while !stop.load(Ordering::SeqCst) {
            let Ok(Ok((mut sock, _))) = tokio::time::timeout(Duration::from_millis(50), listener.accept()).await else {
                continue;
            };
            let stop = stop.clone();
            tokio::spawn(async move {
                let mut head = [0u8; 12];
                while !stop.load(Ordering::SeqCst) && sock.read_exact(&mut head).await.is_ok() {
                    let qty = usize::from(u16::from_be_bytes([head[10], head[11]]));
                    let mut reply = Vec::new();
                    reply.extend_from_slice(&head[..4]);
                    reply.extend_from_slice(&((3 + qty * 2) as u16).to_be_bytes());
                    reply.extend_from_slice(&[head[6], head[7], (qty * 2) as u8]);
                    reply.extend(std::iter::repeat_n(0u8, qty * 2));
                    if sock.write_all(&reply).await.is_err() {
                        break;
                    }
                }
            });
        }
    })
}

/// Spec section 13.2 test 2: kill one device, bring it back; the tags follow, and equal the
/// status and the counters (section 11). Timeouts are bounds, never assertions of speed.
#[tokio::test(flavor = "multi_thread")]
async fn system_tags_follow_a_killed_device() {
    let dir = std::env::temp_dir().join(format!("opentag-systags-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("config")).unwrap();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let device = json!({"id": "Plant A/PLC1", "channel": "Plant A", "name": "PLC1", "driver": "modbus_tcp",
        "host": "127.0.0.1", "port": port, "scan_ms": 100, "timeout_ms": 300, "retries": 0,
        "demote_after": 2, "demote_for_ms": 400,
        "publish": {"sub_device_id": "OL_1", "env": "test"},
        "tags": [{"name": "T1", "address": "400001", "dtype": "int16"}]});
    let cfg = dir.join("config");
    std::fs::write(
        cfg.join("project.json"),
        json!({"version": 2, "channels": [{"name": "Plant A", "devices": [device]}]}).to_string(),
    )
    .unwrap();
    std::fs::write(
        cfg.join("node.yaml"),
        format!(
            "instance: t\nlog_level: WARNING\nmqtt: {{host: 127.0.0.1, port: 1}}\nsaf: {{path: \"{}\"}}\n",
            dir.join("saf.sqlite").display().to_string().replace('\\', "/")
        ),
    )
    .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let server = fake_modbus(port, stop.clone()).await;
    let loaded = load_revision(&cfg).expect("config");
    let poller = Poller::new(cfg.clone(), loaded, None, opentag_drivers::default_factory());
    poller.start().await.expect("start");

    let tag = |folder: &str, name: &str| poller.store.get(folder, name).and_then(|t| t.value);
    let sys = "Plant A.PLC1._System";
    eventually("the device to be ok", 20, || tag(sys, "_State") == Some(V::Str("ok".into()))).await;
    assert_eq!(tag(sys, "_Error"), Some(V::Bool(false)));
    assert_eq!(tag(sys, "_Driver"), Some(V::Str("modbus_tcp".into())));
    assert_eq!(tag("_System", "_Engine"), Some(V::Str("rust".into())));
    assert_eq!(tag("Plant A._System", "_DeviceCount"), Some(V::Int(1)));

    // kill the PLC
    stop.store(true, Ordering::SeqCst);
    server.await.unwrap();
    eventually("_Error", 20, || tag(sys, "_Error") == Some(V::Bool(true))).await;
    eventually("auto-demotion", 20, || tag(sys, "_AutoDemoted") == Some(V::Bool(true))).await;
    eventually("_DevicesDemoted", 20, || tag("_System", "_DevicesDemoted") == Some(V::Int(1))).await;
    assert_eq!(tag(sys, "_NoError"), Some(V::Bool(false)));
    assert_eq!(tag(sys, "_State"), Some(V::Str("demoted".into())));
    assert_eq!(tag("_System", "_DevicesOk"), Some(V::Int(0)));

    // the tags agree with the status API and the counters
    let status = poller.worker_for("Plant A/PLC1").unwrap().device_status("Plant A/PLC1").unwrap();
    assert!(status.consecutive_failures > 0);
    let counts = opentag_core::metrics::device_counts("Plant A/PLC1").snapshot();
    assert!(counts.timeout + counts.conn_error > 0);
    assert!(counts.failed_reads > 0);
    eventually("_Timeouts and _ConnErrors to match the counters", 20, || {
        let c = opentag_core::metrics::device_counts("Plant A/PLC1").snapshot();
        tag("Plant A.PLC1._Statistics", "_Timeouts") == Some(V::from_u64(c.timeout))
            && tag("Plant A.PLC1._Statistics", "_ConnErrors") == Some(V::from_u64(c.conn_error))
            && tag("Plant A.PLC1._Statistics", "_FailedReads") == Some(V::from_u64(c.failed_reads))
    })
    .await;

    // bring it back: the probe succeeds and the failure clears
    stop.store(false, Ordering::SeqCst);
    let server = fake_modbus(port, stop.clone()).await;
    eventually("recovery", 20, || {
        tag(sys, "_Error") == Some(V::Bool(false)) && tag(sys, "_State") == Some(V::Str("ok".into()))
    })
    .await;
    eventually("_DevicesOk", 20, || tag("_System", "_DevicesOk") == Some(V::Int(1))).await;
    assert_eq!(tag(sys, "_SecondsInError"), Some(V::Int(0)));

    // the counts of the status are those of the values
    let detail = EngineView::device_detail(&*poller, "Plant A/PLC1").unwrap();
    let values = EngineView::device_values(&*poller, "Plant A/PLC1").unwrap();
    assert_eq!(detail["qualities"], json!({"good": values.as_object().unwrap().len()}));

    // system tags are read-only by construction and listed by the API view
    let items = EngineView::system_tags(&*poller, "Plant A.PLC1._System._Err");
    assert!(items["items"].as_array().unwrap().iter().any(|i| i["path"] == "Plant A.PLC1._System._Error"));
    assert_eq!(items["items"][0]["quality"], "good");
    let vals = EngineView::device_system_values(&*poller, "Plant A/PLC1").unwrap();
    assert!(vals.get("_System._Error").is_some() && vals.get("_Statistics._SuccessfulReads").is_some());

    poller.stop().await;
    stop.store(true, Ordering::SeqCst);
    let _ = server.await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Dynamic tags (TAG-13, D-650) without OPC UA: the registry asks, the device's channel reads, the API lists them and `/values`
/// does not, a device without the feature has none, and a reload that switches the feature off drops the tags and their slot.
#[tokio::test(flavor = "multi_thread")]
async fn dynamic_tags_are_read_by_the_channel_without_an_opc_ua_client() {
    use opentag_core::dynamic::{slot_name, Refusal};
    let dir = std::env::temp_dir().join(format!("opentag-dyn-rt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cfg = dir.join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    let dev = |name: &str, dynamic: Value| {
        let mut d = json!({"id": format!("Sim/{name}"), "channel": "Sim", "name": name, "driver": "simulator",
            "host": "sim", "port": 0, "scan_ms": 100, "min_scan_ms": 100,
            "tags": [{"name": "N", "address": "CONST(1)", "dtype": "float32"}]});
        if !dynamic.is_null() {
            d["dynamic_tags"] = dynamic;
        }
        d
    };
    let write = |dynamic: Value| {
        let project = json!({"version": 2, "revision": 1, "channels": [{"name": "Sim", "devices": [dev("S1", dynamic), dev("S2", Value::Null)]}]});
        std::fs::write(cfg.join("project.json"), project.to_string()).unwrap();
    };
    write(json!({"enabled": true, "max": 2, "idle_s": 5}));
    std::fs::write(
        cfg.join("node.yaml"),
        format!(
            "instance: t\nlog_level: WARNING\nmqtt: {{host: 127.0.0.1, port: 1}}\nsaf: {{path: \"{}\"}}\n",
            dir.join("saf.sqlite").display().to_string().replace('\\', "/")
        ),
    )
    .unwrap();
    let loaded = load_revision(&cfg).expect("config");
    let poller = Poller::new(cfg.clone(), loaded, None, opentag_drivers::default_factory());
    poller.start().await.expect("start");
    let reg = poller.dynamic.clone();
    assert!(reg.is_enabled("Sim/S1") && !reg.is_enabled("Sim/S2"));

    let got = reg.acquire("Sim/S1", "CONST(42)", None).expect("the simulator's default type is float64");
    assert_eq!(got.key, "CONST(42)@float64");
    let slot = slot_name("Sim/S1");
    eventually("the channel to read the dynamic tag", 20, || {
        poller.store.get(&slot, &got.key).and_then(|t| t.value) == Some(V::Float(42.0))
    })
    .await;
    // the API's list has it with its value; the device's own values do not
    let list = EngineView::device_dynamic_tags(&*poller, "Sim/S1").expect("the list");
    assert_eq!((list["count"].clone(), list["max"].clone()), (json!(1), json!(2)), "{list}");
    assert_eq!(
        (list["items"][0]["key"].clone(), list["items"][0]["value"].clone()),
        (json!("CONST(42)@float64"), json!(42.0))
    );
    assert_eq!(list["items"][0]["quality"], "good");
    let values = EngineView::device_values(&*poller, "Sim/S1").unwrap();
    assert_eq!(values.as_object().unwrap().keys().collect::<Vec<_>>(), vec!["N"], "{values}");
    // a device without the feature has none, whatever is asked
    assert_eq!(reg.acquire("Sim/S2", "CONST(1)", None), Err(Refusal::Off));
    assert!(EngineView::device_dynamic_tags(&*poller, "Sim/S2").is_none());
    // the cap, and an address the driver refuses
    reg.acquire("Sim/S1", "CONST(2)", None).unwrap();
    assert_eq!(reg.acquire("Sim/S1", "CONST(3)", None), Err(Refusal::Cap { max: 2 }));
    assert!(matches!(reg.acquire("Sim/S1", "nonsense", None), Err(Refusal::Invalid(_)) | Err(Refusal::Cap { .. })));
    // release: the worker drops it from the slot
    assert!(reg.release("Sim/S1", &got.key));
    eventually("the slot to lose the tag", 20, || poller.store.get(&slot, &got.key).is_none()).await;
    assert!(poller.store.get("Sim/S1", "N").is_some_and(|t| t.value.is_some()), "the configured tag is read all along");
    // the feature switched off and reloaded: no tags, no slot
    write(Value::Null);
    poller.reload().await.expect("reload");
    assert!(!reg.is_enabled("Sim/S1"));
    eventually("the slot to go", 20, || !poller.store.contains(&slot)).await;
    assert!(EngineView::device_dynamic_tags(&*poller, "Sim/S1").is_none());
    poller.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// `POST /api/v1/devices/test`: a device that is not in the project is read once; a bad config is
/// refused; an unreachable host is reported, not an error.
#[tokio::test(flavor = "multi_thread")]
async fn test_device_reads_a_device_that_is_not_in_the_project() {
    let dir = std::env::temp_dir().join(format!("opentag-devtest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cfg = dir.join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(cfg.join("project.json"), json!({"version": 2, "channels": []}).to_string()).unwrap();
    std::fs::write(cfg.join("node.yaml"), "instance: t\nlog_level: WARNING\n").unwrap();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let stop = Arc::new(AtomicBool::new(false));
    let server = fake_modbus(port, stop.clone()).await;
    let loaded = load_revision(&cfg).expect("config");
    let poller = Poller::new(cfg.clone(), loaded, None, opentag_drivers::default_factory());
    let device = |port: u16| {
        json!({"id": "X/Y", "channel": "X", "name": "Y", "driver": "modbus_tcp", "host": "127.0.0.1",
            "port": port, "timeout_ms": 300, "retries": 0,
            "tags": [{"name": "T1", "address": "400001", "dtype": "int16"}]})
    };
    let ok = poller.test_device(device(port)).await.expect("a valid device");
    assert_eq!((ok["ok"].clone(), ok["tags"].clone(), ok["good"].clone()), (json!(true), json!(1), json!(1)), "{ok}");
    assert_eq!(ok["values"]["T1"]["quality"], "good");
    let without_tags = |port: u16| {
        let mut d = device(port);
        d["tags"] = json!([]);
        d
    };
    let open = poller.test_device(without_tags(port)).await.expect("a device without tags");
    assert_eq!((open["ok"].clone(), open["tags"].clone()), (json!(true), json!(0)), "{open}");
    stop.store(true, Ordering::SeqCst);
    let _ = server.await;
    let down = poller.test_device(device(port)).await.expect("an unreachable device is a report");
    assert_eq!(down["ok"], false, "{down}");
    let dead = poller.test_device(without_tags(port)).await.expect("an unreachable device is a report");
    assert_eq!(dead["ok"], false, "no tags is no reason to call a dead address valid: {dead}");
    assert!(poller.test_device(json!({"id": "X/Y"})).await.is_err(), "a config that does not parse is refused");
    assert_eq!(poller.channels_summary(), json!([]), "the project is untouched");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `POST /api/v1/devices/{id}/field-check`: the report of the command line for a device of the project, the expected
/// values passed as text, redacted, with a Markdown copy; an unknown device and a bad expected-values text are
/// refused with their own failures.
#[tokio::test(flavor = "multi_thread")]
async fn field_check_runs_for_a_device_of_the_project() {
    use opentag_api::{FieldCheckFailure, FieldCheckRequest};
    let dir = std::env::temp_dir().join(format!("opentag-fieldcheck-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cfg = dir.join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let project = json!({"version": 2, "channels": [{"name": "X", "devices": [
        {"id": "X/Y", "channel": "X", "name": "Y", "driver": "modbus_tcp", "host": "127.0.0.1", "port": port,
         "timeout_ms": 300, "retries": 0, "tags": [{"name": "T1", "address": "400001", "dtype": "int16"}]}]}]});
    std::fs::write(cfg.join("project.json"), project.to_string()).unwrap();
    std::fs::write(cfg.join("node.yaml"), "instance: t\nlog_level: WARNING\n").unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let server = fake_modbus(port, stop.clone()).await;
    let loaded = load_revision(&cfg).expect("config");
    let poller = Poller::new(cfg.clone(), loaded, None, opentag_drivers::default_factory());
    let request =
        |expect: Option<&str>| FieldCheckRequest { cycles: 3, expect: expect.map(str::to_string), redact_names: false };

    let out = poller.field_check("X/Y", request(Some("tag,expected\nT1,0\n"))).await.expect("a report");
    assert_eq!(out["failed"], false, "{out}");
    assert_eq!(out["report"]["report"], "opentag-field-check");
    let steps: Vec<(&str, &str)> = out["report"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["step"].as_str().unwrap(), s["verdict"].as_str().unwrap()))
        .collect();
    assert!(steps.contains(&("read", "pass")) && steps.contains(&("expect", "pass")), "{steps:?}");
    assert!(out["markdown"].as_str().unwrap().contains("T1"), "{out}");
    assert!(out["log"].as_array().unwrap().len() >= 7, "one progress line per step");
    assert!(!out["markdown"].as_str().unwrap().contains("127.0.0.1"), "the host is redacted");

    let wrong = poller.field_check("X/Y", request(Some("T1,99"))).await.expect("a report");
    assert_eq!(wrong["failed"], true, "an expected value that does not match fails the check: {wrong}");

    assert!(matches!(poller.field_check("X/NOPE", request(None)).await, Err(FieldCheckFailure::UnknownDevice)));
    match poller.field_check("X/Y", request(Some("T1,1,2,3"))).await {
        Err(FieldCheckFailure::Invalid(why)) => assert!(why.contains("line 1"), "{why}"),
        other => panic!("a bad expected-values text is refused, got {other:?}"),
    }
    stop.store(true, Ordering::SeqCst);
    let _ = server.await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// `config_status`: a change of bytes without a change of content is not pending; a new channel is `added`; a file that
/// does not load is pending and `disk_valid: false`.
#[tokio::test(flavor = "multi_thread")]
async fn config_status_tells_what_a_reload_would_change() {
    let dir = std::env::temp_dir().join(format!("opentag-pending-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dev = |ch: &str| {
        json!({"id": format!("{ch}/S"), "channel": ch, "name": "S", "driver": "simulator", "host": "192.0.2.1",
            "port": 502, "tags": [{"name": "T", "address": "1", "dtype": "int16"}]})
    };
    let write = |chs: &[&str]| {
        let channels: Vec<_> = chs.iter().map(|c| json!({"name": c, "devices": [dev(c)]})).collect();
        std::fs::write(dir.join("project.json"), json!({"version": 2, "channels": channels}).to_string()).unwrap();
    };
    std::fs::write(dir.join("node.yaml"), "instance: t\nlog_level: WARNING\n").unwrap();
    write(&["A"]);
    let loaded = load_revision(&dir).expect("config");
    let poller = Poller::new(dir.clone(), loaded, None, opentag_drivers::default_factory());
    let s = poller.config_status();
    assert_eq!((s["pending_reload"].clone(), s["disk_valid"].clone()), (json!(false), json!(true)), "{s}");
    std::fs::write(dir.join("node.yaml"), "# a comment\ninstance: t\nlog_level: WARNING\n").unwrap();
    let s = poller.config_status();
    assert_eq!(s["pending_reload"], false, "a comment is not a change: {s}");
    for (part, value) in [
        ("alarms", json!([{"id": "high", "tag": "A/S/T", "type": "limit", "limits": {"hi": {"value": 1}}}])),
        (
            "derived",
            json!([{"id": "twice", "path": "Derived/X/Twice", "dtype": "float64", "inputs": {"t": "A/S/T"}, "expression": "t * 2"}]),
        ),
        ("title", json!("Another title")),
    ] {
        let mut project = json!({"version": 2, "channels": [{"name": "A", "devices": [dev("A")]}]});
        project[part] = value;
        std::fs::write(dir.join("project.json"), project.to_string()).unwrap();
        let s = poller.config_status();
        assert_eq!((s["disk_valid"].clone(), s["pending_reload"].clone()), (json!(true), json!(true)), "{part}: {s}");
    }
    write(&["A", "B"]);
    let s = poller.config_status();
    assert_eq!((s["pending_reload"].clone(), s["channels"]["added"].clone()), (json!(true), json!(["B"])), "{s}");
    std::fs::write(dir.join("node.yaml"), "instance: t\nlog_level: DEBUG\n").unwrap();
    let s = poller.config_status();
    assert_eq!(s["poller_changed"], json!(["log_level"]), "{s}");
    assert_eq!(s["restart_needed"], json!(["log_level"]));
    let connection = "connections: {exports: {type: file, directory: data/exports}}";
    std::fs::write(dir.join("node.yaml"), format!("instance: t\nlog_level: WARNING\n{connection}\n")).unwrap();
    let s = poller.config_status();
    assert_eq!(s["poller_changed"], json!(["connections"]), "the first of a section that was not there: {s}");
    assert_eq!(s["connections_changed"], json!([]), "a new one runs with nothing else yet: {s}");
    std::fs::write(dir.join("project.json"), "{not json").unwrap();
    let s = poller.config_status();
    assert_eq!((s["pending_reload"].clone(), s["disk_valid"].clone()), (json!(true), json!(false)), "{s}");
    assert!(s["error"].is_string());
    let _ = std::fs::remove_dir_all(&dir);
}

// --- the north agents and the device set (D-630) -------------------------------------------------------------

fn free_port() -> u16 {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    probe.local_addr().unwrap().port()
}

/// The one device of the rig's project, `description` and `params` being what a test edits.
fn rig_project(description: &str, params: Value) -> Value {
    let tag = |name: &str, address: &str| json!({"name": name, "address": address, "dtype": "float32"});
    let mut first = tag("N", "SINE(60000, 20, 95)");
    first["description"] = json!(description);
    json!({"version": 2, "revision": 1, "name": "rig", "channels": [{"name": "Sim", "devices": [
        {"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator", "host": "sim", "port": 0,
         "scan_ms": 200, "min_scan_ms": 100, "params": params, "publish": {"sub_device_id": "S1"},
         "tags": [first, tag("L", "RAMP(30000, 0, 100)")]}]}]})
}

/// An engine that runs over a directory of its own. Nobody is at the address of its MQTT broker.
pub(super) struct Rig {
    dir: PathBuf,
    pub(super) poller: Arc<Poller>,
}

impl Rig {
    /// `node`: what `node.yaml` has besides, made from the path of the directory.
    pub(super) async fn start(name: &str, project: &Value, node: impl FnOnce(&str) -> String) -> Self {
        Self::start_with(name, project, node, opentag_drivers::default_factory()).await
    }

    pub(super) async fn start_with(
        name: &str,
        project: &Value,
        node: impl FnOnce(&str) -> String,
        factory: DriverFactory,
    ) -> Self {
        // never the directory of an earlier engine of this test: Windows does not remove a file that is still open
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        let nth = STARTED.fetch_add(1, SeqCst);
        let dir = std::env::temp_dir().join(format!("opentag-{name}-{}-{nth}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = dir.join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(cfg.join("project.json"), project.to_string()).unwrap();
        let path = dir.display().to_string().replace('\\', "/");
        let text = format!(
            "instance: t\nlog_level: WARNING\nmqtt: {{host: 127.0.0.1, port: 1}}\n\
             saf: {{path: \"{path}/saf.sqlite\", dir: \"{path}/outbox\"}}\n{}",
            node(&path)
        );
        std::fs::write(cfg.join("node.yaml"), text).unwrap();
        let loaded = load_revision(&cfg).expect("config");
        let poller = Poller::new(cfg, loaded, None, factory);
        poller.start().await.expect("start");
        Self { dir, poller }
    }

    /// Over [`rig_project`], with the Sparkplug node, the OPC UA server, the Modbus TCP server, the IEC 104 server and the
    /// DNP3 outstation all on (`servers`) or all off: the five agents that keep a fingerprint.
    async fn with_agents(name: &str, servers: bool) -> Self {
        let node = |dir: &str| {
            format!(
                "sparkplug: {{enabled: true}}\n\
                 opcua_server: {{enabled: true, endpoint: \"opc.tcp://127.0.0.1:{}/opentag\", anonymous: true, pki_dir: \"{dir}/pki\"}}\n\
                 modbus_server: {{enabled: true, port: {}}}\n\
                 iec104_server: {{enabled: true, port: {}}}\n\
                 dnp3_server: {{enabled: true, port: {}}}\n",
                free_port(),
                free_port(),
                free_port(),
                free_port()
            )
        };
        let project = rig_project("a", json!({"a": 1, "b": 2}));
        Self::start(name, &project, |dir| if servers { node(dir) } else { String::new() }).await
    }

    #[cfg(feature = "writes")]
    pub(super) fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// The project on the disk, for the next reload.
    pub(super) fn write_project(&self, project: &Value) {
        std::fs::write(self.dir.join("config/project.json"), project.to_string()).unwrap();
    }

    /// Edit the project on disk and reload it: what the reload says it did with the channels.
    async fn edit(&self, description: &str, params: Value) -> Value {
        self.write_project(&rig_project(description, params));
        self.poller.reload().await.expect("reload")
    }

    /// Which task each agent runs on (`None`: no agent runs) and the device set its fingerprint holds.
    async fn agents(&self) -> Vec<AgentView> {
        let p = &self.poller;
        let mut agents: Vec<&dyn NorthAgent> = vec![&p.sparkplug, &p.opcua];
        agents.extend(p.servers.iter().map(|server| server as &dyn NorthAgent));
        let mut out = Vec::new();
        for agent in agents {
            let (task, devices) = agent.slot().view().await;
            out.push((agent.name(), task, devices));
        }
        out
    }

    pub(super) async fn finish(self) {
        self.poller.stop().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// An agent's name, the task it runs on and the device set its fingerprint holds.
type AgentView = (&'static str, Option<tokio::task::Id>, Option<Arc<Vec<Device>>>);

fn tasks(agents: &[AgentView]) -> Vec<Option<tokio::task::Id>> {
    agents.iter().map(|a| a.1).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reload_that_changes_nothing_restarts_no_north_agent_and_the_agents_share_one_device_set() {
    let rig = Rig::with_agents("agents-same", true).await;
    let before = rig.agents().await;
    assert_eq!(before.len(), 5);
    for (name, task, _) in &before {
        assert!(task.is_some(), "the {name} agent is running");
    }
    // one allocation: the agents' fingerprints, and the set the poller hands to the next one
    let set = rig.poller.publish_devices();
    assert_eq!(set.len(), 1);
    for (name, _, held) in &before {
        assert!(Arc::ptr_eq(held.as_ref().unwrap(), &set), "the {name} agent holds the poller's device set");
    }
    // and the agents that keep the devices they were started with hold it too, instead of a copy (D-631): this
    // handle, the poller's cache, five fingerprints, the MQTT publisher and the OPC UA server
    assert!(Arc::strong_count(&set) >= 9, "{} holders of the device set", Arc::strong_count(&set));

    // the same files: nothing restarts, and the set is still the one allocation
    let said = rig.poller.reload().await.expect("reload");
    assert_eq!((&said["unchanged"], &said["restarted"]), (&json!(["Sim"]), &json!([])), "the channel is kept: {said}");
    let again = rig.agents().await;
    assert_eq!(tasks(&again), tasks(&before), "no agent was restarted by a reload that changed nothing");
    assert!(Arc::ptr_eq(&rig.poller.publish_devices(), &set));

    // the keys of a `params` map in another order are no change (the models compare maps, not their bytes)
    let said = rig.edit("a", json!({"b": 2, "a": 1})).await;
    let reordered = rig.agents().await;
    assert_eq!(tasks(&reordered), tasks(&before), "another key order is no change");
    // ... but the channel's worker sees the file's own text, as it always did, and is started again
    assert_eq!(said["restarted"], json!(["Sim"]), "{said}");
    assert!(Arc::ptr_eq(&rig.poller.publish_devices(), &set));
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_of_a_device_restarts_the_agents_that_serve_the_devices_as_it_always_did() {
    let rig = Rig::with_agents("agents-edit", true).await;
    let before = rig.agents().await;
    let old_set = rig.poller.publish_devices();

    // a tag description is in the set the agents were started from: all five restart, on the new set
    let said = rig.edit("a changed description", json!({"a": 1, "b": 2})).await;
    assert_eq!(said["restarted"], json!(["Sim"]), "the changed channel is restarted: {said}");
    let after = rig.agents().await;
    let new_set = rig.poller.publish_devices();
    assert!(!Arc::ptr_eq(&new_set, &old_set) && *new_set != *old_set, "the set changed");
    for (b, a) in before.iter().zip(&after) {
        assert!(a.1.is_some() && a.1 != b.1, "the {} agent was restarted by the edit", a.0);
        assert!(Arc::ptr_eq(a.2.as_ref().unwrap(), &new_set), "and holds the new set");
    }

    // a value of `params` is a change as well
    let before = after;
    rig.edit("a changed description", json!({"a": 1, "b": 3})).await;
    let after = rig.agents().await;
    for (b, a) in before.iter().zip(&after) {
        assert!(a.1 != b.1, "the {} agent was restarted by a changed param", a.0);
    }
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_is_off_keeps_the_shared_device_set_and_starts_nothing() {
    let rig = Rig::with_agents("agents-off", false).await;
    let set = rig.poller.publish_devices();
    for (name, task, held) in rig.agents().await {
        assert!(task.is_none(), "the {name} agent is off");
        assert!(Arc::ptr_eq(held.as_ref().unwrap(), &set), "the {name} fingerprint is the shared set, not a copy");
    }
    rig.edit("another", json!({"a": 1, "b": 2})).await;
    let new_set = rig.poller.publish_devices();
    assert!(!Arc::ptr_eq(&new_set, &set));
    for (name, task, held) in rig.agents().await {
        assert!(task.is_none(), "the {name} agent is still off");
        assert!(Arc::ptr_eq(held.as_ref().unwrap(), &new_set));
    }
    rig.finish().await;
}

/// A SCADA client of a pair must not read the values a standby had when it stopped polling: the servers whose
/// protocol cannot say "I am the standby" are off there. OPC UA can say it, with its ServiceLevel (RFC 0003 §9).
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_becomes_the_standby_stops_its_scada_servers_and_starts_them_when_it_is_active_again() {
    let rig = Rig::with_agents("agents-standby", true).await;
    let ports = {
        let cfg = rlock(&rig.poller.loaded).poller.clone();
        [cfg.modbus_server.port, cfg.iec104_server.port, cfg.dnp3_server.port].map(|p| p as u16)
    };
    let listening = |port: u16| std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
    // the servers that run, as `GET /api/v1/north-servers` says
    let running = || -> Vec<String> {
        let servers = EngineView::north_servers(&*rig.poller);
        let items = servers["items"].as_array().unwrap().clone();
        items.iter().filter(|s| s["running"] == true).map(|s| s["name"].as_str().unwrap().to_string()).collect()
    };
    let all: Vec<String> = ["opcua", "modbus", "iec104", "dnp3"].map(String::from).to_vec();
    eventually("the servers to listen", 20, || running() == all).await;
    assert!(ports.into_iter().all(listening));

    rig.poller.set_active(false).await;
    assert_eq!(running(), ["opcua"]);
    for (name, task, _) in rig.agents().await {
        assert_eq!(task.is_some(), name == "opcua", "{name} on a standby");
    }
    for port in ports {
        assert!(!listening(port), "a standby still answers on port {port}");
    }

    rig.poller.set_active(true).await;
    eventually("the servers to listen again", 20, || running() == all).await;
    assert!(ports.into_iter().all(listening));
    for (name, task, _) in rig.agents().await {
        assert!(task.is_some(), "{name} runs on the active node");
    }
    rig.finish().await;
}

/// `_ProjectName` and `_ProjectTitle` (docs/spec/system-tags.md section 5): what the project document says of itself.
#[test]
fn the_system_tags_have_the_name_and_the_title_of_the_project() {
    let dir = std::env::temp_dir().join(format!("opentag-project-name-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("node.yaml"), "instance: t\n").unwrap();
    let shown = |project: Value| {
        std::fs::write(dir.join("project.json"), project.to_string()).unwrap();
        let loaded = load_revision(&dir).expect("config");
        let poller = Poller::new(dir.clone(), loaded, None, opentag_drivers::default_factory());
        let node = Source::static_state(&*poller).node;
        (node.project_name, node.project_title.unwrap_or_default())
    };
    let named = json!({"version": 2, "name": "plant-a", "title": "Plant A, north hall", "channels": []});
    assert_eq!(shown(named), ("plant-a".into(), "Plant A, north hall".into()));
    // a project without a name goes by the name of its directory
    let folder = dir.file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(shown(json!({"version": 2, "channels": []})), (folder, String::new()));
    let _ = std::fs::remove_dir_all(&dir);
}

/// What runs is what was read, and a reload is what brings the other one.
#[test]
fn a_project_that_is_saved_while_the_engine_starts_is_a_pending_change() {
    let dir = std::env::temp_dir().join(format!("opentag-saved-at-start-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("node.yaml"), "instance: t\n").unwrap();
    let save =
        |x: i64| std::fs::write(dir.join("project.json"), rig_project("a", json!({ "a": x })).to_string()).unwrap();
    save(1);
    let loaded = load_revision(&dir).expect("config");
    save(2);
    let poller = Poller::new(dir.clone(), loaded, None, opentag_drivers::default_factory());
    assert_eq!(poller.config_status_json()["pending_reload"], true);
    save(1);
    assert_eq!(poller.config_status_json()["pending_reload"], false);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `_Running` and `_Clients` follow the server (docs/spec/system-tags.md section 6): the server starts after the tags
/// were built, and a client comes when it wants.
#[tokio::test(flavor = "multi_thread")]
async fn the_system_tags_of_the_opc_ua_server_follow_it() {
    let rig = Rig::with_agents("agents-opcua-tags", true).await;
    let tag = |name: &str| rig.poller.store.get("_System._North.opcua_server", name).and_then(|t| t.value);
    assert_eq!(tag("_Enabled"), Some(V::Bool(true)));
    eventually("_Running to say that the server listens", 20, || tag("_Running") == Some(V::Bool(true))).await;
    assert_eq!(tag("_Clients"), Some(V::Int(0)));
    assert_eq!(tag("_LastError"), Some(V::Str("".into())));
    rig.finish().await;
}

/// A reload drops the store slots of the devices it removes (a removed channel, or a removed device of a
/// kept channel); the devices that stay keep theirs.
#[tokio::test(flavor = "multi_thread")]
async fn reload_unregisters_the_devices_it_removes() {
    let dir = std::env::temp_dir().join(format!("opentag-reload-unreg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dev = |ch: &str, name: &str| {
        json!({"id": format!("{ch}/{name}"), "channel": ch, "name": name, "driver": "simulator",
            "host": "192.0.2.1", "port": 502, "tags": [{"name": "T", "address": "1", "dtype": "int16"}]})
    };
    let write = |chs: Vec<(&str, Vec<&str>)>| {
        let channels: Vec<_> = chs
            .iter()
            .map(|(c, ds)| json!({"name": c, "devices": ds.iter().map(|d| dev(c, d)).collect::<Vec<_>>()}))
            .collect();
        std::fs::write(dir.join("project.json"), json!({"version": 2, "channels": channels}).to_string()).unwrap();
    };
    let saf = dir.join("saf.sqlite").display().to_string().replace('\\', "/");
    std::fs::write(
        dir.join("node.yaml"),
        format!("instance: t\nlog_level: WARNING\nmqtt: {{host: 127.0.0.1, port: 1}}\nsaf: {{path: \"{saf}\"}}\n"),
    )
    .unwrap();
    write(vec![("A", vec!["S", "S2"]), ("B", vec!["S"])]);
    let loaded = load_revision(&dir).expect("config");
    let poller = Poller::new(dir.clone(), loaded, None, opentag_drivers::default_factory());
    poller.start().await.expect("start");
    for d in ["A/S", "A/S2", "B/S"] {
        assert!(poller.store.contains(d), "{d} registered");
    }
    write(vec![("A", vec!["S"])]);
    poller.reload().await.expect("reload");
    assert!(poller.store.contains("A/S"), "a device that stays keeps its slot");
    assert!(!poller.store.contains("A/S2"), "a removed device of a kept channel is unregistered");
    assert!(!poller.store.contains("B/S"), "a removed channel's devices are unregistered");
    poller.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// DEV-18 (D-767): one of two Modbus servers is killed, and the engine says over which it reads: in the log, the status, the
/// system tag and the metric. On one thread, because the log is caught on it.
#[tokio::test]
async fn a_device_with_two_addresses_goes_on_over_the_second() {
    let (log, _guard) = crate::logging::tests::listen(crate::logging::FloodControl::system());
    let dir = std::env::temp_dir().join(format!("opentag-paths-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cfg = dir.join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    let probes = [(); 2].map(|()| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
    let [first, second] = [0, 1].map(|i: usize| probes[i].local_addr().unwrap().port());
    drop(probes);
    let device = json!({"id": "Two/PLC1", "channel": "Two", "name": "PLC1", "driver": "modbus_tcp",
        "host": "127.0.0.1", "port": first, "hosts": [{"host": "127.0.0.1", "port": second}],
        "scan_ms": 50, "min_scan_ms": 50, "timeout_ms": 300, "retries": 0,
        "tags": [{"name": "T1", "address": "400001", "dtype": "int16"}]});
    let project = json!({"version": 2, "channels": [{"name": "Two", "devices": [device]}]});
    std::fs::write(cfg.join("project.json"), project.to_string()).unwrap();
    let saf = dir.join("saf.sqlite").display().to_string().replace('\\', "/");
    std::fs::write(
        cfg.join("node.yaml"),
        format!("instance: t\nmqtt: {{host: 127.0.0.1, port: 1}}\nsaf: {{path: \"{saf}\"}}\n"),
    )
    .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let server = fake_modbus(first, stop.clone()).await;
    let _other = fake_modbus(second, Arc::new(AtomicBool::new(false))).await;
    let loaded = load_revision(&cfg).expect("config");
    let poller = Poller::new(cfg.clone(), loaded, None, opentag_drivers::default_factory());
    poller.start().await.expect("start");
    let shown = |key: &str| poller.device_detail("Two/PLC1").unwrap()[key].clone();
    let tag = || poller.store.get("Two.PLC1._System", "_ActivePath").and_then(|t| t.value);
    let (from, to) = (format!("127.0.0.1:{first}"), format!("127.0.0.1:{second}"));
    eventually("the first address", 20, || shown("state") == "ok" && tag() == Some(V::Str(from.clone()))).await;
    assert_eq!((shown("active_path"), shown("path_switches")), (json!(from), json!(0)));

    stop.store(true, Ordering::SeqCst);
    server.await.unwrap();
    eventually("the second address", 20, || shown("active_path") == json!(to) && shown("state") == "ok").await;
    eventually("its system tag", 20, || tag() == Some(V::Str(to.clone()))).await;
    assert_eq!(shown("path_switches"), json!(1));
    let line = crate::logging::tests::lines(&log).into_iter().find(|l| l["event"] == "device.path_switched").unwrap();
    assert_eq!((line["from"].clone(), line["to"].clone()), (json!(from), json!(to)), "{line}");
    // Windows asks a closed port again for longer than the 300 ms the device has, so there the time runs out first
    let reason = line["reason"].as_str().unwrap();
    assert!(reason == "refused" || cfg!(windows) && reason == "timeout", "{line}");
    assert!(line["error"].as_str().unwrap().contains("connect failed"), "{line}");
    let metrics = opentag_core::metrics::render();
    assert!(metrics.contains("device_path_switches_total{device=\"Two/PLC1\"} 1"), "{metrics}");
    poller.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// CH-14, SYS-13 (D-768): two channels in one group say of their turns the same in the status, the system tags and the metrics,
/// and a reload that changes only the mode reaches the workers that go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn channels_of_a_group_show_their_turns() {
    let dir = std::env::temp_dir().join(format!("opentag-turns-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cfg = dir.join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    let channel = |name: &str, more: Value| {
        let mut ch = json!({"name": name, "devices": [{"id": format!("{name}/S"), "channel": name, "name": "S",
            "driver": "simulator", "host": "sim", "port": 0, "scan_ms": 50, "min_scan_ms": 50,
            "tags": [{"name": "N", "address": "CONST(1)", "dtype": "float32"}]}]});
        ch.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        ch
    };
    let group = json!({"serialization_group": "Radio 1", "transactions_per_turn": 3});
    let channels = [channel("Turn A", group.clone()), channel("Turn B", group), channel("Turn C", json!({}))];
    std::fs::write(cfg.join("project.json"), json!({"version": 2, "channels": channels}).to_string()).unwrap();
    let saf = dir.join("saf.sqlite").display().to_string().replace('\\', "/");
    let node = format!("instance: t\nmqtt: {{host: 127.0.0.1, port: 1}}\nsaf: {{path: \"{saf}\"}}\n");
    std::fs::write(cfg.join("node.yaml"), &node).unwrap();
    let poller =
        Poller::new(cfg.clone(), load_revision(&cfg).expect("config"), None, opentag_drivers::default_factory());
    poller.start().await.expect("start");

    let tag = |channel: &str, name: &str| {
        poller.store.get(&format!("{channel}._CommunicationSerialization"), name).and_then(|t| t.value)
    };
    let turns = |channel: &str| match tag(channel, "_StatisticNetworkOwnershipCount") {
        Some(V::Int(n)) => n,
        _ => 0,
    };
    eventually("turns of both", 20, || turns("Turn A") > 2 && turns("Turn B") > 2).await;
    assert_eq!(tag("Turn A", "_RegisteredTo"), Some(V::Str("Radio 1".into())));
    assert_eq!(tag("Turn A", "_TransactionsPerCycle"), Some(V::Int(3)));
    assert_eq!(tag("Turn C", "_Registered"), None, "a channel on its own has no such tags");
    let status = poller.channels_summary_json();
    let turn = &status[0]["serialization"];
    assert_eq!((&turn["group"], &turn["transactions_per_turn"]), (&json!("Radio 1"), &json!(3)), "{status}");
    assert!(turn["turns"].as_u64().unwrap() > 2 && turn["owner"].is_boolean() && turn["owned_seconds"].is_number());
    assert!(status[2].get("serialization").is_none());
    let metrics = opentag_core::metrics::render();
    assert!(metrics.contains("serialization_turns_total{channel=\"Turn A\"}"), "{metrics}");
    assert!(metrics.contains("serialization_owned_seconds_total{channel=\"Turn B\"}"), "{metrics}");
    assert!(!metrics.contains("serialization_turns_total{channel=\"Turn C\"}"));

    assert_eq!(poller.turns.mode(), SerializationMode::LoadBalanced);
    std::fs::write(cfg.join("node.yaml"), format!("{node}serialization_mode: priority\n")).unwrap();
    poller.reload().await.expect("reload");
    assert_eq!(poller.turns.mode(), SerializationMode::Priority);
    poller.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}
