//! The OPC UA client driver against our own OPC UA server (`opentag-north-opcua`): values, dtype
//! conversion, status mapping, a missing node, user authentication, a lost and a returning server.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use opentag_core::config::{Channel, DType, Device, OpcUaServerCfg, Tag};
use opentag_core::driver::{Driver, DriverError, DriverFactory};
use opentag_core::health::{HealthStatus, State};
use opentag_core::net::hooks::resolve_to;
use opentag_core::registry::plan_device;
use opentag_core::store::{Change, TagStore};
use opentag_core::value::{mono, now_utc, Quality, TagValue, Value};
use opentag_core::worker::{ChannelWorker, WorkerOptions};
use opentag_driver_opcua_client::{plan_tags, OpcUaClientDriver, OpcUaParams};
use opentag_north::plugin::{DeviceStatusReader, NorthContext, NorthPlugin};
use opentag_north_opcua::OpcUaNorth;
use opentag_testkit::relay::Relay;

fn scratch(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "opentag-uaclient-{tag}-{}-{}",
        std::process::id(),
        now_utc().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

struct Server {
    port: u16,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<Result<(), String>>,
}

/// Start a server on `listener`, which the test bound itself: no other socket can have the port, and a
/// client that connects at once waits in the listener's queue until the server accepts. (The earlier
/// helper took `free_port()` and let the server bind it later; on Windows another test's socket could get
/// the port in between, the server then never listened, and the 5 s readiness loop ended without saying so.)
async fn start(
    listener: tokio::net::TcpListener,
    edit: &dyn Fn(&mut OpcUaServerCfg),
    env: &dyn Fn(&str) -> Option<String>,
) -> Server {
    start_changed_at(listener, edit, env, now_utc()).await
}

/// [`start`] with `changed` as the SourceTimestamp of every value the server holds.
async fn start_changed_at(
    listener: tokio::net::TcpListener,
    edit: &dyn Fn(&mut OpcUaServerCfg),
    env: &dyn Fn(&str) -> Option<String>,
    changed: DateTime<Utc>,
) -> Server {
    let port = listener.local_addr().unwrap().port();
    let tags = vec![
        Tag::new("Pv", "40001", DType::Float64),
        Tag::new("G1.Count", "40002", DType::Uint16),
        Tag::new("Flag", "40003", DType::Bool),
        Tag::new("Name", "40004", DType::String),
        Tag::new("Level", "40006", DType::Int16),
    ];
    let dev = Device::new("SITE/PLC", "SITE", "PLC", "modbus_tcp", "192.0.2.1", 502, tags);
    let store = Arc::new(TagStore::with_options(64, None));
    let writer = store.register(&dev);
    let good = |v: Value| TagValue::new(Some(v), Quality::Good, Some(changed));
    writer.update([
        ("Pv", &good(Value::Float(12.5))),
        ("G1.Count", &good(Value::Int(7))),
        ("Flag", &good(Value::Bool(true))),
        ("Name", &good(Value::Str("pump".into()))),
        ("Level", &good(Value::Int(-3))),
    ]);
    writer.update([("Level", &TagValue::new(None, Quality::BadComm, Some(changed)))]);
    let mut cfg = OpcUaServerCfg {
        enabled: true,
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opentag"),
        anonymous: true,
        update_ms: 20,
        pki_dir: Some(scratch("server").to_string_lossy().to_string()),
        ..OpcUaServerCfg::default()
    };
    edit(&mut cfg);
    let north = OpcUaNorth::new(cfg, vec![dev], env).unwrap().with_listener(listener);
    let status = DeviceStatusReader::new(|_| Some(HealthStatus { state: State::Ok, last_good: None, errors: 0 }));
    let mut ctx = NorthContext::new("opcua", store.reader(), status);
    let shutdown = CancellationToken::new();
    ctx.shutdown = shutdown.clone();
    let task = tokio::spawn(async move {
        let _keep = writer;
        Box::new(north).run(ctx).await.map_err(|e| e.to_string())
    });
    tokio::time::sleep(Duration::from_millis(300)).await; // initial value sync
    assert!(!task.is_finished(), "the server ended at start-up: {:?}", task.await);
    Server { port, shutdown, task }
}

/// A server on a port the OS gave to a listener that stays bound.
async fn serve(edit: &dyn Fn(&mut OpcUaServerCfg), env: &dyn Fn(&str) -> Option<String>) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    start(listener, edit, env).await
}

/// A server on `port` again, after the test stopped the one that had it (a returning server). The bind is
/// retried while the port is still being released; nothing else is retried.
async fn serve_again(port: u16, edit: &dyn Fn(&mut OpcUaServerCfg), env: &dyn Fn(&str) -> Option<String>) -> Server {
    let mut last = None;
    for _ in 0..50 {
        match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => return start(listener, edit, env).await,
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("port {port} did not come free again: {last:?}");
}

impl Server {
    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }
}

fn client_device(port: u16, tags: Vec<Tag>) -> Device {
    let mut d = Device::new("S/UA", "S", "UA", "opcua_client", "127.0.0.1", i64::from(port), tags);
    d.timeout_ms = 3000;
    d.params.insert("endpoint".into(), json!(format!("opc.tcp://127.0.0.1:{port}/opentag")));
    d.params.insert("pki_dir".into(), json!(scratch("client").to_string_lossy()));
    d
}

fn tags() -> Vec<Tag> {
    vec![
        Tag::new("pv", "ns=2;s=SITE.PLC.Pv", DType::Float64),
        Tag::new("pv_int", "ns=2;s=SITE.PLC.Pv", DType::Int32), // same node, other dtype: one request item
        Tag::new("count", "ns=2;s=SITE.PLC.G1.Count", DType::Uint16),
        Tag::new("flag", "ns=2;s=SITE.PLC.Flag", DType::Bool),
        Tag::new("name", "ns=2;s=SITE.PLC.Name", DType::String),
        Tag::new("level", "ns=2;s=SITE.PLC.Level", DType::Int16),
        Tag::new("missing", "ns=2;s=SITE.PLC.Nope", DType::Int16),
    ]
}

async fn read_all(
    d: &mut OpcUaClientDriver,
    t: &[Tag],
) -> Result<std::collections::HashMap<String, TagValue>, DriverError> {
    let refs: Vec<&Tag> = t.iter().collect();
    let plan = d.plan(&refs);
    assert!(plan.invalid.is_empty(), "{:?}", plan.invalid);
    let mut out = std::collections::HashMap::new();
    for b in &plan.blocks {
        out.extend(d.read(b.as_ref()).await?);
    }
    Ok(out)
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_values_statuses_and_a_missing_node() {
    let s = serve(&|_| {}, &|_| None).await;
    let t = tags();
    let mut d = OpcUaClientDriver::new(&client_device(s.port, t.clone())).unwrap();
    d.connect().await.unwrap();
    assert!(d.connected());
    let v = read_all(&mut d, &t).await.unwrap();
    assert_eq!(v["pv"].value, Some(Value::Float(12.5)));
    assert_eq!(v["pv"].quality, Quality::Good);
    assert!(v["pv"].source_ts.is_some());
    assert_eq!(v["pv_int"].value, Some(Value::Int(13))); // 12.5: a half rounds away from zero
    assert_eq!(v["count"].value, Some(Value::Int(7)));
    assert_eq!(v["flag"].value, Some(Value::Bool(true)));
    assert_eq!(v["name"].value, Some(Value::Str("pump".into())));
    // the server's BadCommunicationError (a bad_comm tag) arrives as bad_comm, without a value
    assert_eq!(v["level"].quality, Quality::BadComm);
    assert_eq!(v["level"].value, None);
    // a node the server does not have: BadNodeIdUnknown -> bad_config
    assert_eq!(v["missing"].quality, Quality::BadConfig);
    d.close().await;
    assert!(!d.connected());
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn plan_dedupes_nodes_chunks_by_max_items_and_reports_bad_addresses() {
    let dev = client_device(1, vec![]);
    let mut p = OpcUaParams::from_device(&dev).unwrap();
    p.max_items = 2;
    let mut t = tags();
    t.push(Tag::new("bad", "not a node", DType::Int16));
    let plan = plan_tags(&p, &t);
    assert_eq!(plan.invalid.len(), 1);
    assert!(plan.invalid["bad"].contains("NodeId"));
    // 6 distinct nodes (pv twice) in blocks of 2
    assert_eq!(plan.blocks.len(), 3);
    let first = &plan.blocks[0];
    assert!(first.tags().contains(&"pv".to_string()) && first.tags().contains(&"pv_int".to_string()));
}

#[tokio::test(flavor = "multi_thread")]
async fn users_come_from_environment_variables_and_a_wrong_password_is_refused() {
    let server_env = |n: &str| match n {
        "SRV_U" => Some("operator".to_string()),
        "SRV_P" => Some("s3cret".to_string()),
        _ => None,
    };
    let s = serve(
        &|c| {
            c.anonymous = false;
            c.username_env = Some("SRV_U".into());
            c.password_env = Some("SRV_P".into());
        },
        &server_env,
    )
    .await;
    let t = tags();
    let mut dev = client_device(s.port, t.clone());
    dev.params.insert("username_env".into(), json!("CLI_U"));
    dev.params.insert("password_env".into(), json!("CLI_P"));
    dev.params.insert("allow_insecure_password".into(), json!(true));
    let good: opentag_driver_opcua_client::EnvFn = Arc::new(|n| match n {
        "CLI_U" => Some("operator".into()),
        "CLI_P" => Some("s3cret".into()),
        _ => None,
    });
    let bad: opentag_driver_opcua_client::EnvFn = Arc::new(|n| match n {
        "CLI_U" => Some("operator".into()),
        "CLI_P" => Some("wrong".into()),
        _ => None,
    });
    let mut d = OpcUaClientDriver::with_env(&dev, bad).unwrap();
    let refused = d.connect().await.unwrap_err();
    assert!(matches!(refused, DriverError::ConnectionLost(_)), "{refused:?}");
    assert!(
        !refused.to_string().contains("ConnectionRefused"),
        "the server must answer and refuse the password, not be unreachable: {refused}"
    );
    assert!(!d.connected());
    let mut d = OpcUaClientDriver::with_env(&dev, good).unwrap();
    d.connect().await.unwrap();
    assert_eq!(read_all(&mut d, &t).await.unwrap()["pv"].value, Some(Value::Float(12.5)));
    // a variable that is not set is a connect failure that says so
    let mut d = OpcUaClientDriver::with_env(&dev, Arc::new(|_| None)).unwrap();
    let e = d.connect().await.unwrap_err();
    assert!(e.to_string().contains("CLI_U"), "{e}");
    s.stop().await;
}

/// Over security policy None everybody on the network can read a password (D-737).
#[tokio::test(flavor = "multi_thread")]
async fn a_password_is_not_sent_unencrypted_unless_that_is_allowed() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut dev = client_device(listener.local_addr().unwrap().port(), tags());
    dev.timeout_ms = 300;
    dev.params.insert("username_env".into(), json!("CLI_U"));
    dev.params.insert("password_env".into(), json!("CLI_P"));
    let env: opentag_driver_opcua_client::EnvFn = Arc::new(|_| Some("s3cret".into()));
    for forbidden in [None, Some(false)] {
        if let Some(value) = forbidden {
            dev.params.insert("allow_insecure_password".into(), json!(value));
        }
        let why = OpcUaClientDriver::with_env(&dev, env.clone()).unwrap().connect().await.unwrap_err().to_string();
        assert!(why.contains("unencrypted") && why.contains("allow_insecure_password"), "{why}");
        assert!(!why.contains("s3cret"), "{why}");
        assert!(listener.accept().is_err(), "nothing was sent, not even a connection opened");
    }
    dev.params.insert("allow_insecure_password".into(), json!(true));
    let why = OpcUaClientDriver::with_env(&dev, env).unwrap().connect().await.unwrap_err().to_string();
    assert!(!why.contains("unencrypted"), "{why}");
    assert!(listener.accept().is_ok(), "allowed: it tries");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_server_is_connection_lost_and_a_returning_one_reconnects() {
    let s = serve(&|_| {}, &|_| None).await;
    let port = s.port;
    let t = tags();
    let mut d = OpcUaClientDriver::new(&client_device(port, t.clone())).unwrap();
    d.connect().await.unwrap();
    assert!(read_all(&mut d, &t).await.is_ok());
    s.stop().await;
    let mut err = None;
    for _ in 0..40 {
        match read_all(&mut d, &t).await {
            Err(e) => {
                err = Some(e);
                break;
            }
            Ok(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    let err = err.expect("the lost server must surface as an error");
    assert!(matches!(err, DriverError::ConnectionLost(_) | DriverError::Comm(_)), "{err:?}");
    d.close().await;
    assert!(d.connect().await.is_err(), "no server: connect must fail");
    let s = serve_again(port, &|_| {}, &|_| None).await;
    d.connect().await.unwrap();
    assert_eq!(read_all(&mut d, &t).await.unwrap()["pv"].value, Some(Value::Float(12.5)));
    s.stop().await;
}

/// A value the server has not changed for an hour is old, not stale: the worker reads it on every scan, so ADR-0006's
/// "no good read within 3 x rate" is met, and the server's time is still what is published as `source_ts`.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_with_an_old_source_timestamp_stays_good_while_it_is_read() {
    let changed = now_utc() - chrono::Duration::hours(1);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let s = start_changed_at(listener, &|_| {}, &|_| None, changed).await;
    let mut dev = client_device(s.port, vec![Tag::new("pv", "ns=2;s=SITE.PLC.Pv", DType::Float64)]);
    dev.scan_ms = 200; // stale after 600 ms without a good read
    dev.min_scan_ms = 1;
    let factory: DriverFactory = Arc::new(|d| Ok(Box::new(OpcUaClientDriver::new(d)?) as Box<dyn Driver>));
    let plans = IndexMap::from([(dev.id.clone(), Arc::new(plan_device(&dev, &factory)))]);
    let channel = Channel::new(dev.channel.clone(), vec![dev.clone()]);
    let store = Arc::new(TagStore::new());
    let mut events = store.subscribe("test");
    let opts = WorkerOptions { start_jitter: 0.0, stats_interval_s: 0.0, ..Default::default() };
    let worker = ChannelWorker::new(&channel, &plans, store.clone(), factory, opts);
    worker.start();

    let pv = || store.get(&dev.id, "pv").unwrap();
    let deadline = mono() + 15.0;
    while pv().source_ts.is_none() {
        assert!(mono() < deadline, "no read: {:?}", worker.device_status(&dev.id));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // two seconds: about ten scans, more than three times the stale limit
    let mut seen = Vec::new();
    let until = mono() + 2.0;
    while mono() < until {
        while let Ok(change) = events.try_recv() {
            let Change::Batch(batch) = change else { panic!("the test fell behind the change bus") };
            seen.extend(batch.iter().filter(|(_, tv)| tv.source_ts.is_some()).map(|(_, tv)| tv.quality));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let stale = seen.iter().filter(|q| **q == Quality::Stale).count();
    assert_eq!(stale, 0, "a value read every scan went stale {stale} times: {seen:?}");
    let last = pv();
    assert_eq!(last.quality, Quality::Good);
    assert_eq!(last.value, Some(Value::Float(12.5)));
    let published = last.source_ts.unwrap();
    assert!((published - changed).num_milliseconds().abs() < 1, "source_ts {published} is not the server's {changed}");
    // and it does not stay good once the reads stop
    s.stop().await;
    let deadline = mono() + 15.0;
    while pv().quality == Quality::Good {
        assert!(mono() < deadline, "still good without a server");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    worker.stop().await;
}

#[test]
fn bad_params_are_refused_with_a_reason() {
    let mut dev = client_device(1, vec![]);
    dev.params.insert("password".into(), json!("x"));
    assert!(OpcUaParams::from_device(&dev).unwrap_err().contains("environment variable"));
    let mut dev = client_device(1, vec![]);
    dev.params.insert("security_policy".into(), json!("Basic256Sha256"));
    assert!(OpcUaParams::from_device(&dev).unwrap_err().contains("message_mode"));
    let mut dev = client_device(1, vec![]);
    dev.params.insert("endpoint".into(), json!("http://x"));
    assert!(OpcUaParams::from_device(&dev).unwrap_err().contains("opc.tcp://"));
    let mut dev = client_device(1, vec![]);
    dev.params.insert("max_items".into(), json!(0));
    assert!(OpcUaParams::from_device(&dev).unwrap_err().contains("max_items"));
}

/// Browse (DEV-12, API-29): the Browse service over the server's address space, a DataType read for each variable, and
/// the proposed addresses read back through the same driver.
#[tokio::test(flavor = "multi_thread")]
async fn browses_the_servers_nodes_and_every_proposed_node_reads_back() {
    use opentag_core::driver::{BrowseKind, BrowseRequest};
    let s = serve(&|_| {}, &|_| None).await;
    let mut d = OpcUaClientDriver::new(&client_device(s.port, vec![])).unwrap();
    let before = d.browse(&BrowseRequest::default()).await.unwrap_err();
    assert!(matches!(before, DriverError::ConnectionLost(_)), "not connected: {before:?}");
    d.connect().await.unwrap();

    // the root: the Objects folder's children (the server's own objects and the opentag folder)
    let root = d.browse(&BrowseRequest::default()).await.unwrap();
    assert!(!root.nodes.is_empty());
    assert!(root.nodes.iter().all(|n| n.parent.is_none()));
    // walk down (depth 6) to the variables of the device
    let all = d.browse(&BrowseRequest { parent: None, depth: 6, limit: 20_000 }).await.unwrap();
    let tag = |name: &str| {
        all.nodes.iter().find(|n| n.kind == BrowseKind::Tag && n.address.as_deref().is_some_and(|a| a.ends_with(name)))
    };
    let pv = tag("SITE.PLC.Pv")
        .unwrap_or_else(|| panic!("no Pv in {:?}", all.nodes.iter().map(|n| (&n.id, &n.name)).collect::<Vec<_>>()));
    assert_eq!(pv.dtype, Some(DType::Float64));
    assert_eq!(pv.address.as_deref(), Some("ns=2;s=SITE.PLC.Pv"));
    assert_eq!(tag("SITE.PLC.Flag").unwrap().dtype, Some(DType::Bool));
    assert_eq!(tag("SITE.PLC.Name").unwrap().dtype, Some(DType::String));
    assert_eq!(tag("SITE.PLC.G1.Count").unwrap().dtype, Some(DType::Uint16));
    // children are listed under their parent when it is named
    let parent = pv.parent.clone().expect("a variable below a folder");
    let below = d.browse(&BrowseRequest { parent: Some(parent.clone()), depth: 1, limit: 100 }).await.unwrap();
    assert!(
        below.nodes.iter().any(|n| n.id == pv.id)
            && below.nodes.iter().all(|n| n.parent.as_deref() == Some(parent.as_str()))
    );
    // the limit truncates
    let few = d.browse(&BrowseRequest { parent: None, depth: 6, limit: 3 }).await.unwrap();
    assert_eq!(few.nodes.len(), 3);
    assert!(few.truncated);
    // a NodeId that is not one is refused, one the server lacks is an error from the server
    assert!(d.browse(&BrowseRequest { parent: Some("not a node".into()), depth: 1, limit: 5 }).await.is_err());
    // (a server may answer a bad status or an empty list for a node it lacks; neither is a node)
    match d.browse(&BrowseRequest { parent: Some("ns=2;s=Nope".into()), depth: 1, limit: 5 }).await {
        Err(_) => {}
        Ok(r) => assert!(r.nodes.is_empty(), "{:?}", r.nodes),
    }

    // everything it proposes plans and reads good
    let tags: Vec<Tag> = all
        .nodes
        .iter()
        .filter(|n| n.selectable() && n.address.as_deref().is_some_and(|a| a.starts_with("ns=2;s=SITE.PLC.")))
        .map(|n| Tag::new(&n.name, n.address.as_deref().unwrap(), n.dtype.unwrap()))
        .collect();
    assert!(tags.len() >= 4, "{tags:?}");
    let got = read_all(&mut d, &tags).await.unwrap();
    assert_eq!(got["Pv"].value, Some(Value::Float(12.5)));
    assert_eq!(got["Pv"].quality, Quality::Good);
    d.close().await;
    s.stop().await;
}

/// D-781: discovery and session both go through the driver's own connect, which binds `bind_address` and looks the host
/// name up each time. The relay sees where each connection comes from.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn the_session_leaves_from_the_bind_address_and_follows_a_name_that_moves() {
    let (one, two) = (serve(&|_| {}, &|_| None).await, serve(&|_| {}, &|_| None).await);
    let relay = |s: &Server| Relay::start(Some(std::net::SocketAddr::from(([127, 0, 0, 1], s.port))));
    let (first, second) = (relay(&one).await.unwrap(), relay(&two).await.unwrap());
    let name = "moving-opcua.server.invalid";
    let t = tags();
    let mut dev = client_device(first.addr().port(), t.clone());
    dev.host = name.into();
    dev.params.insert("endpoint".into(), json!(format!("opc.tcp://{name}:{}/opentag", first.addr().port())));
    dev.params.insert("bind_address".into(), json!("127.0.0.2"));
    let mut d = OpcUaClientDriver::new(&dev).unwrap();
    for (relay, other_seen) in [(&first, 0), (&second, 2)] {
        resolve_to(name, &[relay.addr()]);
        d.connect().await.unwrap();
        assert_eq!(d.peer_address(), Some(relay.addr()));
        assert_eq!(read_all(&mut d, &t).await.unwrap()["count"].value, Some(Value::Int(7)));
        let from = relay.peers();
        assert_eq!(from.len(), 2, "discovery and session: {from:?}");
        assert!(from.iter().all(|p| p.ip().to_string() == "127.0.0.2"), "{from:?}");
        d.close().await;
        assert_eq!(d.peer_address(), None);
        assert_eq!(if relay.addr() == second.addr() { first.peers().len() } else { second.peers().len() }, other_seen);
    }
    one.stop().await;
    two.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bind_address_this_computer_does_not_have_fails_before_the_server_is_reached() {
    let s = serve(&|_| {}, &|_| None).await;
    let relay = Relay::start(Some(std::net::SocketAddr::from(([127, 0, 0, 1], s.port)))).await.unwrap();
    let mut dev = client_device(relay.addr().port(), tags());
    dev.params.insert("bind_address".into(), json!("192.0.2.9"));
    let e = OpcUaClientDriver::new(&dev).unwrap().connect().await.unwrap_err().to_string();
    assert!(e.contains("192.0.2.9"), "{e}");
    assert!(relay.peers().is_empty());
    s.stop().await;
}
