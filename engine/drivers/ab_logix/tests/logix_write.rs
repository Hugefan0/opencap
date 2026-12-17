//! The Logix writer (RFC 0002 phase 1): the Write Tag request, and what goes on the wire, measured by a counting proxy in
//! front of a small ControlLogix simulator (`opencap-testkit`). Built and run only with `--features writes`.
#![cfg(feature = "writes")]

use opencap_core::config::{DType, Device, Tag};
use opencap_core::driver::Driver;
use opencap_core::value::Value;
use opencap_core::writes::{WriteFrame, WriteOutcome};
use opencap_driver_ab_logix::write::{address_refusal, controller_type, encode_value, write_tag_request};
use opencap_driver_ab_logix::AbLogixDriver;
use opencap_testkit::{Atomic, CountingProxy, LogixBehaviour, LogixSim};

#[test]
fn the_write_tag_request_is_built_from_the_path_type_and_value() {
    let path = opencap_driver_ab_logix::cip::symbolic_path("SP").unwrap();
    let r = write_tag_request(&path, 0xC4, &encode_value(DType::Int32, &Value::Int(-2)).unwrap());
    // service, path (word count, 0x91, length, "SP"), type, one element, the value
    assert_eq!(r, [0x4D, 2, 0x91, 2, b'S', b'P', 0xC4, 0, 1, 0, 0xFE, 0xFF, 0xFF, 0xFF]);
    assert_eq!(encode_value(DType::Bool, &Value::Bool(true)).unwrap(), [0xFF]);
    assert_eq!(encode_value(DType::Bool, &Value::Bool(false)).unwrap(), [0x00]);
    assert_eq!(encode_value(DType::Int16, &Value::Int(300)).unwrap(), [0x2C, 0x01]);
    assert_eq!(encode_value(DType::Float32, &Value::Float(1.5)).unwrap(), 1.5f32.to_le_bytes());
    for (dtype, v) in [
        (DType::Int16, Value::Int(40000)),
        (DType::Int16, Value::Float(1.5)),
        (DType::Int32, Value::Int(1 << 40)),
        (DType::Float32, Value::Float(1e300)),
        (DType::Bool, Value::Int(1)),
        (DType::Uint16, Value::Int(1)),
        (DType::String, Value::Str("x".into())),
    ] {
        assert!(encode_value(dtype, &v).is_err(), "{dtype:?} {v:?}");
    }
}

#[test]
fn what_cannot_be_written_is_refused_by_shape() {
    assert_eq!(controller_type(DType::Bool), Ok(0xC1));
    assert_eq!(controller_type(DType::Int16), Ok(0xC3));
    assert_eq!(controller_type(DType::Int32), Ok(0xC4));
    assert_eq!(controller_type(DType::Float32), Ok(0xCA));
    for (addr, dtype, why) in [
        ("Tank.5", DType::Bool, "bit of an integer"),
        ("Arr[3]", DType::Int32, "array element"),
        ("Speed", DType::Uint16, "uint16"),
        ("Speed", DType::Int64, "int64"),
        ("Name", DType::String, "string"),
        ("not a name!", DType::Int32, "illegal"),
    ] {
        let r = address_refusal(addr, dtype, false);
        assert!(r.as_deref().is_some_and(|m| m.contains(why)), "{addr}: {r:?}");
    }
    for (addr, dtype) in
        [("SP", DType::Int32), ("Program:Main.SP", DType::Float32), ("Run", DType::Bool), ("A.B", DType::Int16)]
    {
        assert_eq!(address_refusal(addr, dtype, false), None, "{addr}");
    }
}

fn device(port: u16) -> Device {
    let mut d = Device::new("S/PLC", "S", "PLC", "ab_logix", "127.0.0.1", i64::from(port), vec![]);
    d.timeout_ms = 500;
    d
}

fn frame(d: &Device, name: &str, dtype: DType, raw: Value) -> WriteFrame {
    WriteFrame::unchecked_for_tests(d, &Tag::new("T", name, dtype), raw)
}

struct Rig {
    sim: LogixSim,
    proxy: CountingProxy,
    driver: AbLogixDriver,
    device: Device,
}

async fn rig() -> Rig {
    let sim = LogixSim::start(&[
        ("SP", Atomic::Dint),
        ("Flow", Atomic::Real),
        ("Mode", Atomic::Int),
        ("Run", Atomic::Bool),
        ("Wide", Atomic::Dint),
    ])
    .await
    .unwrap();
    let proxy = CountingProxy::start_eip(sim.addr()).await.unwrap();
    let device = device(proxy.addr().port());
    let mut driver = AbLogixDriver::new(&device).unwrap();
    driver.connect().await.expect("the driver connects to the simulator");
    Rig { sim, proxy, driver, device }
}

async fn send(r: &mut Rig, name: &str, dtype: DType, raw: Value) -> WriteOutcome {
    let f = frame(&r.device, name, dtype, raw);
    r.driver.as_writer().expect("the driver can write").write(&f).await
}

#[tokio::test]
async fn the_driver_connects_and_the_identity_is_the_controllers() {
    let mut r = rig().await;
    let id = r.driver.identity().await;
    assert_eq!(id["product_name"], "1756-L83E/B");
    assert_eq!(id["revision"], "32.11");
    assert_eq!(id["keyswitch"], "RUN", "the simulator's identity status word 0x1060");
    assert!(r.proxy.non_read_frames().is_empty(), "connecting writes nothing: {:?}", r.proxy.non_read_frames());
}

#[tokio::test]
async fn each_scalar_type_lands_in_the_controller_with_exactly_one_write_frame() {
    let mut r = rig().await;
    let ok = |o: WriteOutcome| assert_eq!(o, WriteOutcome::Written { wire: "CIP Write Tag ok".into() });
    ok(send(&mut r, "SP", DType::Int32, Value::Int(-1234)).await);
    ok(send(&mut r, "Flow", DType::Float32, Value::Float(12.25)).await);
    ok(send(&mut r, "Mode", DType::Int16, Value::Int(7)).await);
    ok(send(&mut r, "Run", DType::Bool, Value::Bool(true)).await);
    assert_eq!(r.sim.dint("SP"), -1234);
    assert_eq!(r.sim.real("Flow"), 12.25);
    assert_eq!(r.sim.int("Mode"), 7);
    assert!(r.sim.bool("Run"));
    assert_eq!(r.proxy.non_read_frames(), [0x4D; 4], "one Write Tag per write, nothing else");
    // and the driver reads back what it wrote
    let tags = [
        Tag::new("SP", "SP", DType::Int32),
        Tag::new("Flow", "Flow", DType::Float32),
        Tag::new("Run", "Run", DType::Bool),
    ];
    let refs: Vec<&Tag> = tags.iter().collect();
    let plan = r.driver.plan(&refs);
    let mut seen = std::collections::HashMap::new();
    for b in &plan.blocks {
        seen.extend(r.driver.read(b.as_ref()).await.unwrap());
    }
    assert_eq!(seen["SP"].value, Some(Value::Int(-1234)));
    assert_eq!(seen["Flow"].value, Some(Value::Float(12.25)));
    assert_eq!(seen["Run"].value, Some(Value::Bool(true)));
    r.sim.set_bool("Run", false);
}

#[tokio::test]
async fn a_tag_that_is_not_what_the_config_says_puts_nothing_on_the_wire() {
    let mut r = rig().await;
    for (name, dtype, v) in [
        ("Mode", DType::Int32, Value::Int(1)), // an INT in the controller, configured as int32
        ("SP", DType::Int16, Value::Int(1)),   // a DINT in the controller, configured as int16
        ("Flow", DType::Int32, Value::Int(1)), // a REAL
        ("Nope", DType::Int32, Value::Int(1)), // not in the tag list
        ("SP.3", DType::Bool, Value::Bool(true)), // a bit of an integer
        ("SP", DType::Uint32, Value::Int(1)),  // unsigned: not written
        ("SP", DType::Int32, Value::Int(1 << 40)), // does not fit
    ] {
        assert!(matches!(send(&mut r, name, dtype, v).await, WriteOutcome::NotSent { .. }), "{name}");
    }
    assert!(r.proxy.non_read_frames().is_empty(), "{:?}", r.proxy.non_read_frames());
    assert_eq!(r.sim.dint("SP"), 0);
    // not connected: nothing sent either
    r.driver.close().await;
    assert!(matches!(send(&mut r, "SP", DType::Int32, Value::Int(1)).await, WriteOutcome::NotSent { .. }));
    assert!(r.proxy.non_read_frames().is_empty());
}

#[tokio::test]
async fn a_cip_error_is_a_rejection_and_the_controller_keeps_its_value() {
    let mut r = rig().await;
    r.sim.set_dint("SP", 11);
    r.sim.set_behaviour(LogixBehaviour::RejectWrites(0x0F)); // permission denied
    let out = send(&mut r, "SP", DType::Int32, Value::Int(5)).await;
    assert!(matches!(&out, WriteOutcome::Rejected { wire } if wire.contains("0x0f")), "{out:?}");
    assert_eq!(r.sim.dint("SP"), 11);
    assert_eq!(r.proxy.non_read_frames(), [0x4D], "one attempt, never retried");
    assert!(r.driver.connected(), "a CIP status leaves the connection usable");
}

#[tokio::test]
async fn no_answer_or_a_lost_connection_after_sending_is_unknown_and_not_retried() {
    let mut r = rig().await;
    r.sim.set_behaviour(LogixBehaviour::SwallowWriteReplies);
    let out = send(&mut r, "SP", DType::Int32, Value::Int(5)).await;
    assert!(matches!(&out, WriteOutcome::Unknown { reason } if reason.contains("may or may not")), "{out:?}");
    assert_eq!(r.sim.dint("SP"), 5, "the controller took it: the read-back is what tells");
    assert_eq!(r.proxy.non_read_frames(), [0x4D], "exactly one frame");
    assert!(!r.driver.connected(), "the connection is dropped so the next request starts clean");

    let mut r = rig().await;
    r.sim.set_behaviour(LogixBehaviour::DropOnWrite);
    let out = send(&mut r, "SP", DType::Int32, Value::Int(6)).await;
    assert!(matches!(out, WriteOutcome::Unknown { .. }), "{out:?}");
    assert_eq!(r.proxy.non_read_frames(), [0x4D]);
}

#[test]
fn the_refusal_the_pipeline_asks_for_comes_from_the_driver() {
    let d = device(1);
    let mut drv = AbLogixDriver::new(&d).unwrap();
    let w = drv.as_writer().unwrap();
    assert!(w.refusal(&Tag::new("A", "SP", DType::Int32)).is_none());
    assert!(w.refusal(&Tag::new("B", "SP.3", DType::Bool)).is_some());
    assert!(w.refusal(&Tag::new("C", "SP", DType::Uint16)).is_some());
}
