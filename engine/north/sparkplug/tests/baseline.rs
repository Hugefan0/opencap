//! What the edge node does on the wire today and must keep doing: the births come first, then the held history in
//! order, every message after the NBIRTH carries the next `seq`, and a stop says NDEATH. Checked against the fake broker.

mod common;

use common::*;
use opencap_north_sparkplug::topic::MessageType;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn births_come_before_the_history_and_seq_runs_without_a_gap() {
    let mut rig = Rig::new("baseline-order").await;
    rig.prefill(0, 50);
    rig.start();
    until("the history", 20, || rig.wire().iter().filter(|m| m.historical()).count() == 50).await;
    let wire = rig.wire();
    assert_eq!(wire[0].kind, MessageType::NBirth);
    assert_eq!(wire[0].seq, Some(0));
    assert_eq!(wire[1].kind, MessageType::DBirth);
    let history: Vec<&Msg> = wire.iter().filter(|m| m.historical()).collect();
    assert!(history.iter().all(|m| m.kind == MessageType::DData && m.index > wire[1].index));
    assert_eq!(history.iter().map(|m| m.id().unwrap()).collect::<Vec<_>>(), (0..50).collect::<Vec<_>>());
    // seq: 0 (NBIRTH), 1 (DBIRTH), 2 ... in wire order
    let seqs: Vec<u64> = wire.iter().filter_map(|m| m.seq).collect();
    assert_eq!(seqs, (0..seqs.len() as u64).collect::<Vec<_>>());
    until("the outbox to be empty", 10, || rig.outbox_count() == 0).await;
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_says_ndeath_and_a_lost_connection_is_born_again_with_the_next_bdseq() {
    let mut rig = Rig::new("baseline-ndeath").await;
    rig.start();
    until("the births", 10, || rig.wire().len() >= 2).await;
    rig.broker.cut();
    until("the second NBIRTH", 10, || rig.wire().iter().filter(|m| m.kind == MessageType::NBirth).count() == 2).await;
    rig.stop().await;
    assert!(rig.wire().iter().any(|m| m.kind == MessageType::NDeath));
    let bd = |m: &Msg| {
        m.payload.metrics.iter().find(|x| x.name.as_deref() == Some("bdSeq")).map(|x| format!("{:?}", x.value))
    };
    let births: Vec<_> = rig.wire().into_iter().filter(|m| m.kind == MessageType::NBirth).collect();
    assert_ne!(bd(&births[0]), bd(&births[1]), "a new connection has a new bdSeq");
    assert_eq!(births[1].seq, Some(0));
}
