//! The S7 writer (RFC 0002 phase 3, D-758): the PDU built for each tag type, what goes on the wire, the refusals, and the
//! outcomes (rejected, no answer, a lost connection, an answer that was not true). The testkit's `S7Sim` is a small CPU that
//! parses the PDUs itself; a counting proxy in front of it parses them too, so "one write" and "none" are measured on the
//! wire. Built and run only with `--features writes`. Loopback only: no real PLC is involved.
#![cfg(feature = "writes")]

use opentag_core::config::{DType, Device, Tag};
use opentag_core::driver::Driver;
use opentag_core::value::Value;
use opentag_core::writes::{WriteFrame, WriteOutcome};
use opentag_driver_s7::proto::{check_read_only, REFUSED_JOB_FUNCTIONS};
use opentag_driver_s7::write::{address_refusal, build_pdu, check_write_pdu, plan_write, S7Write};
use opentag_driver_s7::{S7Driver, S7Params};
use opentag_testkit::proxy::{S7_SETUP, S7_WRITE};
use opentag_testkit::{CountingProxy, S7Behaviour, S7Sim};
use serde_json::json;

fn little() -> S7Params {
    S7Params { byte_order_big: false, ..S7Params::default() }
}

fn device(port: u16, params: serde_json::Value) -> Device {
    let mut d = Device::new("S/PLC", "S", "PLC", "s7", "127.0.0.1", i64::from(port), vec![]);
    d.timeout_ms = 400;
    d.params = params.as_object().unwrap().clone();
    d
}

struct Rig {
    plc: S7Sim,
    proxy: CountingProxy,
    driver: S7Driver,
    device: Device,
}

async fn rig(params: serde_json::Value) -> Rig {
    let plc = S7Sim::start().await.unwrap();
    let proxy = CountingProxy::start_s7(plc.addr()).await.unwrap();
    let device = device(proxy.addr().port(), params);
    let mut driver = S7Driver::new(&device).unwrap();
    driver.connect().await.unwrap();
    Rig { plc, proxy, driver, device }
}

async fn send(r: &mut Rig, addr: &str, dtype: DType, raw: Value) -> WriteOutcome {
    let f = WriteFrame::unchecked_for_tests(&r.device, &Tag::new("T", addr, dtype), raw);
    r.driver.as_writer().expect("the driver can write").write(&f).await
}

/// A read of one tag through the driver, to see what the PLC holds as the engine would read it back.
async fn read_back(r: &mut Rig, addr: &str, dtype: DType) -> Option<Value> {
    let tag = Tag::new("T", addr, dtype);
    let plan = r.driver.plan(&[&tag]);
    let block = plan.blocks[0].clone();
    r.driver.read(block.as_ref()).await.unwrap().remove("T").and_then(|v| v.value)
}

fn ok() -> WriteOutcome {
    WriteOutcome::Written { wire: "S7 write var ok".into() }
}

#[test]
fn the_request_bytes_follow_the_layout_of_write_var() {
    let p = S7Params::default();
    let w = plan_write("DB100,W4", DType::Uint16, &Value::Int(0x1234), &p).unwrap();
    assert_eq!(w, S7Write::Bytes { area: 0x84, db: 100, start: 4, bytes: vec![0x12, 0x34] });
    #[rustfmt::skip]
    assert_eq!(build_pdu(7, &w), [
        0x32, 0x01, 0, 0, 0, 7, 0, 14, 0, 6,                     // job 7, 14 bytes of parameters, 6 of data
        0x05, 1,                                                 // write var, one item
        0x12, 0x0A, 0x10, 0x02, 0, 2, 0, 100, 0x84, 0, 0, 0x20,  // 2 bytes of DB100 from bit 32
        0x00, 0x04, 0, 16, 0x12, 0x34,                           // 16 bits
    ]);
    let w = plan_write("DB1.DBX4.3", DType::Bool, &Value::Bool(true), &p).unwrap();
    assert_eq!(w, S7Write::Bit { area: 0x84, db: 1, start: 4, bit: 3, on: true });
    #[rustfmt::skip]
    assert_eq!(build_pdu(8, &w), [
        0x32, 0x01, 0, 0, 0, 8, 0, 14, 0, 5,
        0x05, 1,
        0x12, 0x0A, 0x10, 0x01, 0, 1, 0, 1, 0x84, 0, 0, 0x23,    // one bit, bit 35
        0x00, 0x03, 0, 1, 1,                                     // one bit
    ]);
    for (address, dtype, v) in
        [("MD65532", DType::Float32, Value::Float(1.5)), ("M10.7", DType::Bool, Value::Bool(false))]
    {
        let pdu = build_pdu(1, &plan_write(address, dtype, &v, &p).unwrap());
        assert_eq!(check_write_pdu(&pdu), None, "{address}");
        assert!(check_read_only(&pdu).is_some(), "the door of the read path refuses the same PDU");
    }
}

#[test]
fn values_are_encoded_in_the_tags_byte_order() {
    let (big, small) = (S7Params::default(), little());
    let bytes = |a: &str, d: DType, v: Value, p: &S7Params| match plan_write(a, d, &v, p).unwrap() {
        S7Write::Bytes { bytes, .. } => bytes,
        other => panic!("{other:?}"),
    };
    assert_eq!(bytes("DB1,INT0", DType::Int16, Value::Int(-2), &big), [0xFF, 0xFE]);
    assert_eq!(bytes("DB1,INT0", DType::Int16, Value::Int(-2), &small), [0xFE, 0xFF]);
    assert_eq!(bytes("DB1,DINT0", DType::Int32, Value::Int(i64::from(i32::MIN)), &big), [0x80, 0, 0, 0]);
    assert_eq!(bytes("DB1,D0", DType::Uint32, Value::Int(0x0102_0304), &small), [4, 3, 2, 1]);
    assert_eq!(bytes("DB1,REAL0", DType::Float32, Value::Float(12.5), &big), [0x41, 0x48, 0, 0]);
    assert_eq!(bytes("DB1,B0", DType::Uint16, Value::Int(255), &big), [0xFF]);
    assert_eq!(bytes("DB1,B0", DType::Int16, Value::Int(-128), &big), [0x80]);
    // bit 0 of a word is in its second byte, or in its first when the bytes are reversed
    let bit = |a: &str, p: &S7Params| match plan_write(a, DType::Bool, &Value::Bool(true), p).unwrap() {
        S7Write::Bit { start, bit, .. } => (start, bit),
        other => panic!("{other:?}"),
    };
    assert_eq!((bit("DB1,W4.0", &big), bit("DB1,W4.0", &small)), ((5, 0), (4, 0)));
    assert_eq!((bit("DB1,W4.10", &big), bit("DB1,W4.10", &small)), ((4, 2), (5, 2)));
    assert_eq!((bit("DB1,D4.31", &big), bit("DB1,D4.31", &small)), ((4, 7), (7, 7)));
    assert_eq!(bit("DB1,B4.6", &small), (4, 6));
}

#[test]
fn what_cannot_be_written_is_refused_before_the_socket() {
    let p = S7Params::default();
    for (addr, dtype, why) in [
        ("I0.0", DType::Bool, "input"),
        ("IW4", DType::Uint16, "input"),
        ("Q0.0", DType::Bool, "output"),
        ("QW4", DType::Uint16, "output"),
        ("T1", DType::Uint32, "timer"),
        ("C1", DType::Uint16, "counter"),
        ("DB1,INT0[4]", DType::Int16, "array"),
        ("DB1,STRING0.20", DType::String, "not writable"),
        ("DB1,B0.10", DType::String, "not writable"),
        ("DB1,LREAL0", DType::Float64, "not writable"),
        ("DB1,LINT0", DType::Int64, "not writable"),
        ("DB1,LWORD0.3", DType::Bool, "not writable"),
        ("DB1,W0", DType::Bcd16, "not writable"),
        ("DB1,DT0", DType::Date, "not writable"),
        ("DB1,B0", DType::Uint8, "not writable"),
        ("DB1,X0.1", DType::Uint16, "bool"),
        ("nonsense", DType::Uint16, "not an S7 address"),
    ] {
        let r = address_refusal(addr, dtype, &p);
        assert!(r.as_deref().is_some_and(|m| m.contains(why)), "{addr}: {r:?}");
        assert!(plan_write(addr, dtype, &Value::Int(1), &p).is_err(), "{addr}");
    }
    // a value that does not fit is refused too (the pipeline knows the dtype, only the driver knows the width)
    for (addr, dtype, v) in [
        ("DB1,INT0", DType::Int16, Value::Int(40000)),
        ("DB1,W0", DType::Uint16, Value::Int(-1)),
        ("DB1,W0", DType::Uint16, Value::Float(1.5)),
        ("DB1,B0", DType::Uint16, Value::Int(256)),
        ("DB1,B0", DType::Int32, Value::Int(200)),
        ("DB1,D0", DType::Uint32, Value::Int(1 << 32)),
        ("DB1,REAL0", DType::Float32, Value::Float(1e300)),
        ("DB1,REAL0", DType::Float32, Value::Float(f64::NAN)),
        ("DB1,X0.0", DType::Bool, Value::Int(1)),
        ("DB1,W0", DType::Uint16, Value::Bool(true)),
    ] {
        assert_eq!(address_refusal(addr, dtype, &p), None, "{addr}");
        assert!(plan_write(addr, dtype, &v, &p).is_err(), "{addr} {v:?}");
    }
}

#[test]
fn the_write_door_lets_through_one_job_and_nothing_else() {
    let p = S7Params::default();
    let word = build_pdu(1, &plan_write("DB1,W4", DType::Uint16, &Value::Int(1), &p).unwrap());
    let bit = build_pdu(1, &plan_write("M4.3", DType::Bool, &Value::Bool(true), &p).unwrap());
    assert_eq!((check_write_pdu(&word), check_write_pdu(&bit)), (None, None));
    let refused = |good: &[u8], at: usize, bytes: &[u8], what: &str| {
        let mut f = good.to_vec();
        f[at..at + bytes.len()].copy_from_slice(bytes);
        assert!(check_write_pdu(&f).is_some(), "{what}");
    };
    // every other job: reads, setup, the block services, PLC control, stop
    for f in REFUSED_JOB_FUNCTIONS.into_iter().chain([0x04, 0xF0, 0x00]).filter(|f| *f != 0x05) {
        refused(&word, 10, &[f], "another function");
    }
    refused(&word, 1, &[7], "USERDATA");
    refused(&word, 11, &[2], "two items");
    refused(&word, 14, &[0xB2], "a symbolic address");
    refused(&word, 7, &[26], "a wrong parameter length");
    refused(&word, 9, &[8], "a wrong data length");
    refused(&word, 17, &[3], "three bytes");
    refused(&word, 17, &[4], "four bytes with the data of two");
    refused(&word, 19, &[0], "no data block");
    for area in [0x80, 0x81, 0x82, 0x83, 0x85, 0x1C, 0x1D] {
        refused(&word, 20, &[area], "another area");
    }
    refused(&word, 23, &[0x21], "bytes that begin at a bit");
    refused(&word, 25, &[3], "another transport size");
    refused(&bit, 17, &[2], "two bits");
    refused(&bit, 27, &[8], "a bit with the length of a byte");
    refused(&bit, 28, &[2], "a bit that is not 0 or 1");
    assert!(check_write_pdu(&word[..word.len() - 1]).is_some());
    assert!(check_write_pdu(&[word, vec![0]].concat()).is_some());
    assert!(check_write_pdu(b"").is_some());
}

#[tokio::test]
async fn each_tag_type_lands_in_the_plc_with_exactly_one_write() {
    let mut r = rig(json!({})).await;
    r.plc.set_bytes(1, 0, &[0xAA; 24]);
    r.plc.set_bytes(0, 10, &[0xAA; 3]);
    assert_eq!(send(&mut r, "DB1,INT2", DType::Int16, Value::Int(-2)).await, ok());
    assert_eq!(r.plc.bytes(1, 1), [0xAA, 0xFF, 0xFE, 0xAA], "two bytes and no other");
    assert_eq!(send(&mut r, "DB1,REAL6", DType::Float32, Value::Float(1.5)).await, ok());
    assert_eq!(r.plc.bytes(1, 5), [0xAA, 0x3F, 0xC0, 0, 0, 0xAA]);
    assert_eq!(send(&mut r, "DB1.DBD12", DType::Uint32, Value::Int(70000)).await, ok());
    assert_eq!(r.plc.bytes(1, 12), 70000u32.to_be_bytes());
    assert_eq!(send(&mut r, "DB1,B17", DType::Uint16, Value::Int(7)).await, ok());
    assert_eq!(r.plc.bytes(1, 16), [0xAA, 7, 0xAA]);
    // 0xAA has the bits 1, 3, 5 and 7: one bit changes and its neighbours stay
    assert_eq!(send(&mut r, "M11.0", DType::Bool, Value::Bool(true)).await, ok());
    assert_eq!(send(&mut r, "M11.7", DType::Bool, Value::Bool(false)).await, ok());
    assert_eq!(r.plc.bytes(0, 10), [0xAA, 0x2B, 0xAA]);
    assert_eq!(send(&mut r, "DB1,W20.8", DType::Bool, Value::Bool(true)).await, ok());
    assert_eq!(r.plc.bytes(1, 20), [0xAB, 0xAA]);
    assert_eq!(r.proxy.frames(), [&[S7_SETUP][..], &[S7_WRITE; 7]].concat(), "one job per write, nothing else");
    assert!(r.driver.connected());
}

#[tokio::test]
async fn what_was_written_reads_back_as_the_same_value() {
    // the encoder and the reader's decoder agree, for both byte orders
    for byte_order_big in [true, false] {
        let mut r = rig(json!({"byte_order_big": byte_order_big})).await;
        for (addr, dtype, v) in [
            ("DB1,INT0", DType::Int16, Value::Int(-1234)),
            ("DB1,W2", DType::Uint16, Value::Int(54321)),
            ("DB1,DINT4", DType::Int32, Value::Int(-70000)),
            ("DB1,D8", DType::Uint32, Value::Int(4_000_000_000)),
            ("DB1,REAL12", DType::Float32, Value::Float(12.5)),
            ("DB1,B16", DType::Int16, Value::Int(-5)),
            ("DB1,B17", DType::Uint32, Value::Int(200)),
            ("DB1,X18.6", DType::Bool, Value::Bool(true)),
            ("DB1,W20.3", DType::Bool, Value::Bool(true)),
            ("DB1,D24.30", DType::Bool, Value::Bool(true)),
            ("MW100", DType::Int16, Value::Int(17)),
        ] {
            assert_eq!(send(&mut r, addr, dtype, v.clone()).await, ok(), "{addr}");
            assert_eq!(read_back(&mut r, addr, dtype).await, Some(v), "{addr} (byte_order_big {byte_order_big})");
        }
    }
}

#[tokio::test]
async fn a_refused_tag_puts_nothing_on_the_wire() {
    let mut r = rig(json!({})).await;
    for (addr, dtype, v) in [
        ("Q0.0", DType::Bool, Value::Bool(true)),
        ("DB1,INT0[4]", DType::Int16, Value::Int(1)),
        ("DB1,LINT0", DType::Int64, Value::Int(1)),
        ("DB1,INT0", DType::Int16, Value::Int(40000)),
        ("DB1,B0", DType::Uint16, Value::Int(300)),
    ] {
        assert!(matches!(send(&mut r, addr, dtype, v).await, WriteOutcome::NotSent { .. }), "{addr}");
    }
    r.driver.close().await;
    assert!(matches!(send(&mut r, "DB1,INT0", DType::Int16, Value::Int(1)).await, WriteOutcome::NotSent { .. }));
    assert_eq!(r.proxy.frames(), [S7_SETUP]);
}

#[tokio::test]
async fn an_answer_that_says_no_is_a_rejection_and_the_connection_stays() {
    let mut r = rig(json!({})).await;
    r.plc.set_bytes(1, 0, &[0, 11]);
    for (behaviour, text) in [
        (S7Behaviour::RejectWrites(0x03), "0x03 (accessing the object not allowed)"),
        (S7Behaviour::RejectWrites(0x05), "0x05 (address out of range)"),
        (S7Behaviour::RejectHeader(0x8104), "PUT/GET"),
        (S7Behaviour::RejectHeader(0x8500), "S7 protocol error"),
    ] {
        r.plc.set_behaviour(behaviour);
        let out = send(&mut r, "DB1,W0", DType::Uint16, Value::Int(5)).await;
        assert!(matches!(&out, WriteOutcome::Rejected { wire } if wire.contains(text)), "{out:?}");
        assert!(r.driver.connected(), "the CPU answered: the connection is fine");
    }
    r.plc.set_behaviour(S7Behaviour::Normal);
    r.plc.remove_db(9);
    let out = send(&mut r, "DB9,W0", DType::Uint16, Value::Int(5)).await;
    assert!(matches!(&out, WriteOutcome::Rejected { wire } if wire.contains("does not exist")), "{out:?}");
    assert_eq!(r.plc.bytes(1, 0), [0, 11]);
    assert_eq!(r.proxy.non_read_frames(), [S7_WRITE; 5], "one attempt each, never retried");
    assert_eq!(send(&mut r, "DB1,W0", DType::Uint16, Value::Int(5)).await, ok());
}

#[tokio::test]
async fn no_usable_answer_after_sending_is_unknown_not_retried_and_closes_the_connection() {
    for (behaviour, text, stored) in [
        (S7Behaviour::SwallowWriteReplies, "no reply within 400 ms", 5),
        (S7Behaviour::DiscardWrites, "no reply within 400 ms", 0),
        (S7Behaviour::DropOnWrite, "connection lost", 5),
        (S7Behaviour::WrongAnswer, "unusable reply", 5),
    ] {
        let mut r = rig(json!({})).await;
        r.plc.set_behaviour(behaviour);
        let out = send(&mut r, "DB1,W0", DType::Uint16, Value::Int(5)).await;
        assert!(matches!(&out, WriteOutcome::Unknown { reason } if reason.contains(text)), "{behaviour:?}: {out:?}");
        assert_eq!(r.plc.bytes(1, 0), [0, stored], "{behaviour:?}: the read-back is what tells");
        assert_eq!(r.proxy.non_read_frames(), [S7_WRITE], "{behaviour:?}: exactly one frame");
        assert!(!r.driver.connected(), "{behaviour:?}");
    }
}

#[tokio::test]
async fn a_plc_that_acknowledges_and_ignores_the_write_is_seen_only_by_the_read_back() {
    let mut r = rig(json!({})).await;
    r.plc.set_bytes(1, 0, &[0, 11]);
    r.plc.set_behaviour(S7Behaviour::AcknowledgeWithoutStoring);
    assert_eq!(send(&mut r, "DB1,W0", DType::Uint16, Value::Int(5)).await, ok());
    assert_eq!(read_back(&mut r, "DB1,W0", DType::Uint16).await, Some(Value::Int(11)));
}

#[tokio::test]
async fn polling_and_the_identity_send_no_write() {
    let mut r = rig(json!({})).await;
    read_back(&mut r, "DB1,W0", DType::Uint16).await;
    let identity = r.driver.identity().await;
    assert_eq!(identity["order_code"], "6ES7 511-1AK02-0AB0");
    assert_eq!(identity["module_type_name"], "CPU 1511-1");
    assert_eq!(r.proxy.non_read_frames(), Vec::<u8>::new());
}
