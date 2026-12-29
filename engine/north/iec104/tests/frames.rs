//! The IEC 104 server against raw frames: every octet sent and expected is a literal written from the standard's layouts
//! (nothing is encoded by the codec or the server), so a mistake in the server's encoder cannot cancel itself out.
//!
//! Covers data transfer control, the interrogations and their qualifiers, the refusal of every kind of command with a
//! negative confirmation, spontaneous changes with quality and CP56Time2a, the k window and the timers t1 to t3.

mod rig;

use std::time::Duration;

use opentag_core::time::Span;
use opentag_core::value::{Quality, Value};
use opentag_north::server::ServerReport;
use rig::*;

const ASDU_GI_CON: &str = "64 01 07 00 01 00 00 00 00 14";
const ASDU_GI_TERM: &str = "64 01 0A 00 01 00 00 00 00 14";
/// The station interrogation answer in address order: M_ME_NC_1 12.5 (1001), M_ME_NB_1 -40 (1002), M_SP_NA_1 on (2001),
/// M_DP_NA_1 off = state 1 (2002). Counters are not part of a station interrogation.
const GI_DATA: [&str; 4] = [
    "0D 01 14 00 01 00 E9 03 00 00 00 48 41 00",
    "0B 01 14 00 01 00 EA 03 00 D8 FF 00",
    "01 01 14 00 01 00 D1 07 00 01",
    "03 01 14 00 01 00 D2 07 00 01",
];

fn gi(send: u16, recv: u16, qoi: &str) -> Vec<u8> {
    i_frame(send, recv, &format!("64 01 06 00 01 00 00 00 00 {qoi}"))
}

#[tokio::test]
async fn data_transfer_control_and_test_frames() {
    let r = rig(|_| {}).await;
    let mut c = Raw::connect(r.port).await;
    c.send(&TESTFR_ACT).await;
    assert_eq!(c.frame().await, TESTFR_CON, "TESTFR is answered before STARTDT too");
    c.send(&STARTDT_ACT).await;
    assert_eq!(c.frame().await, STARTDT_CON);
    c.send(&TESTFR_ACT).await;
    assert_eq!(c.frame().await, TESTFR_CON);
    c.send(&STOPDT_ACT).await;
    assert_eq!(c.frame().await, STOPDT_CON);
    c.send(&STARTDT_ACT).await;
    assert_eq!(c.frame().await, STARTDT_CON, "data transfer can start again on the same connection");
    r.stop().await;
}

#[tokio::test]
async fn a_station_interrogation_is_confirmed_answered_in_address_order_and_terminated() {
    let r = rig(|_| {}).await;
    let mut c = Raw::started(r.port).await;
    c.send(&gi(0, 0, "14")).await;
    // the complete frames, as octets: start, length, N(S) = 0..5 shifted, N(R) = 1 shifted, the ASDU
    let expect = [
        "68 0E 00 00 02 00 64 01 07 00 01 00 00 00 00 14",
        "68 12 02 00 02 00 0D 01 14 00 01 00 E9 03 00 00 00 48 41 00",
        "68 10 04 00 02 00 0B 01 14 00 01 00 EA 03 00 D8 FF 00",
        "68 0E 06 00 02 00 01 01 14 00 01 00 D1 07 00 01",
        "68 0E 08 00 02 00 03 01 14 00 01 00 D2 07 00 01",
        "68 0E 0A 00 02 00 64 01 0A 00 01 00 00 00 00 14",
    ];
    for want in expect {
        assert_eq!(to_hex(&c.frame().await), want);
    }
    c.silence(Duration::from_millis(200)).await;
    r.stop().await;
}

#[tokio::test]
async fn a_group_interrogation_answers_its_group_with_its_cause() {
    let r = rig(|_| {}).await;
    let mut c = Raw::started(r.port).await;
    c.send(&gi(0, 0, "15")).await; // QOI 21 = group 1: Level and Pos
    let got: Vec<String> = c.asdus(4).await.iter().map(|a| to_hex(a)).collect();
    assert_eq!(
        got,
        [
            "64 01 07 00 01 00 00 00 00 15",
            "0D 01 15 00 01 00 E9 03 00 00 00 48 41 00",
            "03 01 15 00 01 00 D2 07 00 01",
            "64 01 0A 00 01 00 00 00 00 15",
        ]
    );
    // a group without points: confirmed and terminated
    c.send(&gi(1, 4, "24")).await; // QOI 36
    let got: Vec<String> = c.asdus(2).await.iter().map(|a| to_hex(a)).collect();
    assert_eq!(got, ["64 01 07 00 01 00 00 00 00 24", "64 01 0A 00 01 00 00 00 00 24"]);
    r.stop().await;
}

#[tokio::test]
async fn a_counter_interrogation_reads_counters_and_a_freeze_is_refused() {
    let r = rig(|_| {}).await;
    let mut c = Raw::started(r.port).await;
    let ci = |ns, nr, qcc: &str| i_frame(ns, nr, &format!("65 01 06 00 01 00 00 00 00 {qcc}"));
    c.send(&ci(0, 0, "05")).await;
    let got: Vec<String> = c.asdus(3).await.iter().map(|a| to_hex(a)).collect();
    assert_eq!(
        got,
        [
            "65 01 07 00 01 00 00 00 00 05",
            // M_IT_NA_1, cause 37, object 3001, 123456 = 0x0001E240, sequence 0 and no flags
            "0F 01 25 00 01 00 B9 0B 00 40 E2 01 00 00",
            "65 01 0A 00 01 00 00 00 00 05",
        ]
    );
    // counter group 2 (cause 39) holds the counter
    c.send(&ci(1, 3, "02")).await;
    assert_eq!(to_hex(&c.asdus(3).await[1]), "0F 01 27 00 01 00 B9 0B 00 40 E2 01 00 00");
    // FRZ = 1 (freeze, no reset), 2 (freeze and reset), 3 (reset): this server only reads
    for (n, qcc) in [(2u16, "45"), (3, "85"), (4, "C5")] {
        c.send(&ci(n, 6 + (n - 2), qcc)).await;
        let a = c.asdus(1).await.remove(0);
        assert_eq!(
            to_hex(&a),
            format!("65 01 47 00 01 00 00 00 00 {qcc}"),
            "negative confirmation, the qualifier as sent"
        );
    }
    r.stop().await;
}

#[tokio::test]
async fn a_read_command_answers_one_object_and_names_what_is_missing() {
    let r = rig(|_| {}).await;
    let mut c = Raw::started(r.port).await;
    c.send(&i_frame(0, 0, "66 01 05 00 01 00 D1 07 00")).await;
    assert_eq!(to_hex(&c.asdus(1).await[0]), "01 01 05 00 01 00 D1 07 00 01", "M_SP_NA_1 with cause 5");
    c.send(&i_frame(1, 1, "66 01 05 00 01 00 07 00 00")).await;
    assert_eq!(to_hex(&c.asdus(1).await[0]), "66 01 6F 00 01 00 07 00 00", "47, negative: no such object");
    c.send(&i_frame(2, 2, "66 01 05 00 02 00 D1 07 00")).await;
    assert_eq!(to_hex(&c.asdus(1).await[0]), "66 01 6E 00 02 00 D1 07 00", "46, negative: no such station");
    r.stop().await;
}

#[tokio::test]
async fn an_interrogation_of_an_unknown_station_or_with_a_bad_qualifier_is_refused() {
    let r = rig(|_| {}).await;
    let mut c = Raw::started(r.port).await;
    c.send(&i_frame(0, 0, "64 01 06 00 09 00 00 00 00 14")).await;
    assert_eq!(to_hex(&c.asdus(1).await[0]), "64 01 6E 00 09 00 00 00 00 14", "cause 46, P/N");
    c.send(&i_frame(1, 1, "64 01 06 00 01 00 00 00 00 25")).await; // QOI 37: not an interrogation group
    assert_eq!(to_hex(&c.asdus(1).await[0]), "64 01 47 00 01 00 00 00 00 25", "negative confirmation");
    c.send(&i_frame(2, 2, "64 01 08 00 01 00 00 00 00 14")).await; // deactivation
    assert_eq!(to_hex(&c.asdus(1).await[0]), "64 01 6D 00 01 00 00 00 00 14", "cause 45, P/N");
    // the global address interrogates every station: confirmed on 65535, data on 1
    c.send(&i_frame(3, 3, "64 01 06 00 FF FF 00 00 00 14")).await;
    let got: Vec<String> = c.asdus(6).await.iter().map(|a| to_hex(a)).collect();
    assert_eq!(got[0], "64 01 07 00 FF FF 00 00 00 14");
    assert_eq!(got[1], GI_DATA[0]);
    assert_eq!(got[5], "64 01 0A 00 FF FF 00 00 00 14");
    r.stop().await;
}

/// Every control-direction ASDU of IEC 60870-5-101/104 that carries something to do: the request, and the one answer.
fn commands() -> Vec<(&'static str, String, String)> {
    let t = T0_CP56;
    let mut v = Vec::new();
    // (name, body after the 6-octet header, whether it takes a time tag), type id in hex
    let list: [(&str, &str, &str, bool); 21] = [
        ("C_SC_NA_1 single command", "2D", "88 13 00 01", false),
        ("C_SC_NA_1 select", "2D", "88 13 00 81", false),
        ("C_DC_NA_1 double command", "2E", "89 13 00 02", false),
        ("C_RC_NA_1 regulating step", "2F", "8A 13 00 02", false),
        ("C_SE_NA_1 set point normalised", "30", "8B 13 00 00 40 00", false),
        ("C_SE_NB_1 set point scaled", "31", "8C 13 00 E8 03 00", false),
        ("C_SE_NC_1 set point float", "32", "8D 13 00 00 00 80 3F 00", false),
        ("C_BO_NA_1 bitstring", "33", "8E 13 00 01 00 00 00", false),
        ("C_SC_TA_1", "3A", "88 13 00 01", true),
        ("C_DC_TA_1", "3B", "89 13 00 02", true),
        ("C_RC_TA_1", "3C", "8A 13 00 02", true),
        ("C_SE_TA_1", "3D", "8B 13 00 00 40 00", true),
        ("C_SE_TB_1", "3E", "8C 13 00 E8 03 00", true),
        ("C_SE_TC_1", "3F", "8D 13 00 00 00 80 3F 00", true),
        ("C_BO_TA_1", "40", "8E 13 00 01 00 00 00", true),
        ("C_RP_NA_1 reset process", "69", "00 00 00 01", false),
        ("C_TS_NA_1 test command", "68", "00 00 00 AA 55", false),
        ("C_CD_NA_1 delay acquisition", "6A", "00 00 00 E8 03", false),
        ("P_ME_NC_1 parameter float", "70", "8F 13 00 00 00 80 3F 01", false),
        ("P_AC_NA_1 activation parameter", "71", "8F 13 00 01", false),
        ("F_SC_NA_1 select file", "7A", "00 00 00 01 00 00 00 00 00", false),
    ];
    for (name, ty, body, timed) in list {
        let tag = if timed { format!(" {t}") } else { String::new() };
        // the file transfer cause (13) is not an activation: 45, the others 7, both with P/N
        let (cause, answer) = if ty == "7A" { ("0D", "6D") } else { ("06", "47") };
        v.push((
            name,
            format!("{ty} 01 {cause} 00 01 00 {body}{tag}"),
            format!("{ty} 01 {answer} 00 01 00 {body}{tag}"),
        ));
    }
    // clock synchronisation: object 0 and a CP56Time2a, answered negatively and never applied
    v.push((
        "C_CS_NA_1 clock synchronisation",
        format!("67 01 06 00 01 00 00 00 00 {t}"),
        format!("67 01 47 00 01 00 00 00 00 {t}"),
    ));
    v
}

#[tokio::test]
async fn every_command_is_answered_with_a_negative_confirmation_and_changes_nothing() {
    let r = rig(|_| {}).await;
    let mut c = Raw::started(r.port).await;
    let version = r.store.version("SITE/PLC");
    let before = r.store.snapshot("SITE/PLC");
    let mut n = 0u16;
    for (name, request, answer) in commands() {
        c.send(&i_frame(n, n, &request)).await;
        let got = c.asdus(1).await.remove(0);
        assert_eq!(to_hex(&got), answer, "{name}");
        n += 1;
    }
    // a deactivation, any other cause, the test bit, an originator address, and another station: still negative, and the
    // answer carries the request's own header so that the master can match it
    let variants = [
        ("deactivation", "2D 01 08 00 01 00 88 13 00 01", "2D 01 49 00 01 00 88 13 00 01"),
        ("cause 5", "2D 01 05 00 01 00 88 13 00 01", "2D 01 6D 00 01 00 88 13 00 01"),
        ("test bit", "2D 01 86 00 01 00 88 13 00 01", "2D 01 C7 00 01 00 88 13 00 01"),
        ("originator", "2D 01 06 05 01 00 88 13 00 01", "2D 01 47 05 01 00 88 13 00 01"),
        ("unknown station", "2D 01 06 00 09 00 88 13 00 01", "2D 01 47 00 09 00 88 13 00 01"),
        ("global address", "2D 01 06 00 FF FF 88 13 00 01", "2D 01 47 00 FF FF 88 13 00 01"),
        ("an object of the map", "2D 01 06 00 01 00 D1 07 00 00", "2D 01 47 00 01 00 D1 07 00 00"),
        ("unknown type 200", "C8 01 06 00 01 00 00 00 00 00", "C8 01 6C 00 01 00 00 00 00 00"),
        (
            "a monitor type sent by the master",
            "0D 01 06 00 01 00 E9 03 00 00 00 80 3F 00",
            "0D 01 6C 00 01 00 E9 03 00 00 00 80 3F 00",
        ),
        ("M_EI_NA_1 from the master", "46 01 04 00 01 00 00 00 00 00", "46 01 6C 00 01 00 00 00 00 00"),
    ];
    for (name, request, answer) in variants {
        c.send(&i_frame(n, n, request)).await;
        let got = c.asdus(1).await.remove(0);
        assert_eq!(to_hex(&got), answer, "{name}");
        n += 1;
    }
    // nothing else was sent, and the tag store was not touched (no write reaches it: the crate only has a reader)
    c.silence(Duration::from_millis(200)).await;
    assert_eq!(r.store.version("SITE/PLC"), version, "the store's version did not move");
    let after = r.store.snapshot("SITE/PLC");
    for (tag, v) in before.iter() {
        assert!(after.get(tag).unwrap().same_reading(v), "{tag}");
    }
    // the value still reads as before
    c.send(&gi(n, n, "14")).await;
    let got = c.asdus(6).await;
    assert_eq!(to_hex(&got[1]), GI_DATA[0]);
    let counters = &r.status.counters;
    use std::sync::atomic::Ordering::Relaxed;
    assert_eq!(counters.commands_refused.load(Relaxed), commands().len() as u64 + 7, "every command was counted");
    assert_eq!(counters.unknown_types.load(Relaxed), 3);
    r.stop().await;
}

#[tokio::test]
async fn an_i_frame_before_startdt_or_out_of_sequence_closes_the_connection() {
    let r = rig(|_| {}).await;
    let mut c = Raw::connect(r.port).await;
    c.send(&gi(0, 0, "14")).await;
    assert!(c.closed().await, "an I frame while data transfer is stopped");
    let mut c = Raw::started(r.port).await;
    c.send(&gi(5, 0, "14")).await; // N(S) 5, but 0 is next
    assert!(c.closed().await, "a send sequence number that is not the next");
    let mut c = Raw::started(r.port).await;
    c.send(&s_frame(3)).await; // acknowledges three frames that were never sent
    assert!(c.closed().await, "an acknowledgement of a frame never sent");
    let mut c = Raw::started(r.port).await;
    c.send(&[0x69, 4, 7, 0, 0, 0]).await; // not a start octet
    assert!(c.closed().await, "a framing error");
    // the server is still there
    let mut c = Raw::started(r.port).await;
    c.send(&gi(0, 0, "14")).await;
    assert_eq!(c.asdus(6).await.len(), 6);
    r.stop().await;
}

fn f32_hex(v: f32) -> String {
    to_hex(&v.to_le_bytes())
}

#[tokio::test]
async fn spontaneous_changes_carry_quality_and_cp56_time_and_respect_the_deadband() {
    let r = rig(|_| {}).await;
    let mut c = Raw::started(r.port).await;
    // the first value of a point is sent: M_ME_TF_1, cause 3, the source time, no flags (13.0 = 0x41500000)
    r.set_at("Level", Value::Float(13.0), t0());
    assert_eq!(to_hex(&c.asdus(1).await[0]), format!("24 01 03 00 01 00 E9 03 00 00 00 50 41 00 {T0_CP56}"));
    // inside the deadband of 0.5 since the value sent: nothing
    let t1 = t0() + Span::from_secs(60);
    r.set_at("Level", Value::Float(13.3), t1);
    c.silence(Duration::from_millis(200)).await;
    // beyond it: the new value with its own source time (12:31:01.500)
    r.set_at("Level", Value::Float(13.6), t1);
    let a = c.asdus(1).await.remove(0);
    assert_eq!(to_hex(&a), format!("24 01 03 00 01 00 E9 03 00 {} 00 DC 05 1F 0C 2F 06 1A", f32_hex(13.6)));
    // a value that is the same again, with a newer time: no message
    r.set_at("Level", Value::Float(13.6), t1 + Span::from_secs(5));
    c.silence(Duration::from_millis(200)).await;
    // a single point changes: M_SP_TB_1 with its time
    r.set_at("Run", Value::Bool(false), t0());
    assert_eq!(to_hex(&c.asdus(1).await[0]), format!("1E 01 03 00 01 00 D1 07 00 00 {T0_CP56}"), "off, no flags");
    r.set_at("Run", Value::Bool(false), t1);
    c.silence(Duration::from_millis(200)).await;
    // a double point: M_DP_TB_1, on is state 2
    r.set_at("Pos", Value::Bool(true), t0());
    assert_eq!(to_hex(&c.asdus(1).await[0]), format!("1F 01 03 00 01 00 D2 07 00 02 {T0_CP56}"));
    // a scaled value: M_ME_TE_1
    r.set_at("Temp", Value::Int(250), t0());
    assert_eq!(to_hex(&c.asdus(1).await[0]), format!("23 01 03 00 01 00 EA 03 00 FA 00 00 {T0_CP56}"));
    // the quality of the tag: bad_comm is IV and NT with the last value, stale is NT, bad_config IV, good again clears them
    let level = f32_hex(13.6);
    r.set_quality("Level", Quality::BadComm);
    let a = to_hex(&c.asdus(1).await[0]);
    assert!(a.starts_with(&format!("24 01 03 00 01 00 E9 03 00 {level} C0 ")), "IV and NT, the last value: {a}");
    r.set_quality("Level", Quality::Stale);
    let a = to_hex(&c.asdus(1).await[0]);
    assert!(a.starts_with(&format!("24 01 03 00 01 00 E9 03 00 {level} 40 ")), "NT: {a}");
    r.set_quality("Level", Quality::BadConfig);
    let a = to_hex(&c.asdus(1).await[0]);
    assert!(a.starts_with(&format!("24 01 03 00 01 00 E9 03 00 {level} 80 ")), "IV: {a}");
    r.set_at("Level", Value::Float(13.6), t1);
    let a = to_hex(&c.asdus(1).await[0]);
    assert!(a.starts_with(&format!("24 01 03 00 01 00 E9 03 00 {level} 00 ")), "good again: {a}");
    // a counter is read on a counter interrogation, not sent at every increment
    r.set("Count", Value::Int(123_460));
    c.silence(Duration::from_millis(200)).await;
    r.stop().await;
}

#[tokio::test]
async fn changes_that_come_together_share_an_asdu_by_type() {
    let r = rig(|c| {
        c.map.push(opentag_core::config::iec104_server::Iec104MapEntry {
            tag: "SITE.PLC.Alarm".into(),
            ca: None,
            ioa: 2000,
            kind: opentag_core::config::iec104_server::Iec104Type::SinglePoint,
            group: None,
            deadband: 0.0,
        })
    })
    .await;
    let mut c = Raw::started(r.port).await;
    // two single points in one write: one ASDU of two objects, each with its own time
    let tv = |v| opentag_core::value::TagValue::good(Value::Bool(v), t0());
    assert!(r.writer.update([("Run", &tv(false)), ("Alarm", &tv(true))]));
    assert_eq!(to_hex(&c.asdus(1).await[0]), format!("1E 02 03 00 01 00 D1 07 00 00 {T0_CP56} D0 07 00 01 {T0_CP56}"));
    // and in a station interrogation they share M_SP_NA_1
    c.send(&gi(0, 1, "14")).await;
    let got: Vec<String> = c.asdus(6).await.iter().map(|a| to_hex(a)).collect();
    assert_eq!(got[3], "01 02 14 00 01 00 D0 07 00 01 D1 07 00 00");
    r.stop().await;
}

#[tokio::test]
async fn no_data_is_sent_while_transfer_is_stopped() {
    let r = rig(|_| {}).await;
    let mut c = Raw::connect(r.port).await;
    r.set_at("Level", Value::Float(15.0), t0());
    c.silence(Duration::from_millis(200)).await;
    c.send(&STARTDT_ACT).await;
    assert_eq!(c.frame().await, STARTDT_CON);
    // the change before STARTDT is not replayed: the master interrogates
    c.silence(Duration::from_millis(200)).await;
    r.set_at("Level", Value::Float(16.0), t0());
    assert_eq!(c.asdus(1).await.len(), 1);
    c.send(&STOPDT_ACT).await;
    assert_eq!(c.next().await, Frame::U(0x23));
    r.set_at("Level", Value::Float(17.0), t0());
    c.silence(Duration::from_millis(200)).await;
    c.send(&STARTDT_ACT).await;
    assert_eq!(c.next().await, Frame::U(0x0B));
    c.silence(Duration::from_millis(200)).await;
    r.stop().await;
}

#[tokio::test]
async fn the_k_window_holds_back_frames_until_the_master_acknowledges() {
    let r = rig(|c| {
        c.k = 2;
        c.w = 2;
    })
    .await;
    let mut c = Raw::started(r.port).await;
    c.send(&gi(0, 0, "14")).await;
    // six I frames are due; two go out
    assert_eq!(c.next_i().await.0, 0);
    assert_eq!(c.next_i().await.0, 1);
    c.silence(Duration::from_millis(300)).await;
    c.send(&s_frame(1)).await; // one acknowledged: room for one more
    assert_eq!(c.next_i().await.0, 2);
    c.silence(Duration::from_millis(200)).await;
    c.send(&s_frame(3)).await; // all three: room for two
    assert_eq!(c.next_i().await.0, 3);
    assert_eq!(c.next_i().await.0, 4);
    c.silence(Duration::from_millis(200)).await;
    c.send(&s_frame(5)).await;
    assert_eq!(c.next_i().await.0, 5);
    r.stop().await;
}

#[tokio::test]
async fn the_window_reopens_in_step() {
    let r = rig(|c| {
        c.k = 2;
        c.w = 1;
    })
    .await;
    let mut c = Raw::started(r.port).await;
    c.send(&gi(0, 0, "14")).await;
    let mut got = Vec::new();
    let mut acked = 0u16;
    while got.len() < 6 {
        let (send, asdu) = c.next_i().await;
        assert_eq!(send as usize, got.len());
        got.push(to_hex(&asdu));
        // acknowledge every second frame
        if got.len() % 2 == 0 {
            acked = got.len() as u16;
            c.send(&s_frame(acked)).await;
        }
    }
    assert_eq!(got[0], ASDU_GI_CON);
    assert_eq!(got[5], ASDU_GI_TERM);
    assert_eq!(acked, 6);
    r.stop().await;
}

#[tokio::test]
async fn t3_sends_a_test_frame_and_t1_closes_a_connection_that_does_not_answer() {
    let r = rig(|c| {
        c.t3_s = 0.2;
        c.t1_s = 0.4;
        c.t2_s = 0.1;
    })
    .await;
    let mut c = Raw::started(r.port).await;
    // idle for t3: TESTFR act from the server; answer it, and the connection lives on
    let f = c.frame().await;
    assert_eq!(f, TESTFR_ACT);
    c.send(&TESTFR_CON).await;
    assert_eq!(c.frame().await, TESTFR_ACT, "and again after another t3");
    // not answered within t1: closed
    assert!(c.closed().await);
    r.stop().await;
}

#[tokio::test]
async fn an_unacknowledged_i_frame_closes_the_connection_after_t1() {
    let r = rig(|c| {
        c.t3_s = 60.0;
        c.t1_s = 0.4;
        c.t2_s = 0.1;
    })
    .await;
    let mut c = Raw::started(r.port).await;
    c.send(&gi(0, 0, "14")).await;
    assert_eq!(c.asdus(6).await.len(), 6);
    // we never acknowledge: t1 after the first frame the server closes
    assert!(c.closed().await);
    r.stop().await;
}

#[tokio::test]
async fn t2_acknowledges_a_request_that_has_no_answer() {
    let r = rig(|c| {
        c.t3_s = 60.0;
        c.t1_s = 5.0;
        c.t2_s = 0.1;
    })
    .await;
    let mut c = Raw::started(r.port).await;
    // an interrogation too short to be one: no answer, so t2 sends an S frame
    c.send(&i_frame(0, 0, "64 01 06 00 01 00")).await;
    let t = std::time::Instant::now();
    assert_eq!(c.next().await, Frame::S { recv: 1 });
    assert!(t.elapsed() >= Duration::from_millis(90), "after t2, not at once: {:?}", t.elapsed());
    r.stop().await;
}

#[tokio::test]
async fn w_received_frames_are_acknowledged_with_an_s_frame() {
    let r = rig(|c| {
        c.w = 2;
        c.t2_s = 10.0;
    })
    .await;
    let mut c = Raw::started(r.port).await;
    c.send(&i_frame(0, 0, "64 01 06 00 01 00")).await; // no answer
    c.silence(Duration::from_millis(200)).await;
    c.send(&i_frame(1, 0, "64 01 06 00 01 00")).await;
    assert_eq!(c.next().await, Frame::S { recv: 2 });
    r.stop().await;
}

#[tokio::test]
async fn the_cyclic_and_background_data_arrive_with_their_causes() {
    let r = rig(|c| {
        c.periodic_s = 1;
        c.background_s = 1;
    })
    .await;
    let mut c = Raw::started(r.port).await;
    let mut seen = std::collections::BTreeSet::new();
    let until = std::time::Instant::now() + Duration::from_secs(4);
    while std::time::Instant::now() < until && !(seen.contains(&1) && seen.contains(&2)) {
        if let Some(f) = c.try_frame(Duration::from_millis(300)).await {
            if let Frame::I { asdu, .. } = parse(&f) {
                seen.insert(asdu[2] & 0x3F);
                if asdu[2] & 0x3F == 1 {
                    // cyclic: the measurands only (floats and scaled), no time tag
                    assert!(matches!(asdu[0], 0x0D | 0x0B), "{}", to_hex(&asdu));
                }
                if asdu[2] & 0x3F == 2 {
                    assert!(![0x0F].contains(&asdu[0]), "no counter in the background scan");
                }
            }
        }
    }
    assert!(seen.contains(&1), "cause 1 (periodic): {seen:?}");
    assert!(seen.contains(&2), "cause 2 (background): {seen:?}");
    r.stop().await;
}

#[tokio::test]
async fn stopping_the_server_closes_the_clients() {
    let r = rig(|_| {}).await;
    let mut c = Raw::started(r.port).await;
    r.stop().await;
    assert!(c.closed().await);
}

#[tokio::test]
async fn the_connection_limit_and_the_allow_list() {
    let r = rig(|c| c.max_connections = 1).await;
    let _first = Raw::started(r.port).await;
    let mut second = Raw::connect(r.port).await;
    second.try_send(&STARTDT_ACT).await;
    assert!(second.closed().await, "the second connection is closed at once");
    assert!(r.status.core().connections_turned_away() >= 1);
    r.stop().await;
    // 127.0.0.1 is not on the list: refused
    let r = rig(|c| c.allowed_clients = vec!["10.9.9.9".into()]).await;
    let mut c = Raw::connect(r.port).await;
    c.try_send(&STARTDT_ACT).await;
    assert!(c.closed().await);
    r.stop().await;
    let r = rig(|c| c.allowed_clients = vec!["127.0.0.1".into()]).await;
    let _c = Raw::started(r.port).await;
    r.stop().await;
}
