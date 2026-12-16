//! The MELSEC MC writer (RFC 0002 phase 3, D-592): the request built for each tag type, what goes on the wire, the
//! refusals, and the outcomes (rejected, no answer, a lost connection, an answer that was not true). The testkit's
//! `McSim` is a small PLC that parses the 3E frames itself; a counting proxy in front of it parses them too, so "one
//! write command" and "none" are measured on the wire. Built and run only with `--features writes`. Loopback only: no
//! real PLC is involved.
#![cfg(feature = "writes")]

use opencap_core::config::{DType, Device, Tag};
use opencap_core::driver::Driver;
use opencap_core::value::Value;
use opencap_core::writes::{WriteFrame, WriteOutcome};
use opencap_driver_melsec_mc::frame::check_read_only;
use opencap_driver_melsec_mc::write::{address_refusal, build_frame, check_write_frame, plan_write, McWrite};
use opencap_driver_melsec_mc::{McParams, MelsecMcDriver};
use opencap_testkit::proxy::{MC_OTHER, MC_WRITE};
use opencap_testkit::{CountingProxy, McBehaviour, McSim};
use serde_json::json;

const D: u8 = 0xA8;
const M: u8 = 0x90;
const B: u8 = 0xA0;

fn params(v: serde_json::Value) -> McParams {
    McParams::from_map(v.as_object().unwrap()).unwrap()
}

fn device(port: u16, extra: serde_json::Value) -> Device {
    let mut d = Device::new("S/PLC", "S", "PLC", "melsec_mc", "127.0.0.1", i64::from(port), vec![]);
    d.timeout_ms = 400;
    d.params = extra.as_object().unwrap().clone();
    d
}

struct Rig {
    plc: McSim,
    proxy: CountingProxy,
    driver: MelsecMcDriver,
    device: Device,
}

async fn rig(extra: serde_json::Value) -> Rig {
    let plc = McSim::start().await.unwrap();
    let proxy = CountingProxy::start_mc(plc.addr()).await.unwrap();
    let device = device(proxy.addr().port(), extra);
    let mut driver = MelsecMcDriver::new(&device).unwrap();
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

#[test]
fn the_request_bytes_follow_the_layout_of_the_reference() {
    // the layout of the batch read (the reference's example D100, 5 points) with the write command and the data after it
    let p = McParams::default();
    let w = plan_write("D100", DType::Uint16, &Value::Int(0x1234), &p).unwrap();
    assert_eq!(w, McWrite::Words { code: 0xA8, head: 100, words: vec![0x1234] });
    assert_eq!(
        build_frame(&p, 0x0010, &w),
        [
            0x50, 0x00, 0x00, 0xFF, 0xFF, 0x03, 0x00, 0x0E, 0x00, 0x10, 0x00, 0x01, 0x14, 0x00, 0x00, 0x64, 0x00, 0x00,
            0xA8, 0x01, 0x00, 0x34, 0x12
        ]
    );
    // a bit: subcommand 0001, one point, one nibble (the first point in the high nibble)
    let w = plan_write("M10", DType::Bool, &Value::Bool(true), &p).unwrap();
    assert_eq!(w, McWrite::Bit { code: 0x90, number: 10, on: true });
    assert_eq!(
        build_frame(&p, 0x0010, &w),
        [
            0x50, 0x00, 0x00, 0xFF, 0xFF, 0x03, 0x00, 0x0D, 0x00, 0x10, 0x00, 0x01, 0x14, 0x01, 0x00, 0x0A, 0x00, 0x00,
            0x90, 0x01, 0x00, 0x10
        ]
    );
    // iQ-R: four-byte numbers, two-byte codes, subcommands 0002 and 0003
    let q = params(json!({"plc_type": "iQ-R"}));
    let f = build_frame(&q, 4, &plan_write("D100", DType::Int16, &Value::Int(-1), &q).unwrap());
    assert_eq!(&f[11..15], &[0x01, 0x14, 0x02, 0x00]);
    assert_eq!(&f[15..], &[0x64, 0, 0, 0, 0xA8, 0, 0x01, 0, 0xFF, 0xFF]);
    let f = build_frame(&q, 4, &plan_write("M10", DType::Bool, &Value::Bool(false), &q).unwrap());
    assert_eq!(&f[11..15], &[0x01, 0x14, 0x03, 0x00]);
    assert_eq!(f.last(), Some(&0x00));
    for frame in [build_frame(&p, 4, &w), f] {
        assert_eq!(usize::from(u16::from_le_bytes([frame[7], frame[8]])), frame.len() - 9, "the length field");
        assert_eq!(check_write_frame(&frame), None);
        // the door of the read path refuses the same frame
        assert!(check_read_only(&frame).is_some());
    }
}

#[test]
fn values_are_encoded_in_the_tags_word_order() {
    let low_first = McParams::default();
    let high_first = params(json!({"first_word_low": false}));
    let words = |a: &str, d: DType, v: Value, p: &McParams| match plan_write(a, d, &v, p).unwrap() {
        McWrite::Words { words, .. } => words,
        other => panic!("{other:?}"),
    };
    assert_eq!(words("D0", DType::Int16, Value::Int(-2), &low_first), [0xFFFE]);
    assert_eq!(words("D0", DType::Uint32, Value::Int(0x0001_0002), &low_first), [0x0002, 0x0001]);
    assert_eq!(words("D0", DType::Uint32, Value::Int(0x0001_0002), &high_first), [0x0001, 0x0002]);
    assert_eq!(words("D0", DType::Int32, Value::Int(-1), &low_first), [0xFFFF, 0xFFFF]);
    // 12.5 is 0x41480000: the reader decodes [0x0000, 0x4148] (low word first) as 12.5
    assert_eq!(words("D2", DType::Float32, Value::Float(12.5), &low_first), [0x0000, 0x4148]);
    assert_eq!(words("D2", DType::Float32, Value::Float(12.5), &high_first), [0x4148, 0x0000]);
}

#[test]
fn what_cannot_be_written_is_refused_before_the_socket() {
    let p = McParams::default();
    for (addr, dtype, why) in [
        ("X10", DType::Bool, "read-only"),
        ("Y10", DType::Bool, "read-only"),
        ("SM10", DType::Bool, "read-only"),
        ("TS5", DType::Bool, "read-only"),
        ("SD100", DType::Uint16, "read-only"),
        ("TN5", DType::Uint16, "read-only"),
        ("D100.5", DType::Bool, "bit inside a word"),
        ("D100[4]", DType::Uint16, "array"),
        ("DSH100.020", DType::String, "string"),
        ("M16", DType::Uint16, "one point at a time"),
        ("D100", DType::Int64, "not writable"),
        ("D100", DType::Float64, "not writable"),
        ("D100", DType::Bcd16, "not writable"),
        ("D100", DType::Bool, ""),
        ("D100", DType::Int8, ""),
        ("nonsense", DType::Uint16, ""),
    ] {
        let r = address_refusal(addr, dtype);
        assert!(r.as_deref().is_some_and(|m| m.contains(why)), "{addr}: {r:?}");
        assert!(plan_write(addr, dtype, &Value::Int(1), &p).is_err(), "{addr}");
    }
    // the ones that are written
    for (addr, dtype) in [
        ("D100", DType::Int16),
        ("W1F", DType::Uint16),
        ("R5", DType::Int32),
        ("ZR100", DType::Float32),
        ("M5", DType::Bool),
        ("L5", DType::Bool),
        ("B1F", DType::Bool),
    ] {
        assert_eq!(address_refusal(addr, dtype), None, "{addr}");
    }
    // a value that does not fit is refused too (the pipeline checks first; this is the second line)
    assert!(plan_write("D100", DType::Int16, &Value::Int(40000), &p).is_err());
    assert!(plan_write("D100", DType::Uint16, &Value::Int(-1), &p).is_err());
    assert!(plan_write("D100", DType::Uint16, &Value::Float(1.5), &p).is_err());
    assert!(plan_write("D100", DType::Uint32, &Value::Int(-1), &p).is_err());
    assert!(plan_write("D100", DType::Float32, &Value::Float(1e300), &p).is_err());
    assert!(plan_write("D100", DType::Float32, &Value::Float(f64::NAN), &p).is_err());
    assert!(plan_write("M5", DType::Bool, &Value::Int(1), &p).is_err());
}

#[test]
fn the_write_door_lets_through_one_command_and_nothing_else() {
    let p = McParams::default();
    let good = build_frame(&p, 4, &plan_write("D100", DType::Uint16, &Value::Int(1), &p).unwrap());
    assert_eq!(check_write_frame(&good), None);
    let with = |at: usize, bytes: &[u8]| {
        let mut f = good.clone();
        f[at..at + bytes.len()].copy_from_slice(bytes);
        f
    };
    // every command the driver does not send: reads, other writes, remote RUN/STOP/RESET, clear error, memory writes
    for cmd in [
        0x0401u16, 0x0101, 0x1402, 0x1403, 0x1406, 0x1001, 0x1002, 0x1003, 0x1005, 0x1006, 0x1630, 0x1631, 0x1617,
        0x0000,
    ] {
        let f = with(11, &cmd.to_le_bytes());
        assert!(check_write_frame(&f).is_some(), "{cmd:#06x}");
    }
    // a subcommand that is not one of the four
    for sub in [0x0004u16, 0x0010, 0x0080] {
        assert!(check_write_frame(&with(13, &sub.to_le_bytes())).is_some(), "{sub:#06x}");
    }
    // three points where one or two words are written, a wrong length field, not a 3E frame, too short
    assert!(check_write_frame(&with(19, &3u16.to_le_bytes())).is_some());
    assert!(check_write_frame(&with(7, &99u16.to_le_bytes())).is_some());
    assert!(check_write_frame(b"5000").is_some());
    assert!(check_write_frame(&good[..16]).is_some());
    // a bit write names one point and one nibble
    let bit = build_frame(&p, 4, &plan_write("M10", DType::Bool, &Value::Bool(true), &p).unwrap());
    let mut two = bit.clone();
    two[19..21].copy_from_slice(&2u16.to_le_bytes());
    assert!(check_write_frame(&two).is_some());
}

#[tokio::test]
async fn each_tag_type_lands_in_the_plc_with_exactly_one_write_command() {
    let mut r = rig(json!({})).await;
    assert!(matches!(send(&mut r, "D100", DType::Int16, Value::Int(-2)).await, WriteOutcome::Written { .. }));
    assert_eq!(r.plc.word(D, 100), 0xFFFE);
    let out = send(&mut r, "D110", DType::Uint16, Value::Int(65535)).await;
    assert_eq!(out, WriteOutcome::Written { wire: "MC 1401 ok".into() });
    assert_eq!(r.plc.word(D, 110), 0xFFFF);
    send(&mut r, "D120", DType::Uint32, Value::Int(0x0001_0002)).await;
    // first_word_low is the default: the low word at the lower device number
    assert_eq!((r.plc.word(D, 120), r.plc.word(D, 121)), (0x0002, 0x0001));
    send(&mut r, "D130", DType::Float32, Value::Float(1.5)).await;
    assert_eq!((r.plc.word(D, 130), r.plc.word(D, 131)), (0x0000, 0x3FC0));
    send(&mut r, "M10", DType::Bool, Value::Bool(true)).await;
    assert!(r.plc.bit(M, 10) && !r.plc.bit(M, 9) && !r.plc.bit(M, 11), "one bit and no other");
    send(&mut r, "B1F", DType::Bool, Value::Bool(true)).await;
    assert!(r.plc.bit(B, 0x1F));
    send(&mut r, "M10", DType::Bool, Value::Bool(false)).await;
    assert!(!r.plc.bit(M, 10));
    assert_eq!(r.proxy.frames(), [MC_WRITE; 7], "one command per write, nothing else");
    assert_eq!(
        r.proxy.mc_commands(),
        [(0x1401, 0), (0x1401, 0), (0x1401, 0), (0x1401, 0), (0x1401, 1), (0x1401, 1), (0x1401, 1)]
    );
    assert!(r.driver.connected());
}

#[tokio::test]
async fn what_was_written_reads_back_as_the_same_value() {
    // the encoder and the reader's decoder agree, for both word orders, and a bit reads back through its word
    for first_word_low in [true, false] {
        let mut r = rig(json!({"first_word_low": first_word_low})).await;
        for (addr, dtype, v) in [
            ("D100", DType::Int16, Value::Int(-1234)),
            ("D101", DType::Uint16, Value::Int(54321)),
            ("D102", DType::Int32, Value::Int(-70000)),
            ("D104", DType::Uint32, Value::Int(4_000_000_000)),
            ("D106", DType::Float32, Value::Float(12.5)),
            ("M10", DType::Bool, Value::Bool(true)),
        ] {
            assert!(matches!(send(&mut r, addr, dtype, v.clone()).await, WriteOutcome::Written { .. }), "{addr}");
            assert_eq!(read_back(&mut r, addr, dtype).await, Some(v), "{addr} (first_word_low {first_word_low})");
        }
    }
}

#[tokio::test]
async fn iqr_uses_the_four_byte_forms() {
    let mut r = rig(json!({"plc_type": "iQ-R"})).await;
    send(&mut r, "D100", DType::Int16, Value::Int(7)).await;
    send(&mut r, "M10", DType::Bool, Value::Bool(true)).await;
    assert_eq!(r.proxy.mc_commands(), [(0x1401, 2), (0x1401, 3)]);
    assert_eq!(r.plc.word(D, 100), 7);
    assert!(r.plc.bit(M, 10));
}

#[tokio::test]
async fn a_refused_tag_puts_nothing_on_the_wire() {
    let mut r = rig(json!({})).await;
    for (addr, dtype, v) in [
        ("X10", DType::Bool, Value::Bool(true)),
        ("D100.5", DType::Bool, Value::Bool(true)),
        ("D100[4]", DType::Uint16, Value::Int(1)),
        ("M16", DType::Uint16, Value::Int(1)),
        ("D100", DType::Int64, Value::Int(1)),
        ("D100", DType::Int16, Value::Int(40000)),
        ("SD100", DType::Uint16, Value::Int(1)),
    ] {
        assert!(matches!(send(&mut r, addr, dtype, v).await, WriteOutcome::NotSent { .. }), "{addr}");
    }
    assert!(r.proxy.frames().is_empty(), "{:?}", r.proxy.frames());
    // not connected: nothing sent either
    r.driver.close().await;
    assert!(matches!(send(&mut r, "D100", DType::Int16, Value::Int(1)).await, WriteOutcome::NotSent { .. }));
    assert!(r.proxy.frames().is_empty());
}

#[tokio::test]
async fn an_end_code_is_a_rejection_the_plc_keeps_its_value_and_the_socket_stays() {
    let mut r = rig(json!({})).await;
    r.plc.set_word(D, 100, 11);
    r.plc.set_behaviour(McBehaviour::RejectWrites(0xC05C));
    let out = send(&mut r, "D100", DType::Uint16, Value::Int(5)).await;
    assert!(matches!(&out, WriteOutcome::Rejected { wire } if wire.contains("0xC05C")), "{out:?}");
    assert_eq!(r.plc.word(D, 100), 11);
    assert_eq!(r.proxy.frames(), [MC_WRITE], "one attempt, never retried");
    assert!(r.driver.connected(), "an end code is an answer: the socket is fine");
    r.plc.set_behaviour(McBehaviour::Normal);
    assert!(matches!(send(&mut r, "D100", DType::Uint16, Value::Int(5)).await, WriteOutcome::Written { .. }));
    assert_eq!(r.plc.word(D, 100), 5);
}

#[tokio::test]
async fn no_answer_after_sending_is_unknown_not_retried_and_closes_the_socket() {
    let mut r = rig(json!({})).await;
    r.plc.set_behaviour(McBehaviour::SwallowWriteReplies);
    let out = send(&mut r, "D100", DType::Uint16, Value::Int(5)).await;
    assert!(matches!(&out, WriteOutcome::Unknown { reason } if reason.contains("no reply")), "{out:?}");
    assert_eq!(r.plc.word(D, 100), 5, "the PLC did take it: the read-back is what tells");
    assert_eq!(r.proxy.frames(), [MC_WRITE], "exactly one frame");
    assert!(!r.driver.connected(), "3E replies carry no sequence number: the socket is closed");

    // a PLC that neither stores nor answers: unknown as well, and the value is untouched
    let mut r = rig(json!({})).await;
    r.plc.set_behaviour(McBehaviour::DiscardWrites);
    let out = send(&mut r, "D100", DType::Uint16, Value::Int(5)).await;
    assert!(matches!(out, WriteOutcome::Unknown { .. }), "{out:?}");
    assert_eq!(r.plc.word(D, 100), 0);
    assert_eq!(r.proxy.frames(), [MC_WRITE]);
}

#[tokio::test]
async fn a_connection_lost_after_sending_is_unknown() {
    let mut r = rig(json!({})).await;
    r.plc.set_behaviour(McBehaviour::DropOnWrite);
    let out = send(&mut r, "M10", DType::Bool, Value::Bool(true)).await;
    assert!(matches!(out, WriteOutcome::Unknown { .. }), "{out:?}");
    assert_eq!(r.proxy.frames(), [MC_WRITE]);
    assert!(!r.driver.connected());
}

#[tokio::test]
async fn a_plc_that_acknowledges_and_ignores_the_write_is_seen_only_by_the_read_back() {
    // the driver can only report what the wire said: the pipeline's read-back is what finds the lie
    let mut r = rig(json!({})).await;
    r.plc.set_word(D, 100, 11);
    r.plc.set_behaviour(McBehaviour::AcknowledgeWithoutStoring);
    let out = send(&mut r, "D100", DType::Uint16, Value::Int(5)).await;
    assert_eq!(out, WriteOutcome::Written { wire: "MC 1401 ok".into() });
    assert_eq!(r.plc.word(D, 100), 11);
    assert_eq!(read_back(&mut r, "D100", DType::Uint16).await, Some(Value::Int(11)), "a read shows the PLC's value");
}

#[tokio::test]
async fn polling_alone_sends_no_write_and_the_identity_reads_the_cpu() {
    let mut r = rig(json!({})).await;
    read_back(&mut r, "D100", DType::Uint16).await;
    let ident = r.driver.identity().await;
    assert_eq!(ident["cpu_type"], "Q03UDVCPU");
    assert!(r.proxy.frames().iter().all(|c| *c != MC_WRITE && *c != MC_OTHER), "{:?}", r.proxy.frames());
    assert_eq!(r.proxy.non_read_frames(), Vec::<u8>::new());
}

#[test]
fn the_refusal_the_pipeline_asks_for_comes_from_the_driver() {
    let d = device(1, json!({}));
    let mut drv = MelsecMcDriver::new(&d).unwrap();
    let w = drv.as_writer().unwrap();
    assert!(w.refusal(&Tag::new("A", "D100", DType::Uint16)).is_none());
    assert!(w.refusal(&Tag::new("B", "X10", DType::Bool)).is_some());
    assert!(w.refusal(&Tag::new("C", "D100.2", DType::Bool)).is_some());
    assert!(w.refusal(&Tag::new("D", "M10", DType::Bool)).is_none());
}
