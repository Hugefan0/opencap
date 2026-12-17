//! The Modbus TCP server against an independent client (tokio-modbus) and raw frames: reads of the four tables, the word
//! orders, every write function refused with exception 01, unit ids, the client allow-list, the connection limit, quality,
//! and a stop that closes the clients.

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_modbus::client::{tcp, Context, Reader, Writer};
use tokio_modbus::prelude::{ExceptionCode, Slave, SlaveContext};
use tokio_util::sync::CancellationToken;

use opencap_core::config::modbus_server::ModbusServerCfg;
use opencap_core::config::{DType, Device, Tag};
use opencap_core::health::{HealthStatus, State};
use opencap_core::store::{DeviceWriter, TagStore};
use opencap_core::value::{now_utc, Quality, TagValue, Value};
use opencap_north::plugin::{DeviceStatusReader, NorthContext, NorthPlugin};
use opencap_north_modbus::{ModbusNorth, ModbusStatus};

struct Rig {
    port: u16,
    writer: DeviceWriter,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    status: ModbusStatus,
}

impl Rig {
    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }
    fn set(&self, tag: &str, v: Value) {
        let tv = TagValue::new(Some(v), Quality::Good, Some(now_utc()));
        assert!(self.writer.update([(tag, &tv)]));
    }
    fn set_quality(&self, tag: &str, q: Quality) {
        let tv = TagValue::bad(q, Some(now_utc()));
        assert!(self.writer.update([(tag, &tv)]));
    }
}

fn device() -> Device {
    let tags = vec![
        Tag::new("Level", "40001", DType::Float32),
        Tag::new("Count", "40003", DType::Uint32),
        Tag::new("Temp", "40005", DType::Int16),
        Tag::new("Run", "00001", DType::Bool),
        Tag::new("Alarm", "10001", DType::Bool),
    ];
    Device::new("SITE/PLC", "SITE", "PLC", "modbus_tcp", "192.0.2.1", 502, tags)
}

fn base_cfg() -> ModbusServerCfg {
    serde_json::from_value(serde_json::json!({
        "enabled": true,
        "map": [
            {"tag": "SITE.PLC.Level", "table": "holding", "address": 0, "type": "float32"},
            {"tag": "SITE.PLC.Count", "table": "holding", "address": 2, "type": "uint32", "word_order": "little"},
            {"tag": "SITE.PLC.Temp", "table": "input", "address": 100, "type": "int16"},
            {"tag": "SITE.PLC.Run", "table": "coils", "address": 7, "type": "bool"},
            {"tag": "SITE.PLC.Alarm", "table": "discrete", "address": 0, "type": "bool"},
            {"tag": "SITE.PLC.Gone", "table": "holding", "address": 50, "type": "uint16"}
        ]
    }))
    .unwrap()
}

async fn rig(edit: impl FnOnce(&mut ModbusServerCfg)) -> Rig {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let dev = device();
    let store = Arc::new(TagStore::with_options(64, None));
    let writer = store.register(&dev);
    let mut cfg = base_cfg();
    edit(&mut cfg);
    let north = ModbusNorth::new(cfg, &[dev]).unwrap().with_listener(listener);
    let status = north.status();
    let st = DeviceStatusReader::new(|_| Some(HealthStatus { state: State::Ok, last_good: None, errors: 0 }));
    let mut ctx = NorthContext::new("modbus", store.reader(), st);
    let shutdown = CancellationToken::new();
    ctx.shutdown = shutdown.clone();
    let task = tokio::spawn(async move {
        if let Err(e) = Box::new(north).run(ctx).await {
            panic!("plugin: {e}")
        }
    });
    let r = Rig { port, writer, shutdown, task, status };
    r.set("Level", Value::Float(12.5));
    r.set("Count", Value::Int(0x0001_0002));
    r.set("Temp", Value::Int(-40));
    r.set("Run", Value::Bool(true));
    r.set("Alarm", Value::Bool(false));
    r
}

/// The server closed the connection: end of stream, or a reset when it closed with our bytes still unread.
async fn closed(s: &mut TcpStream) -> bool {
    let mut buf = [0u8; 16];
    matches!(tokio::time::timeout(Duration::from_secs(2), s.read(&mut buf)).await, Ok(Ok(0)) | Ok(Err(_)))
}

async fn client(port: u16, unit: u8) -> Context {
    let mut c = tcp::connect(([127, 0, 0, 1], port).into()).await.unwrap();
    c.set_slave(Slave(unit));
    c
}

#[tokio::test]
async fn a_client_reads_all_four_tables() {
    let r = rig(|_| {}).await;
    let mut c = client(r.port, 1).await;
    // 12.5f32 = 0x41480000, then 0x0001_0002 with the low word first
    assert_eq!(c.read_holding_registers(0, 4).await.unwrap().unwrap(), vec![0x4148, 0x0000, 0x0002, 0x0001]);
    assert_eq!(c.read_input_registers(100, 1).await.unwrap().unwrap(), vec![(-40i16) as u16]);
    assert_eq!(c.read_coils(7, 1).await.unwrap().unwrap(), vec![true]);
    assert_eq!(c.read_discrete_inputs(0, 1).await.unwrap().unwrap(), vec![false]);
    // a value follows the store
    r.set("Level", Value::Float(-1.0));
    assert_eq!(c.read_holding_registers(0, 2).await.unwrap().unwrap(), vec![0xBF80, 0x0000]);
    drop(c);
    assert_eq!(r.status.mapped, 5);
    assert_eq!(r.status.skipped, vec!["SITE.PLC.Gone".to_string()]);
    r.stop().await;
}

#[tokio::test]
async fn every_write_function_is_refused_with_exception_01_and_changes_nothing() {
    let r = rig(|_| {}).await;
    let mut c = client(r.port, 1).await;
    assert_eq!(c.write_single_register(0, 99).await.unwrap().unwrap_err(), ExceptionCode::IllegalFunction);
    assert_eq!(c.write_multiple_registers(0, &[1, 2]).await.unwrap().unwrap_err(), ExceptionCode::IllegalFunction);
    assert_eq!(c.write_single_coil(7, false).await.unwrap().unwrap_err(), ExceptionCode::IllegalFunction);
    assert_eq!(c.write_multiple_coils(7, &[false]).await.unwrap().unwrap_err(), ExceptionCode::IllegalFunction);
    assert_eq!(c.masked_write_register(0, 0, 0).await.unwrap().unwrap_err(), ExceptionCode::IllegalFunction);
    assert_eq!(
        c.read_write_multiple_registers(0, 1, 0, &[5]).await.unwrap().unwrap_err(),
        ExceptionCode::IllegalFunction
    );
    // the connection stays usable and the values are what they were
    assert_eq!(c.read_holding_registers(0, 2).await.unwrap().unwrap(), vec![0x4148, 0x0000]);
    assert_eq!(c.read_coils(7, 1).await.unwrap().unwrap(), vec![true]);
    r.stop().await;
}

#[tokio::test]
async fn addresses_counts_and_quality_are_answered_with_the_right_exception() {
    let r = rig(|_| {}).await;
    let mut c = client(r.port, 1).await;
    assert_eq!(c.read_holding_registers(500, 1).await.unwrap().unwrap_err(), ExceptionCode::IllegalDataAddress);
    assert_eq!(
        c.read_holding_registers(0, 5).await.unwrap().unwrap_err(),
        ExceptionCode::IllegalDataAddress,
        "runs past the map"
    );
    assert_eq!(c.read_holding_registers(0, 126).await.unwrap().unwrap_err(), ExceptionCode::IllegalDataValue);
    r.set_quality("Level", Quality::BadComm);
    assert_eq!(c.read_holding_registers(0, 2).await.unwrap().unwrap_err(), ExceptionCode::ServerDeviceFailure);
    assert_eq!(c.read_holding_registers(2, 2).await.unwrap().unwrap(), vec![2, 1], "the other tags are unaffected");
    r.set("Level", Value::Float(1.0));
    assert_eq!(c.read_holding_registers(0, 2).await.unwrap().unwrap(), vec![0x3F80, 0]);
    r.stop().await;
}

#[tokio::test]
async fn zero_and_fill_gaps_modes() {
    let r = rig(|c| {
        c.on_bad_quality = opencap_core::config::modbus_server::OnBadQuality::Zero;
        c.fill_gaps = true;
    })
    .await;
    let mut c = client(r.port, 1).await;
    r.set_quality("Level", Quality::Stale);
    assert_eq!(c.read_holding_registers(0, 6).await.unwrap().unwrap(), vec![0, 0, 2, 1, 0, 0]);
    r.stop().await;
}

#[tokio::test]
async fn unit_ids_other_than_the_configured_get_exception_0b_and_empty_means_any() {
    let r = rig(|_| {}).await;
    let mut c = client(r.port, 7).await;
    let e = c.read_holding_registers(0, 1).await.unwrap().unwrap_err();
    assert_eq!(e, ExceptionCode::GatewayTargetDevice);
    drop(c);
    r.stop().await;
    let r = rig(|c| c.unit_ids.clear()).await;
    let mut c = client(r.port, 200).await;
    assert!(c.read_holding_registers(0, 1).await.unwrap().is_ok());
    r.stop().await;
}

#[tokio::test]
async fn a_bad_frame_closes_the_connection_and_the_server_goes_on() {
    let r = rig(|_| {}).await;
    // protocol id 1: closed without an answer
    let mut s = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    s.write_all(&[0, 1, 0, 1, 0, 6, 1, 3, 0, 0, 0, 1]).await.unwrap();
    assert!(closed(&mut s).await);
    // a length of 1 (no PDU) and one of 9999
    for bad in [[0u8, 1, 0, 0, 0, 1, 1], [0, 1, 0, 0, 0x27, 0x0F, 1]] {
        let mut s = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
        s.write_all(&bad).await.unwrap();
        assert!(closed(&mut s).await);
    }
    // a good request on a raw socket: the answer repeats the transaction id and the unit id
    let mut s = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    s.write_all(&[0xAB, 0xCD, 0, 0, 0, 6, 1, 3, 0, 2, 0, 1]).await.unwrap();
    let mut resp = [0u8; 11];
    s.read_exact(&mut resp).await.unwrap();
    assert_eq!(resp, [0xAB, 0xCD, 0, 0, 0, 5, 1, 3, 2, 0, 2]);
    r.stop().await;
}

#[tokio::test]
async fn requests_in_one_write_are_answered_in_order() {
    let r = rig(|_| {}).await;
    let mut s = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    let mut two = vec![0, 1, 0, 0, 0, 6, 1, 3, 0, 2, 0, 1];
    two.extend([0, 2, 0, 0, 0, 6, 1, 3, 0, 3, 0, 1]);
    s.write_all(&two).await.unwrap();
    let mut resp = [0u8; 22];
    s.read_exact(&mut resp).await.unwrap();
    assert_eq!(&resp[..2], &[0, 1]);
    assert_eq!(&resp[9..11], &[0, 2]);
    assert_eq!(&resp[11..13], &[0, 2]);
    assert_eq!(&resp[20..22], &[0, 1]);
    r.stop().await;
}

#[tokio::test]
async fn the_connection_limit_and_the_allow_list() {
    let r = rig(|c| c.max_connections = 2).await;
    let (mut a, mut b) = (client(r.port, 1).await, client(r.port, 1).await);
    assert!(a.read_coils(7, 1).await.unwrap().is_ok() && b.read_coils(7, 1).await.unwrap().is_ok());
    let mut third = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    let mut buf = [0u8; 8];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), third.read(&mut buf)).await.unwrap().unwrap(),
        0,
        "refused"
    );
    drop(a);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut again = client(r.port, 1).await;
    assert!(again.read_coils(7, 1).await.unwrap().is_ok(), "a slot came free");
    drop((again, b));
    r.stop().await;

    let r = rig(|c| c.allowed_clients = vec!["10.9.9.9".into()]).await;
    let mut s = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    assert_eq!(tokio::time::timeout(Duration::from_secs(2), s.read(&mut buf)).await.unwrap().unwrap(), 0);
    assert_eq!(r.status.counters.refused.load(std::sync::atomic::Ordering::Relaxed), 1);
    r.stop().await;
}

#[tokio::test]
async fn an_idle_connection_is_closed_and_a_stop_closes_the_rest() {
    let r = rig(|c| c.idle_timeout_s = 1).await;
    let mut s = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    let mut buf = [0u8; 8];
    assert_eq!(tokio::time::timeout(Duration::from_secs(4), s.read(&mut buf)).await.unwrap().unwrap(), 0);
    let mut open = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    let port = r.port;
    r.stop().await;
    assert_eq!(tokio::time::timeout(Duration::from_secs(2), open.read(&mut buf)).await.unwrap().unwrap_or(0), 0);
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err(), "the listener is gone");
}

// ---- the status (`GET /api/v1/modbus-server/status`, D-610)

/// Wait until `f` holds (the server updates its status after it has answered, so a read right after a reply may be early).
async fn until(what: &str, f: impl Fn() -> bool) {
    let t0 = std::time::Instant::now();
    while !f() {
        assert!(t0.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn the_status_says_it_listens_which_points_it_serves_and_which_it_could_not_resolve() {
    let r = rig(|_| {}).await;
    let v = r.status.snapshot();
    assert_eq!((v["name"].clone(), v["enabled"].clone()), (serde_json::json!("modbus"), serde_json::json!(true)));
    until("the server to listen", || r.status.core().running()).await;
    let v = r.status.snapshot();
    assert_eq!(v["running"], true);
    assert_eq!(v["listen"], format!("127.0.0.1:{}", r.port), "the address the socket is bound to");
    assert!(v["since"].is_string() && v["last_error"].is_null());
    assert_eq!(v["points"]["mapped"], 5);
    assert_eq!(v["points"]["unresolved"], 1);
    assert_eq!(
        v["points"]["unresolved_list"][0],
        serde_json::json!({"tag": "SITE.PLC.Gone", "reason": "device SITE.PLC has no tag Gone"})
    );
    assert_eq!(v["connections"]["max"], 16);
    assert_eq!(v["unit_ids"], serde_json::json!([1]));
    let core = r.status.core().clone();
    r.stop().await;
    assert!(!core.running(), "stopped");
    assert!(core.snapshot(&|_, _| {})["listen"].is_null());
}

#[tokio::test]
async fn connections_requests_exceptions_and_refused_commands_are_counted() {
    let r = rig(|_| {}).await;
    let mut c = client(r.port, 1).await;
    assert!(c.read_holding_registers(0, 2).await.unwrap().is_ok());
    assert!(c.read_coils(7, 1).await.unwrap().is_ok());
    // a read of a range with no tag: exception 02; an unsupported function: 01 (not a command); two writes: 01 and commands
    assert_eq!(c.read_holding_registers(500, 1).await.unwrap().unwrap_err(), ExceptionCode::IllegalDataAddress);
    assert_eq!(c.write_single_register(0, 99).await.unwrap().unwrap_err(), ExceptionCode::IllegalFunction);
    assert_eq!(c.write_multiple_coils(7, &[false]).await.unwrap().unwrap_err(), ExceptionCode::IllegalFunction);
    let core = r.status.core().clone();
    until("five requests", || core.answered() + core.refused() == 5).await;
    let v = r.status.snapshot();
    assert_eq!(v["connections"]["current"], 1);
    assert_eq!(v["connections"]["total"], 1);
    assert_eq!(v["requests"], serde_json::json!({"answered": 2, "refused": 3, "refused_commands": 2}));
    assert_eq!(
        v["exceptions"],
        serde_json::json!({"total": 3, "by_code": [
            {"code": 1, "name": "illegal function", "count": 2},
            {"code": 2, "name": "illegal data address", "count": 1}]})
    );
    // the open connection is listed with its peer, its own counters and the bytes: 4 requests of 12 bytes and one of 14
    // (write multiple coils), answers of 13 (two registers), 10 (one coil) and three exceptions of 9
    let conn = &v["connections"]["listed"][0];
    assert!(conn["peer"].as_str().is_some_and(|p| p.starts_with("127.0.0.1:")), "{conn}");
    assert_eq!(conn["requests"], 5);
    assert_eq!(
        (conn["answered"].clone(), conn["refused"].clone(), conn["refused_commands"].clone()),
        (2.into(), 3.into(), 2.into())
    );
    assert_eq!((conn["bytes_in"].clone(), conn["bytes_out"].clone()), (62.into(), 50.into()));
    assert_eq!(v["bytes"]["in"], conn["bytes_in"]);
    drop(c);
    until("the connection to leave the list", || core.connections() == 0).await;
    let v = r.status.snapshot();
    assert_eq!(v["connections"]["listed"].as_array().unwrap().len(), 0);
    assert_eq!(v["connections"]["total"], 1);
    assert_eq!(v["requests"]["answered"], 2, "the totals outlive the connection");
    r.stop().await;
}

#[tokio::test]
async fn a_unit_the_server_does_not_serve_and_a_frame_that_is_not_modbus_are_counted() {
    let r = rig(|_| {}).await;
    let mut c = client(r.port, 7).await;
    assert_eq!(c.read_holding_registers(0, 1).await.unwrap().unwrap_err(), ExceptionCode::GatewayTargetDevice);
    let mut s = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    s.write_all(&[0, 1, 0, 1, 0, 6, 1, 3, 0, 0, 0, 1]).await.unwrap();
    assert!(closed(&mut s).await);
    let core = r.status.core().clone();
    until("the bad frame to be recorded", || core.last_error().is_some()).await;
    let v = r.status.snapshot();
    assert_eq!(
        v["exceptions"]["by_code"],
        serde_json::json!([{"code": 11, "name": "gateway target device failed to respond", "count": 1}])
    );
    assert_eq!(v["malformed_frames"], 1);
    assert!(v["last_error"].as_str().unwrap().contains("not a Modbus TCP frame"), "{v}");
    assert!(v["last_error"].as_str().unwrap().starts_with("127.0.0.1:"), "it names the peer: {v}");
    assert!(v["last_error_at"].is_string());
    r.stop().await;
}

#[tokio::test]
async fn a_connection_over_the_limit_is_counted_as_turned_away_and_never_as_accepted() {
    let r = rig(|c| {
        c.max_connections = 1;
    })
    .await;
    let mut a = client(r.port, 1).await;
    assert!(a.read_coils(7, 1).await.unwrap().is_ok());
    let mut second = TcpStream::connect(("127.0.0.1", r.port)).await.unwrap();
    let mut buf = [0u8; 8];
    assert_eq!(tokio::time::timeout(Duration::from_secs(2), second.read(&mut buf)).await.unwrap().unwrap(), 0);
    let v = r.status.snapshot();
    assert_eq!((v["connections"]["current"].clone(), v["connections"]["turned_away"].clone()), (1.into(), 1.into()));
    assert_eq!(v["connections"]["total"], 1, "a connection that was turned away was never accepted");
    drop(a);
    r.stop().await;
}

#[tokio::test]
async fn a_server_that_cannot_bind_says_why_and_is_not_running() {
    let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = taken.local_addr().unwrap().port();
    let mut cfg = base_cfg();
    cfg.port = i64::from(port);
    let north = ModbusNorth::new(cfg, &[device()]).unwrap();
    let status = north.status();
    let store = Arc::new(TagStore::with_options(64, None));
    let st = DeviceStatusReader::new(|_| None);
    let ctx = NorthContext::new("modbus", store.reader(), st);
    let err = Box::new(north).run(ctx).await.unwrap_err().to_string();
    assert!(err.contains("cannot listen") && err.contains(&port.to_string()), "{err}");
    let v = status.snapshot();
    assert_eq!(v["running"], false);
    assert!(v["last_error"].as_str().unwrap().contains(&format!("127.0.0.1:{port}")), "{v}");
    // "Address already in use" on Unix; Windows says "Only one usage of each socket address ... is normally permitted"
    let why = v["last_error"].as_str().unwrap().to_lowercase();
    assert!(why.contains("in use") || why.contains("only one usage"), "{v}");
    assert_eq!(v["points"]["mapped"], 5, "the map was resolved before the bind failed");
}

#[tokio::test]
async fn a_status_made_for_a_server_that_is_off_has_the_settings_and_zeros() {
    let mut cfg = base_cfg();
    cfg.enabled = false;
    cfg.port = 1502;
    let status = ModbusStatus::new(&cfg);
    let v = status.snapshot();
    assert_eq!(
        (v["enabled"].clone(), v["running"].clone(), v["port"].clone()),
        (false.into(), false.into(), 1502.into())
    );
    assert_eq!(v["requests"], serde_json::json!({"answered": 0, "refused": 0, "refused_commands": 0}));
    assert_eq!(v["exceptions"], serde_json::json!({"total": 0, "by_code": []}));
    // a replacement inherits the error of the server it replaces
    let old = ModbusStatus::new(&cfg);
    old.set_start_error("cannot listen on 0.0.0.0:1502: Address already in use");
    status.inherit_error(&old);
    assert_eq!(status.snapshot()["last_error"], "cannot listen on 0.0.0.0:1502: Address already in use");
}
