//! The replay of the outbox (D-641, D-642) against the testkit's fake broker: births first, rows in id order with
//! contiguous seq, deleted only once written, a cut connection, a rebirth, a primary host going offline and coming back,
//! a flood of commands while the broker does not read, the rate, and a stop.

mod common;

use std::time::{Duration, Instant};

use common::*;
use opentag_north_sparkplug::message::encode_payload;
use opentag_north_sparkplug::proto::payload::metric::Value as MV;
use opentag_north_sparkplug::topic::{MessageType, Topic};
use opentag_north_sparkplug::{DataType, Metric, Payload};
use opentag_testkit::wait::eventually;

fn history(rig: &Rig) -> Vec<i64> {
    rig.wire().iter().filter(|m| m.historical()).filter_map(Msg::id).collect()
}

fn count_kind(rig: &Rig, kind: MessageType) -> usize {
    rig.wire().iter().filter(|m| m.kind == kind).count()
}

/// Every message after an NBIRTH has the next seq (255 wraps to 0); an NBIRTH has 0.
fn assert_seq_contiguous(wire: &[Msg]) {
    let mut expect: Option<u64> = None;
    for m in wire {
        match m.kind {
            MessageType::NBirth => {
                assert_eq!(m.seq, Some(0));
                expect = Some(1);
            }
            MessageType::NDeath => {}
            _ => {
                let e = expect.expect("a message before the first NBIRTH");
                assert_eq!(m.seq, Some(e), "message #{} {:?}", m.index, m.kind);
                expect = Some((e + 1) % 256);
            }
        }
    }
}

fn assert_strictly_increasing(ids: &[i64]) {
    assert!(
        ids.windows(2).all(|w| w[0] < w[1]),
        "ids out of order or repeated: {:?}",
        ids.windows(2).find(|w| w[0] >= w[1])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn six_hundred_rows_follow_the_births_in_id_order_with_contiguous_seq_through_the_wrap() {
    let mut rig = Rig::new("replay-600").await;
    rig.prefill(0, 600);
    rig.start();
    eventually("the history", 30, || history(&rig).len() == 600).await;
    let wire = rig.wire();
    assert_eq!(wire[0].kind, MessageType::NBirth);
    assert_eq!(wire[1].kind, MessageType::DBirth);
    assert_eq!(history(&rig), (0..600).collect::<Vec<_>>());
    assert!(wire.iter().filter(|m| m.historical()).all(|m| m.index > wire[1].index));
    assert_seq_contiguous(&wire);
    // the seq of the last row went through 255 -> 0 twice
    assert!(wire.iter().filter_map(|m| m.seq).any(|s| s == 255) && wire.last().unwrap().seq.unwrap() < 255);
    eventually("the outbox to be deleted", 10, || rig.outbox_count() == 0).await;
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_connection_resumes_at_the_first_row_not_written_with_the_next_bdseq() {
    let mut rig = Rig::with("replay-cut", |p| p.sparkplug.replay_rate = 0).await;
    rig.prefill(0, 3000);
    // the 100th message of the broker (two births and 97 rows) is the last one this session gets
    rig.broker.cut_after(100);
    rig.start();
    eventually("the second session's NBIRTH", 20, || count_kind(&rig, MessageType::NBirth) == 2).await;
    eventually("the end of the history", 60, || history(&rig).last() == Some(&2999)).await;
    let ids = history(&rig);
    assert_strictly_increasing(&ids);
    let lost = 3000 - ids.len();
    eprintln!("cut test: lost {lost} rows");
    // a row written to the socket that the broker did not read is lost: how many, the buffers of the sockets decide (D-640).
    // It is one run of rows, at the break, and not the outbox
    let gaps: Vec<_> = ids.windows(2).filter(|w| w[1] != w[0] + 1).collect();
    assert!(ids[0] == 0 && gaps.len() <= 1, "{gaps:?}");
    assert!(lost < 1500, "lost {lost} rows");
    let wire = rig.wire();
    let births: Vec<&Msg> = wire.iter().filter(|m| m.kind == MessageType::NBirth).collect();
    let bd = |m: &Msg| {
        m.payload.metrics.iter().find(|x| x.name.as_deref() == Some("bdSeq")).and_then(|x| match x.value {
            Some(MV::LongValue(v)) => Some(v),
            _ => None,
        })
    };
    assert_eq!(bd(births[1]), bd(births[0]).map(|v| v + 1));
    // the second session: births first, then rows after the ones the first got
    let first_conn: Vec<i64> =
        wire.iter().filter(|m| m.connection == 0 && m.historical()).filter_map(Msg::id).collect();
    let second: Vec<&Msg> = wire.iter().filter(|m| m.connection == 1).collect();
    assert_eq!(second[0].kind, MessageType::NBirth);
    assert_eq!(second[1].kind, MessageType::DBirth);
    assert!(gaps.iter().all(|gap| Some(&gap[0]) == first_conn.last()), "{gaps:?}");
    assert!(second.iter().filter(|m| m.historical()).filter_map(|m| m.id()).all(|i| i > *first_conn.last().unwrap()));
    assert_seq_contiguous(&wire);
    eventually("the outbox to be deleted", 20, || rig.outbox_count() == 0).await;
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebirth_in_the_middle_of_a_replay_loses_and_repeats_no_row() {
    let mut rig = Rig::with("replay-rebirth", |p| p.sparkplug.replay_rate = 500).await;
    rig.prefill(0, 600);
    rig.start();
    eventually("some rows", 20, || history(&rig).len() >= 100).await;
    assert!(rig.ncmd_rebirth());
    eventually("the second NBIRTH", 20, || count_kind(&rig, MessageType::NBirth) == 2).await;
    eventually("the history", 30, || history(&rig).len() >= 600).await;
    assert_eq!(history(&rig), (0..600).collect::<Vec<_>>(), "every row exactly once, in order");
    let wire = rig.wire();
    assert_seq_contiguous(&wire);
    // rows come on after the new births
    let second_birth = wire.iter().filter(|m| m.kind == MessageType::NBirth).nth(1).unwrap().index;
    assert!(wire.iter().any(|m| m.historical() && m.index > second_birth));
    eventually("the outbox to be deleted", 10, || rig.outbox_count() == 0).await;
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_primary_host_going_offline_mid_replay_keeps_the_rest_and_the_replay_goes_on_when_it_is_back() {
    let mut rig = Rig::with("replay-state", |p| {
        p.sparkplug.primary_host_id = Some(HOST.into());
        p.sparkplug.replay_rate = 300;
    })
    .await;
    rig.prefill(0, 600);
    rig.start();
    eventually("the first connection", 10, || rig.broker.connects() == 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(rig.state(true));
    eventually("some rows", 20, || history(&rig).len() >= 100).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert!(rig.state(false));
    eventually("the NDEATH", 10, || count_kind(&rig, MessageType::NDeath) >= 1).await;
    eventually("a new connection", 10, || rig.broker.connects() == 2).await;
    let before = history(&rig).len();
    assert!(before < 600, "the offline STATE came too late for this test");
    // nothing more while the host is offline, and what is left is still in the outbox
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(history(&rig).len(), before);
    assert_eq!(rig.outbox_count(), 600 - before);
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert!(rig.state(true));
    eventually("the history", 30, || history(&rig).len() >= 600).await;
    assert_eq!(history(&rig), (0..600).collect::<Vec<_>>());
    assert_seq_contiguous(&rig.wire());
    assert_eq!(count_kind(&rig, MessageType::NBirth), 2);
    eventually("the outbox to be deleted", 10, || rig.outbox_count() == 0).await;
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_hundred_commands_during_a_replay_with_the_broker_not_reading_do_not_hang_the_node() {
    let mut rig = Rig::with("replay-dcmd", |p| p.sparkplug.replay_rate = 0).await;
    // rows big enough to fill the socket buffers while the broker does not read
    let alias = rig.cfg.devices[0].metrics[0].meta.alias;
    let topic = rig.ddata_topic();
    {
        let mut ob = rig.outbox.lock().unwrap();
        for i in 0..4000i64 {
            let m = Metric {
                alias: Some(alias),
                datatype: Some(DataType::Int32 as u32),
                value: Some(MV::IntValue(i as u32)),
                is_historical: Some(true),
                // a second metric as ballast
                name: Some("x".repeat(2000)),
                ..Default::default()
            };
            let p = Payload { timestamp: Some(1), metrics: vec![m], seq: None, uuid: None, body: None };
            ob.put(&topic, &encode_payload(&p), 0, false).unwrap();
        }
    }
    rig.start();
    eventually("the births", 10, || count_kind(&rig, MessageType::DBirth) == 1).await;
    rig.broker.pause_reading(true);
    let dcmd = Topic::device(GROUP, MessageType::DCmd, EDGE, DEVICE).unwrap().to_string();
    for _ in 0..300 {
        assert!(rig.broker.push(&dcmd, b"not a payload"));
    }
    tokio::time::sleep(Duration::from_millis(700)).await;
    rig.broker.pause_reading(false);
    eventually("the history", 60, || history(&rig).len() == 4000).await;
    assert_eq!(history(&rig), (0..4000).collect::<Vec<_>>());
    assert_seq_contiguous(&rig.wire());
    let took = rig.stop().await;
    assert!(took < Duration::from_secs(5), "stop took {took:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_replay_rate_is_respected() {
    let mut rig = Rig::with("replay-rate", |p| p.sparkplug.replay_rate = 100).await;
    rig.prefill(0, 300);
    rig.start();
    eventually("the first row", 10, || !history(&rig).is_empty()).await;
    let t = Instant::now();
    eventually("the history", 30, || history(&rig).len() == 300).await;
    let took = t.elapsed();
    // 300 rows at 100 a second, less the first burst (10 rows) and the rows before `t`: well over 2 s, not over 5 s
    assert!(took >= Duration::from_millis(2000), "300 rows at 100/s arrived in {took:?}");
    assert!(took < Duration::from_secs(6), "300 rows at 100/s took {took:?}");
    assert_eq!(history(&rig), (0..300).collect::<Vec<_>>());
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_during_a_replay_ends_in_time_and_leaves_exactly_the_unwritten_rows() {
    let mut rig = Rig::with("replay-stop", |p| p.sparkplug.replay_rate = 100).await;
    rig.prefill(0, 1000);
    rig.start();
    eventually("some rows", 20, || history(&rig).len() >= 50).await;
    let took = rig.stop().await;
    assert!(took < Duration::from_secs(5), "stop took {took:?}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let got = history(&rig);
    assert_strictly_increasing(&got);
    assert!(got.len() < 1000);
    assert_eq!(got.len() + rig.outbox_count(), 1000, "every row is either delivered or still in the outbox");
    assert_eq!(rig.wire().last().unwrap().kind, MessageType::NDeath);
}
