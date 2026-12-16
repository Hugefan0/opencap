//! The Modbus RTU writer (RFC 0002 phase 3): what goes on the wire for each tag type, the refusals, and what a serial
//! line adds (one unit id per request, broadcast refused, the line closed after an unanswered write). RTU frames on a TCP
//! socket from the testkit's RTU slave, behind a counting proxy that parses the frames. Built and run only with
//! `--features writes`. Loopback only: no real device is involved.
#![cfg(feature = "writes")]

use std::time::{Duration, Instant};

use opencap_core::config::{DType, Device, Tag};
use opencap_core::driver::Driver;
use opencap_core::value::Value;
use opencap_core::writes::{WriteFrame, WriteOutcome};
use opencap_driver_modbus_rtu::ModbusRtuDriver;
use opencap_testkit::{CountingProxy, ModbusSlave, SlaveBehaviour};
use serde_json::json;

fn device(port: u16, extra: serde_json::Value) -> Device {
    let mut d = Device::new("S/PLC", "S", "PLC", "modbus_rtu", "127.0.0.1", i64::from(port), vec![]);
    d.timeout_ms = 400;
    let mut p = json!({"transport": "tcp", "unit_id": 1, "inter_frame_ms": 0});
    p.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    d.params = p.as_object().unwrap().clone();
    d
}

fn frame(d: &Device, addr: &str, dtype: DType, raw: Value) -> WriteFrame {
    WriteFrame::unchecked_for_tests(d, &Tag::new("T", addr, dtype), raw)
}

struct Rig {
    slave: ModbusSlave,
    proxy: CountingProxy,
    driver: ModbusRtuDriver,
    device: Device,
}

async fn rig(units: &[u8], extra: serde_json::Value) -> Rig {
    let slave = ModbusSlave::start_rtu(units).await.unwrap();
    let proxy = CountingProxy::start_rtu(slave.addr()).await.unwrap();
    let device = device(proxy.addr().port(), extra);
    let mut driver = ModbusRtuDriver::new(&device).unwrap();
    driver.connect().await.unwrap();
    Rig { slave, proxy, driver, device }
}

async fn send(r: &mut Rig, addr: &str, dtype: DType, raw: Value) -> WriteOutcome {
    let f = frame(&r.device, addr, dtype, raw);
    r.driver.as_writer().expect("the driver can write").write(&f).await
}

#[tokio::test]
async fn each_tag_type_lands_in_the_slave_with_exactly_one_write_frame() {
    let mut r = rig(&[1], json!({})).await;
    assert!(matches!(send(&mut r, "000005", DType::Bool, Value::Bool(true)).await, WriteOutcome::Written { .. }));
    assert!(r.slave.coil(4), "FC05 set coil 4");
    assert_eq!(r.proxy.frames(), [5]);
    let out = send(&mut r, "400007", DType::Int16, Value::Int(-2)).await;
    assert_eq!(out, WriteOutcome::Written { wire: "FC06 ok".into() });
    assert_eq!(r.slave.holding(6), 0xFFFE);
    send(&mut r, "400010", DType::Float32, Value::Float(1.5)).await;
    // first_word_low is the default: the low word first
    assert_eq!((r.slave.holding(9), r.slave.holding(10)), (0x0000, 0x3FC0));
    send(&mut r, "400020", DType::Uint32, Value::Int(0x0001_0002)).await;
    assert_eq!((r.slave.holding(19), r.slave.holding(20)), (0x0002, 0x0001));
    assert_eq!(r.proxy.frames(), [5, 6, 16, 16], "one frame per write, nothing else");
    // every one carried the device's unit id
    assert!(r.slave.requests().iter().all(|(_, unit)| *unit == 1));
    assert!(r.driver.connected());
}

#[tokio::test]
async fn fc15_fc16_and_fc22_when_the_device_asks_for_them() {
    let mut r = rig(&[1], json!({"write_use_fc15": true, "write_use_fc16": true, "write_mask_register": true})).await;
    send(&mut r, "000005", DType::Bool, Value::Bool(true)).await;
    send(&mut r, "400007", DType::Uint16, Value::Int(7)).await;
    r.slave.set_holding(29, 0b1111_0000);
    send(&mut r, "400030.3", DType::Bool, Value::Bool(true)).await;
    assert_eq!(r.proxy.frames(), [15, 16, 22]);
    assert!(r.slave.coil(4));
    assert_eq!(r.slave.holding(6), 7);
    assert_eq!(r.slave.holding(29), 0b1111_1000, "FC22 changed bit 3 and nothing else");
}

#[tokio::test]
async fn a_refused_tag_puts_nothing_on_the_wire() {
    let mut r = rig(&[1], json!({})).await;
    for (addr, dtype, v) in [
        ("100001", DType::Bool, Value::Bool(true)),
        ("300001", DType::Uint16, Value::Int(1)),
        ("400030.3", DType::Bool, Value::Bool(true)), // FC22 is off by default: a bit in a register is not written
        ("400001", DType::Int64, Value::Int(1)),
        ("400001", DType::Float64, Value::Float(1.0)),
        ("400001.10H", DType::String, Value::Str("x".into())),
        ("400001[4]", DType::Uint16, Value::Int(1)),
        ("400001", DType::Bcd16, Value::Int(1)),
        ("400001", DType::Int16, Value::Int(40000)), // does not fit
    ] {
        assert!(matches!(send(&mut r, addr, dtype, v).await, WriteOutcome::NotSent { .. }), "{addr}");
    }
    assert!(r.proxy.frames().is_empty(), "{:?}", r.proxy.frames());
    // not connected: nothing sent either
    r.driver.close().await;
    assert!(matches!(send(&mut r, "400007", DType::Int16, Value::Int(1)).await, WriteOutcome::NotSent { .. }));
    assert!(r.proxy.frames().is_empty());
}

#[tokio::test]
async fn the_broadcast_address_and_reserved_units_are_never_written() {
    // unit 0 is every device on the line at once, and none answers; 248 to 255 are reserved
    for unit in [0i64, 248, 255] {
        let slave = ModbusSlave::start_rtu(&[1]).await.unwrap();
        let proxy = CountingProxy::start_rtu(slave.addr()).await.unwrap();
        let d = device(proxy.addr().port(), json!({"unit_id": unit}));
        let mut driver = ModbusRtuDriver::new(&d).unwrap();
        driver.connect().await.unwrap();
        // the pipeline asks first, and the refusal says why
        let why = driver.as_writer().unwrap().refusal(&Tag::new("A", "400001", DType::Uint16)).expect("refused");
        assert!(why.contains("unit_id") && why.contains(&unit.to_string()), "{why}");
        // and the driver refuses again if it is asked anyway
        let out = driver.as_writer().unwrap().write(&frame(&d, "400001", DType::Uint16, Value::Int(5))).await;
        assert!(matches!(&out, WriteOutcome::NotSent { reason } if reason.contains("unit_id")), "{unit}: {out:?}");
        assert!(proxy.frames().is_empty(), "unit {unit}: {:?}", proxy.frames());
        assert_eq!(slave.holding(0), 0, "unit {unit}: nothing reached a register");
    }
}

#[tokio::test]
async fn an_exception_is_a_rejection_the_slave_keeps_its_value_and_the_line_stays_open() {
    let mut r = rig(&[1], json!({})).await;
    r.slave.set_holding(6, 11);
    r.slave.set_behaviour(SlaveBehaviour::RejectWrites(2));
    let out = send(&mut r, "400007", DType::Int16, Value::Int(5)).await;
    assert!(matches!(&out, WriteOutcome::Rejected { wire } if wire.contains("exception 02")), "{out:?}");
    assert_eq!(r.slave.holding(6), 11);
    assert_eq!(r.proxy.frames(), [6], "one attempt, never retried");
    assert!(r.driver.connected(), "an exception is an answer: the line is fine");
    r.slave.set_behaviour(SlaveBehaviour::Normal);
    assert!(matches!(send(&mut r, "400007", DType::Int16, Value::Int(5)).await, WriteOutcome::Written { .. }));
    assert_eq!(r.slave.holding(6), 5);
}

#[tokio::test]
async fn no_answer_after_sending_is_unknown_not_retried_and_closes_the_line() {
    let mut r = rig(&[1], json!({"close_on_timeout": false})).await;
    r.slave.set_behaviour(SlaveBehaviour::SwallowWriteReplies);
    let out = send(&mut r, "400007", DType::Int16, Value::Int(5)).await;
    assert!(matches!(&out, WriteOutcome::Unknown { reason } if reason.contains("no reply")), "{out:?}");
    assert_eq!(r.slave.holding(6), 5, "the slave did take it: the read-back is what tells");
    assert_eq!(r.proxy.frames(), [6], "exactly one frame");
    // `close_on_timeout: false` is for reads. A write that got no answer closes the line anyway: a late reply must
    // never be read as the answer to the next request
    assert!(!r.driver.connected());

    // a device that neither stores nor answers: unknown as well, and the value is untouched
    let mut r = rig(&[1], json!({})).await;
    r.slave.set_behaviour(SlaveBehaviour::DiscardWrites);
    let out = send(&mut r, "400007", DType::Int16, Value::Int(5)).await;
    assert!(matches!(out, WriteOutcome::Unknown { .. }), "{out:?}");
    assert_eq!(r.slave.holding(6), 0);
    assert_eq!(r.proxy.frames(), [6]);
}

#[tokio::test]
async fn a_connection_lost_after_sending_is_unknown() {
    let mut r = rig(&[1], json!({})).await;
    r.slave.set_behaviour(SlaveBehaviour::DropOnWrite);
    let out = send(&mut r, "000005", DType::Bool, Value::Bool(true)).await;
    assert!(matches!(out, WriteOutcome::Unknown { .. }), "{out:?}");
    assert_eq!(r.proxy.frames(), [5]);
    assert!(!r.driver.connected());
}

#[tokio::test]
async fn a_unit_that_is_not_on_the_line_is_unknown_and_nothing_else_changes() {
    // the line has units 1 and 2; the device is configured for 9, which nobody answers
    let slave = ModbusSlave::start_rtu(&[1, 2]).await.unwrap();
    let proxy = CountingProxy::start_rtu(slave.addr()).await.unwrap();
    let d = device(proxy.addr().port(), json!({"unit_id": 9}));
    let mut driver = ModbusRtuDriver::new(&d).unwrap();
    driver.connect().await.unwrap();
    let out = driver.as_writer().unwrap().write(&frame(&d, "400007", DType::Int16, Value::Int(5))).await;
    assert!(matches!(out, WriteOutcome::Unknown { .. }), "{out:?}");
    assert_eq!(proxy.frames(), [6]);
    assert_eq!(
        slave.holding(6),
        0,
        "no unit answered and none was written: the slave does not apply a write for a unit that is not there"
    );
    assert_eq!(slave.requests().iter().map(|(_, u)| *u).collect::<Vec<_>>(), [9]);
}

#[tokio::test]
async fn units_on_one_line_share_it_and_each_write_carries_its_own_unit_id() {
    let slave = ModbusSlave::start_rtu(&[1, 2]).await.unwrap();
    let proxy = CountingProxy::start_rtu(slave.addr()).await.unwrap();
    let (d1, d2) =
        (device(proxy.addr().port(), json!({"unit_id": 1})), device(proxy.addr().port(), json!({"unit_id": 2})));
    let (mut a, mut b) = (ModbusRtuDriver::new(&d1).unwrap(), ModbusRtuDriver::new(&d2).unwrap());
    a.connect().await.unwrap();
    b.connect().await.unwrap();
    assert!(a.shares_line_with(&b));
    // interleaved: unit 1, unit 2, unit 1, unit 2
    for (unit, v) in [(1, 11), (2, 22), (1, 33), (2, 44)] {
        let (drv, d) = if unit == 1 { (&mut a, &d1) } else { (&mut b, &d2) };
        let out = drv.as_writer().unwrap().write(&frame(d, "400007", DType::Int16, Value::Int(v))).await;
        assert!(matches!(out, WriteOutcome::Written { .. }), "{out:?}");
    }
    assert_eq!(slave.requests().iter().map(|(_, u)| *u).collect::<Vec<_>>(), [1, 2, 1, 2]);
    assert_eq!(proxy.frames(), [6, 6, 6, 6]);

    // one unit's unanswered write closes the shared line: the other unit has to reconnect on its next request
    slave.set_behaviour(SlaveBehaviour::DiscardWrites);
    let out = a.as_writer().unwrap().write(&frame(&d1, "400007", DType::Int16, Value::Int(1))).await;
    assert!(matches!(out, WriteOutcome::Unknown { .. }));
    assert!(!a.connected() && !b.connected());
    slave.set_behaviour(SlaveBehaviour::Normal);
    let out = b.as_writer().unwrap().write(&frame(&d2, "400007", DType::Int16, Value::Int(5))).await;
    assert!(matches!(&out, WriteOutcome::NotSent { reason } if reason.contains("not connected")), "{out:?}");
    assert_eq!(proxy.frames().len(), 5, "the second unit sent nothing on a closed line");
}

#[tokio::test]
async fn the_inter_frame_gap_is_kept_before_a_write() {
    let mut r = rig(&[1], json!({"inter_frame_ms": 120})).await;
    let t0 = Instant::now();
    for v in 1..=3 {
        send(&mut r, "400007", DType::Int16, Value::Int(v)).await;
    }
    // the first goes at once; the next two each wait the gap after the previous frame
    assert!(t0.elapsed() >= Duration::from_millis(2 * 120 - 10), "{:?}", t0.elapsed());
    let times: Vec<_> = r.slave.requests().iter().map(|(t, _)| *t).collect();
    for pair in times.windows(2) {
        assert!(pair[1] - pair[0] >= Duration::from_millis(115), "{:?}", pair[1] - pair[0]);
    }
}

#[tokio::test]
async fn a_device_that_acknowledges_and_ignores_the_write_is_seen_only_by_the_read_back() {
    // the driver can only report what the wire said: the pipeline's read-back is what finds the lie
    let mut r = rig(&[1], json!({})).await;
    r.slave.set_holding(6, 11);
    r.slave.set_behaviour(SlaveBehaviour::AcknowledgeWithoutStoring);
    let out = send(&mut r, "400007", DType::Int16, Value::Int(5)).await;
    assert_eq!(out, WriteOutcome::Written { wire: "FC06 ok".into() });
    assert_eq!(r.slave.holding(6), 11);
}

#[test]
fn the_refusal_the_pipeline_asks_for_comes_from_the_driver() {
    let d = device(1, json!({}));
    let mut drv = ModbusRtuDriver::new(&d).unwrap();
    let w = drv.as_writer().unwrap();
    assert!(w.refusal(&Tag::new("A", "400001", DType::Uint16)).is_none());
    assert!(w.refusal(&Tag::new("B", "100001", DType::Bool)).is_some());
    assert!(w.refusal(&Tag::new("C", "400001.2", DType::Bool)).is_some());
    let d2 = device(1, json!({"write_mask_register": true}));
    let mut drv2 = ModbusRtuDriver::new(&d2).unwrap();
    assert!(drv2.as_writer().unwrap().refusal(&Tag::new("C", "400001.2", DType::Bool)).is_none());
    let bad = device(1, json!({"write_use_fc15": "yes"}));
    let why = ModbusRtuDriver::new(&bad).unwrap().as_writer().unwrap().refusal(&Tag::new("A", "400001", DType::Uint16));
    assert!(why.is_some_and(|m| m.starts_with("modbus_rtu param write_use_fc15")), "the text names this driver");
}
