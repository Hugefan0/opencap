//! Shared rig of the integration tests: the plugin on a listener the test bound, a tag store the test writes to,
//! and clients of the async-opcua client stack (the server stack is the same crate family, so the independent
//! check is `tests/scada/asyncua_smoke.py`, which runs the asyncua client against the same server).
#![allow(dead_code)]

pub mod dynamic_rig;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{TimeZone, Utc};
use opcua::client::{ClientBuilder, IdentityToken, Session};
use opcua::types::{AttributeId, DataValue, MessageSecurityMode, NodeId, ReadValueId, StatusCode, TimestampsToReturn};
use tokio_util::sync::CancellationToken;

use opencap_alarms::{Now, Record, Service};
use opencap_core::config::alarms::{AlarmKind, AlarmSpec, AlarmsNodeCfg, LimitSpec, Limits};
use opencap_core::config::{Channel, DType, Device, OpcUaServerCfg, Scale, Tag};
use opencap_core::health::{HealthStatus, State};
use opencap_core::store::{DeviceWriter, TagStore};
use opencap_core::value::{now_utc, Quality, TagValue, Value};
use opencap_north::plugin::{DeviceStatusReader, NorthContext, NorthPlugin};
use opencap_north_opcua::{OpcUaNorth, OpcUaStatus};

pub struct Rig {
    pub port: u16,
    pub writers: Vec<DeviceWriter>,
    pub shutdown: CancellationToken,
    pub task: tokio::task::JoinHandle<()>,
    pub status: OpcUaStatus,
    /// The store the plugin reads: tests that act as the channel worker register the slots themselves.
    pub store: Arc<TagStore>,
}

impl Rig {
    pub async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }
}

/// A device with `n` Uint16 tags `T0000`.. in group `G`, a scaled tag `Level` (0..1000 raw to 0..100 `%`, with a
/// description) and a plain `Raw`.
pub fn device(n: usize) -> Device {
    let mut tags: Vec<Tag> =
        (0..n).map(|i| Tag::new(&format!("G.T{i:04}"), &format!("{}", 40001 + i), DType::Uint16)).collect();
    let mut level = Tag::new("Level", "30001", DType::Uint16);
    level.scale = Some(Box::new(Scale { raw_hi: 1000.0, eng_hi: 100.0, units: Some("%".into()), ..Scale::default() }));
    level.description = Some("Tank level".into());
    tags.push(level);
    tags.push(Tag::new("Raw", "30002", DType::Int16));
    Device::new("SITE/PLC", "SITE", "PLC", "modbus_tcp", "192.0.2.1", 502, tags)
}

pub fn good(v: Value) -> TagValue {
    TagValue::new(Some(v), Quality::Good, Some(now_utc()))
}

pub async fn rig(n: usize, edit: impl FnOnce(&mut OpcUaServerCfg)) -> Rig {
    rig_env(n, edit, &|_| None).await
}

pub async fn rig_env(n: usize, edit: impl FnOnce(&mut OpcUaServerCfg), env: &dyn Fn(&str) -> Option<String>) -> Rig {
    rig_full(n, edit, env, None).await
}

/// As [`rig_env`], with the alarm service the server shows as Alarms and Conditions (`None`: no alarms).
pub async fn rig_full(
    n: usize,
    edit: impl FnOnce(&mut OpcUaServerCfg),
    env: &dyn Fn(&str) -> Option<String>,
    alarms: Option<Arc<opencap_alarms::Service>>,
) -> Rig {
    rig_with(vec![device(n)], edit, env, alarms, |north| north).await
}

/// As [`rig_full`] for any devices (a device with a `Level` and a `Raw` tag is given their values), with `configure` applied to
/// the plugin before it runs.
pub async fn rig_with(
    devices: Vec<Device>,
    edit: impl FnOnce(&mut OpcUaServerCfg),
    env: &dyn Fn(&str) -> Option<String>,
    alarms: Option<Arc<opencap_alarms::Service>>,
    configure: impl FnOnce(OpcUaNorth) -> OpcUaNorth,
) -> Rig {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let store = Arc::new(TagStore::with_options(64, None));
    let writers: Vec<DeviceWriter> = devices.iter().map(|d| store.register(d)).collect();
    let (level, raw) = (good(Value::Int(500)), good(Value::Int(-4)));
    for (w, d) in writers.iter().zip(&devices) {
        if d.tags.iter().any(|t| t.name == "Level") && d.tags.iter().any(|t| t.name == "Raw") {
            assert!(w.update([("Level", &level), ("Raw", &raw)]));
        }
    }
    let mut cfg = OpcUaServerCfg {
        enabled: true,
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opencap"),
        anonymous: true,
        update_ms: 20,
        min_publishing_interval_ms: 100,
        min_sampling_interval_ms: 100,
        ..OpcUaServerCfg::default()
    };
    edit(&mut cfg);
    let mut north = configure(OpcUaNorth::new(cfg, devices, env).unwrap().with_listener(listener));
    if let Some(alarms) = alarms {
        north = north.with_alarms(alarms);
    }
    let status = north.status();
    let st = DeviceStatusReader::new(|_| Some(HealthStatus { state: State::Ok, last_good: None, errors: 0 }));
    let mut ctx = NorthContext::new("opcua", store.reader(), st);
    let shutdown = CancellationToken::new();
    ctx.shutdown = shutdown.clone();
    let task = tokio::spawn(async move {
        if let Err(e) = Box::new(north).run(ctx).await {
            panic!("plugin: {e}")
        }
    });
    wait_until_acknowledging(port).await;
    Rig { port, writers, shutdown, task, status, store }
}

/// Returns when the server answers a Hello with an Acknowledge. The rig binds its listener before the server task runs, so a
/// client that connects at once only queues in the backlog while the server (in a debug build, on a busy CI runner) builds
/// its address space and certificates; a client with a Hello timeout, such as Milo's, gave up first (the first run of the
/// Milo job on GitHub, D-581).
async fn wait_until_acknowledging(port: u16) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let url = url(port);
    let mut hello = Vec::new();
    for v in [0u32, 65535, 65535, 0, 0] {
        hello.extend_from_slice(&v.to_le_bytes());
    }
    hello.extend_from_slice(&(url.len() as u32).to_le_bytes());
    hello.extend_from_slice(url.as_bytes());
    let mut frame = b"HELF".to_vec();
    frame.extend_from_slice(&((8 + hello.len()) as u32).to_le_bytes());
    frame.extend_from_slice(&hello);
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let attempt = async {
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.ok()?;
            s.write_all(&frame).await.ok()?;
            let mut head = [0u8; 8];
            s.read_exact(&mut head).await.ok()?;
            (&head[..3] == b"ACK").then_some(())
        };
        if matches!(tokio::time::timeout(Duration::from_secs(2), attempt).await, Ok(Some(()))) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the OPC UA server on port {port} did not answer a Hello in 60 s"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub fn url(port: u16) -> String {
    format!("opc.tcp://127.0.0.1:{port}/opencap")
}

/// An anonymous session on `SecurityPolicy::None`; the session's event loop runs until the handle is aborted.
pub async fn connect(port: u16) -> (Arc<Session>, tokio::task::JoinHandle<StatusCode>) {
    try_connect(port).await.unwrap_or_else(|s| panic!("connect failed: {s}"))
}

/// As [`connect`], `Err(status)` with the status code the server refused the session with.
pub async fn try_connect(port: u16) -> Result<(Arc<Session>, tokio::task::JoinHandle<StatusCode>), StatusCode> {
    try_connect_as(port, IdentityToken::Anonymous).await
}

/// As [`try_connect`] with the given identity (a user name and password, for example).
pub async fn try_connect_as(
    port: u16,
    identity: IdentityToken,
) -> Result<(Arc<Session>, tokio::task::JoinHandle<StatusCode>), StatusCode> {
    let mut client = ClientBuilder::new()
        .application_name("t")
        .application_uri("urn:t")
        .product_uri("urn:t")
        .trust_server_certs(true)
        .create_sample_keypair(false)
        .session_retry_limit(0)
        .max_array_length(100_000)
        .max_message_size(16 * 1024 * 1024)
        .max_chunk_count(300)
        .client()
        .unwrap();
    let u = url(port);
    let (session, event_loop) = client
        .connect_to_matching_endpoint((u.as_str(), "None", MessageSecurityMode::None), identity)
        .await
        .map_err(|e| e.status())?;
    let mut handle = event_loop.spawn();
    let connected = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            ok = session.wait_for_connection() => Ok(ok),
            ended = &mut handle => Err(ended.unwrap_or(StatusCode::BadInternalError)),
        }
    })
    .await;
    match connected {
        Ok(Ok(true)) => Ok((session, handle)),
        Ok(Ok(false)) => Err(handle.await.unwrap_or(StatusCode::BadInternalError)),
        Ok(Err(status)) => Err(status),
        Err(_) => Err(StatusCode::BadTimeout),
    }
}

pub fn nid(path: &str) -> NodeId {
    NodeId::new(2, path.to_string())
}

pub fn rv(id: &NodeId, attr: AttributeId) -> ReadValueId {
    ReadValueId { node_id: id.clone(), attribute_id: attr as u32, ..Default::default() }
}

pub async fn read_attr(s: &Session, id: &NodeId, attr: AttributeId) -> DataValue {
    s.read(&[rv(id, attr)], TimestampsToReturn::Both, 0.0).await.unwrap().remove(0)
}

/// Poll `f` until it holds (the status numbers are refreshed once a second).
pub async fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(std::time::Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// --- the alarm service the Alarms and Conditions tests run the server on ---

pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("opencap-opcua-cond-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An alarm on `Level` (hi at 80) and one on each of the first `n_tags` tags of the device (hi at 80, ids `a0000`...).
pub fn definitions(n_tags: usize) -> Vec<AlarmSpec> {
    let hi = || Limits { hi: Some(LimitSpec::at(80.0)), ..Default::default() };
    let mut defs = vec![AlarmSpec {
        limits: Some(hi()),
        deadband: 1.0,
        severity: Some(700),
        ..AlarmSpec::new("level", "SITE/PLC/Level", AlarmKind::Limit)
    }];
    for i in 0..n_tags {
        defs.push(AlarmSpec {
            limits: Some(hi()),
            ..AlarmSpec::new(&format!("a{i:04}"), &format!("SITE/PLC/G.T{i:04}"), AlarmKind::Limit)
        });
    }
    defs
}

pub fn at(s: u32) -> Now {
    Now { ms: i64::from(s) * 1000, utc: Utc.with_ymd_and_hms(2026, 12, 3, 10, 0, s % 60).unwrap() }
}

pub fn open_alarms(dir: &Dir, n_tags: usize) -> Arc<Service> {
    let cfg = AlarmsNodeCfg::default();
    let service = Service::open(&dir.0.join("alarms.sqlite"), &cfg).unwrap();
    let channels = vec![Channel { name: "SITE".into(), enabled: true, devices: vec![device(n_tags)] }];
    service.configure(&definitions(n_tags), &channels, &cfg, at(0));
    service
}

pub fn level(service: &Service, v: f64, sec: u32) {
    let tv = TagValue::good(Value::Float(v), at(sec).utc);
    service.observe("SITE/PLC", [("Level", &tv)], at(sec));
}

pub fn ack(service: &Service, key: &str, sec: u32) -> Record {
    service.ack(key, None, "operator1", Some("seen"), at(sec), |_| Ok(())).unwrap()
}
