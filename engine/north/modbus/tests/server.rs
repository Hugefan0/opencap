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
