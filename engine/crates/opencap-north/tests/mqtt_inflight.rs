//! The MQTT link's pipelined drain against a fake broker whose acknowledgements the test controls
//! (`opencap_testkit::FakeBroker`): the window holds at most `mqtt.max_inflight` messages and slides as acknowledgements
//! come, a row is deleted only when it and every row before it was acknowledged, a cut connection keeps the rows and the
//! next session starts from the oldest, and a purge, a trim, a pause or a stop in the middle of a window lose nothing.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opencap_core::config::MqttCfg;
use opencap_core::metrics::METRICS;
use opencap_north::mqtt::{LinkOptions, MqttLink};
use opencap_north::saf::{SafOptions, StoreAndForward};
use opencap_testkit::{Acks, FakeBroker};

struct Rig {
    broker: FakeBroker,
    link: Arc<MqttLink>,
    saf: Arc<Mutex<StoreAndForward>>,
    task: tokio::task::JoinHandle<()>,
}

fn outbox_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("opencap-inflight-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("outbox.sqlite")
}

/// A link with `max_inflight` to a fake broker that withholds its acknowledgements; `rows` messages (payload `"0"`,
/// `"1"`, ...) are in the outbox before the link starts.
async fn rig(name: &str, max_inflight: i64, rows: usize, tune: impl FnOnce(&mut LinkOptions)) -> Rig {
    rig_with(name, max_inflight, rows, 100_000_000, Acks::Withheld, tune).await
}

/// Like [`rig`], with the broker answering as `acks` says from the first message (a mode changed later does not reach
/// a message that is already in).
async fn rig_acks(name: &str, max_inflight: i64, rows: usize, acks: Acks, tune: impl FnOnce(&mut LinkOptions)) -> Rig {
    rig_with(name, max_inflight, rows, 100_000_000, acks, tune).await
}

async fn rig_with(
    name: &str,
    max_inflight: i64,
    rows: usize,
    max_bytes: i64,
    acks: Acks,
    tune: impl FnOnce(&mut LinkOptions),
) -> Rig {
    let broker = FakeBroker::start().await;
    broker.set_acks(acks);
    let saf = StoreAndForward::open_with(&outbox_path(name), max_bytes, SafOptions::agent(name)).unwrap();
    let saf = Arc::new(Mutex::new(saf));
    for i in 0..rows {
        saf.lock().unwrap().put(&format!("t/{name}"), i.to_string().as_bytes(), 1, false).unwrap();
    }
    let cfg = MqttCfg {
        host: "127.0.0.1".into(),
        port: i64::from(broker.port()),
        client_id: Some(name.into()),
        max_inflight,
        ..MqttCfg::default()
    };
    let mut opts = LinkOptions { backoff_min_s: 0.05, backoff_max_s: 0.2, status_topic: false, ..Default::default() };
    tune(&mut opts);
    let link = Arc::new(MqttLink::new(cfg, name, saf.clone(), opts));
    let task = tokio::spawn(link.clone().run());
    Rig { broker, link, saf, task }
}

impl Rig {
    fn queued(&self) -> i64 {
        self.saf.lock().unwrap().count()
    }

    /// The payloads still in the outbox, oldest first.
    fn left(&self) -> Vec<String> {
        let rows = self.saf.lock().unwrap().peek(10_000).unwrap();
        rows.into_iter().map(|m| String::from_utf8(m.payload).unwrap()).collect()
    }

    fn put(&self, payload: &str) {
        self.link.publish(&format!("t/{}", self.link.client_id), payload.as_bytes(), false).unwrap();
    }

    async fn stop(self) {
        self.link.stop();
        let _ = tokio::time::timeout(Duration::from_secs(10), self.task).await;
    }
}

async fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// `check` holds for the next `ms` milliseconds (and is not just momentarily true).
async fn stays(what: &str, ms: u64, mut check: impl FnMut() -> bool) {
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(ms) {
        assert!(check(), "{what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn numbers(items: Vec<String>) -> Vec<usize> {
    items.iter().map(|p| p.parse().unwrap()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_window_holds_at_most_max_inflight_and_slides_one_slot_per_acknowledgement() {
    let r = rig("window", 8, 40, |_| {}).await;
    let inflight = METRICS.mqtt_inflight.with_label_values(&["window"]);
    let acks = METRICS.mqtt_ack_seconds.with_label_values(&["window"]);
    until("8 messages", || r.broker.count() == 8).await;
    stays("nothing beyond the window is sent while nothing is acknowledged", 300, || r.broker.count() == 8).await;
    assert_eq!(r.queued(), 40, "nothing is deleted before its acknowledgement");
    assert_eq!((inflight.get(), acks.get_sample_count()), (8, 0), "mqtt_inflight shows the full window");
    // one acknowledgement: one slot, refilled at once, while the other seven are still out
    r.broker.ack(&[0]);
    until("the 9th message", || r.broker.count() == 9).await;
    until("row 0 deleted", || r.queued() == 39).await;
    stays("one slot, one message", 200, || r.broker.count() == 9).await;
    assert_eq!((inflight.get(), acks.get_sample_count()), (8, 1));
    assert!(acks.get_sample_sum() >= 0.3, "the acknowledgement took the 300 ms the broker held it for");
    r.broker.ack(&[1, 2]);
    until("11 messages", || r.broker.count() == 11).await;
    assert_eq!(r.queued(), 37);
    // the rest, acknowledged as they come: every row once, in order
    r.broker.set_acks(Acks::Immediate);
    r.broker.ack_all();
    until("the outbox empty", || r.queued() == 0).await;
    assert_eq!(numbers(r.broker.payloads()), (0..40).collect::<Vec<_>>());
    assert_eq!(acks.get_sample_count(), 40);
    until("mqtt_inflight back to 0", || inflight.get() == 0).await;
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partial_acknowledgement_deletes_exactly_the_acknowledged_prefix() {
    let r = rig("prefix", 16, 10, |_| {}).await;
    until("10 messages", || r.broker.count() == 10).await;
    r.broker.ack(&[0, 1, 2, 3]);
    until("four rows deleted", || r.queued() == 6).await;
    stays("nothing more is deleted", 200, || r.queued() == 6).await;
    assert_eq!(numbers(r.left()), (4..10).collect::<Vec<_>>());
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acknowledgements_out_of_order_do_not_delete_past_a_gap() {
    let r = rig("gap", 16, 10, |_| {}).await;
    until("10 messages", || r.broker.count() == 10).await;
    // 1, 2, 3 and 5 are acknowledged, 0 is not: the broker has them, but the outbox must stay a run of rows
    r.broker.ack(&[3, 1, 5, 2]);
    stays("nothing is deleted while the oldest is out", 300, || r.queued() == 10).await;
    r.broker.ack(&[0]);
    until("rows 0 to 3 deleted", || r.queued() == 6).await;
    stays("row 4 is the next gap", 200, || r.queued() == 6).await;
    assert_eq!(numbers(r.left()), (4..10).collect::<Vec<_>>());
    r.broker.ack(&[4]);
    until("rows 4 and 5 deleted", || r.queued() == 4).await;
    assert_eq!(numbers(r.left()), (6..10).collect::<Vec<_>>());
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cut_with_messages_in_flight_keeps_the_rows_and_the_next_session_starts_from_the_oldest() {
    let r = rig("cut", 8, 12, |_| {}).await;
    let resent = METRICS.mqtt_resent.with_label_values(&["cut"]);
    until("8 messages", || r.broker.count() == 8).await;
    r.broker.ack(&[0, 1, 2]); // rows 0, 1, 2 are deleted and 3 more rows go out
    until("11 messages sent", || r.broker.count() == 11).await;
    r.broker.ack(&[5]); // acknowledged out of order, behind the gap at 3 and 4: it stays in the outbox
    until("row 5 acknowledged", || r.broker.unacked().len() == 7).await;
    assert_eq!(r.queued(), 9);
    // the broker goes away with rows 3 to 10 sent and nothing more acknowledged
    r.broker.set_acks(Acks::Immediate);
    r.broker.cut();
    until("a second session", || r.link.connects.load(std::sync::atomic::Ordering::SeqCst) == 2).await;
    assert_eq!(resent.get(), 8, "rows 3 to 10 were in the window when the connection went");
    until("the outbox drained", || r.queued() == 0).await;
    let after_cut: Vec<usize> = numbers(r.broker.payloads()).split_off(11);
    // everything that was not deleted is sent again from the oldest of it, in order (row 5 included: it was behind a gap)
    assert_eq!(after_cut, (3..12).collect::<Vec<_>>());
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pause_lets_what_is_in_flight_finish_and_then_sends_nothing() {
    let r = rig("pause", 4, 10, |_| {}).await;
    until("4 messages", || r.broker.count() == 4).await;
    r.saf.lock().unwrap().pause();
    r.broker.ack(&[0, 1, 2, 3]);
    until("the four rows deleted", || r.queued() == 6).await;
    stays("a paused outbox sends nothing, though slots are free", 400, || r.broker.count() == 4).await;
    r.broker.set_acks(Acks::Immediate);
    r.saf.lock().unwrap().resume();
    until("the rest after the resume", || r.queued() == 0).await;
    assert_eq!(numbers(r.broker.payloads()), (0..10).collect::<Vec<_>>());
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_purge_in_the_middle_of_a_window_loses_nothing_that_comes_later() {
    let r = rig("purge", 4, 10, |_| {}).await;
    until("4 messages", || r.broker.count() == 4).await;
    let purged = r.saf.lock().unwrap().purge(None, &mut |_| Ok(())).unwrap();
    assert_eq!(purged, 10);
    r.broker.ack(&[0, 1, 2, 3]); // the rows are gone: deleting them is a no-op, not an error
    r.broker.set_acks(Acks::Immediate);
    stays("the purged rows are not sent", 300, || r.broker.count() == 4).await;
    r.put("after the purge");
    until("the new message", || r.broker.count() == 5).await;
    until("the outbox empty", || r.queued() == 0).await;
    assert_eq!(r.broker.payloads()[4], "after the purge");
    assert_eq!(r.link.connects.load(std::sync::atomic::Ordering::SeqCst), 1, "the session went on");
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_trim_in_the_middle_of_a_window_drops_old_rows_without_a_panic_and_the_rest_is_delivered_once() {
    // room for about 5 messages of 100 bytes: every put past that drops the oldest, in flight or not
    let r = rig_with("trim", 4, 0, 520, Acks::Withheld, |_| {}).await;
    let body = |i: usize| format!("{i:03}{}", "x".repeat(97));
    for i in 0..4 {
        r.put(&body(i));
    }
    until("4 messages", || r.broker.count() == 4).await;
    for i in 4..12 {
        r.put(&body(i)); // pushes rows 0 to 3 (in flight) out of the outbox
    }
    until("the oldest were dropped", || r.saf.lock().unwrap().dropped() > 0).await;
    r.broker.ack(&[0, 1, 2, 3]);
    r.broker.set_acks(Acks::Immediate);
    until("the outbox empty", || r.queued() == 0).await;
    let seen: Vec<usize> = r.broker.payloads().iter().map(|p| p[..3].parse().unwrap()).collect();
    assert_eq!(&seen[..4], &[0, 1, 2, 3]);
    assert!(seen.windows(2).all(|w| w[0] < w[1]), "in order, none twice: {seen:?}");
    assert_eq!(*seen.last().unwrap(), 11, "the newest survived");
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_oldest_message_that_waits_too_long_ends_the_session_and_nothing_is_lost() {
    let r = rig("timeout", 8, 3, |o| o.ack_timeout_s = 0.6).await;
    until("3 messages", || r.broker.count() == 3).await;
    r.broker.ack(&[1, 2]); // the younger two are acknowledged; the oldest is not, and it decides
    until("the session to fail", || r.link.connects.load(std::sync::atomic::Ordering::SeqCst) == 2).await;
    r.broker.set_acks(Acks::Immediate);
    r.broker.ack_all(); // what the second session sent before the switch
    until("the outbox drained", || r.queued() == 0).await;
    assert_eq!(numbers(r.broker.payloads()).split_off(3), [0, 1, 2], "all three again, from the oldest");
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acknowledgements_in_time_never_trip_the_timeout() {
    let r = rig_acks("no-timeout", 8, 300, Acks::Delayed(Duration::from_millis(30)), |o| o.ack_timeout_s = 0.6).await;
    until("the outbox drained", || r.queued() == 0).await;
    assert_eq!(r.link.connects.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(numbers(r.broker.payloads()), (0..300).collect::<Vec<_>>());
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_rate_is_at_most_max_inflight_over_the_round_trip_and_close_to_it() {
    // 16 in flight and 25 ms to the acknowledgement: 640 messages a second at the very most
    let t = Instant::now();
    let r = rig_acks("rate", 16, 960, Acks::Delayed(Duration::from_millis(25)), |_| {}).await;
    until("the outbox drained", || r.queued() == 0).await;
    let took = t.elapsed().as_secs_f64();
    let rate = 960.0 / took;
    assert!(rate <= 640.0 * 1.05, "{rate:.0} messages a second is more than 16 / 25 ms allows");
    assert!(rate >= 640.0 * 0.4, "{rate:.0} messages a second: the window is not kept full");
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn volatile_messages_take_the_slots_the_outbox_rows_leave_free() {
    let r = rig("volatile", 6, 4, |_| {}).await;
    for i in 0..5 {
        r.link.publish_volatile("t/volatile", format!("v{i}").as_bytes(), 1, false, 1 << 20, false).unwrap();
    }
    until("6 messages", || r.broker.count() == 6).await;
    stays("the window is six", 200, || r.broker.count() == 6).await;
    assert_eq!(r.broker.payloads(), ["0", "1", "2", "3", "v0", "v1"], "outbox rows first, then the volatile ones");
    r.broker.set_acks(Acks::Immediate);
    r.broker.ack_all();
    until("everything sent", || r.broker.count() == 9).await;
    until("the outbox empty", || r.queued() == 0).await;
    assert_eq!(r.broker.payloads()[6..], ["v2", "v3", "v4"]);
    assert_eq!(r.link.volatile_backlog(), (0, 0));
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_qos0_row_needs_no_acknowledgement_but_waits_in_the_outbox_behind_an_unacknowledged_one() {
    let r = rig("qos0", 8, 0, |_| {}).await;
    r.link.publish_qos("t/qos0", b"a", 1, false).unwrap();
    r.link.publish_qos("t/qos0", b"b", 0, false).unwrap();
    r.link.publish_qos("t/qos0", b"c", 0, false).unwrap();
    until("3 messages", || r.broker.count() == 3).await;
    stays("b and c are behind a, which is not acknowledged", 200, || r.queued() == 3).await;
    r.broker.ack(&[0]);
    until("all three deleted", || r.queued() == 0).await;
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_the_client_refuses_is_deleted_in_its_turn_and_does_not_block_the_rest() {
    let r = rig("refused", 8, 0, |o| o.max_packet_size = 1000).await;
    let put = |topic: &str, payload: &[u8]| r.saf.lock().unwrap().put(topic, payload, 1, false).unwrap();
    put("t/refused", b"good 1");
    put("t/bad/+/topic", b"a wildcard the client refuses"); // never goes through publish(), which would say no
    put("t/refused", &[b'x'; 2000]); // over the packet limit
    put("t/refused", b"good 2");
    r.link.publish("t/refused", b"wake", false).unwrap();
    until("the three good messages", || r.broker.count() == 3).await;
    stays("only they are sent", 200, || r.broker.count() == 3).await;
    // the refused rows leave with the prefix: good 1 first
    assert_eq!(r.queued(), 5);
    r.broker.ack(&[0]);
    until("good 1 and the refused row after it", || r.queued() <= 3).await;
    r.broker.ack(&[1, 2]);
    until("the outbox empty", || r.queued() == 0).await;
    assert_eq!(r.broker.payloads(), ["good 1", "good 2", "wake"]);
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn online_goes_first_in_the_window_and_offline_last_when_the_link_stops() {
    let r = rig_acks("status", 4, 3, Acks::Immediate, |o| o.status_topic = true).await;
    until("the outbox drained", || r.queued() == 0).await;
    let first = &r.broker.received()[0];
    assert!(first.topic.ends_with("/status") && first.payload == b"online" && first.retain, "{first:?}");
    assert_eq!(r.broker.count(), 4);
    r.link.stop();
    let _ = tokio::time::timeout(Duration::from_secs(5), r.task).await.expect("the link stops by itself");
    let last = r.broker.received().pop().unwrap();
    assert!(last.topic.ends_with("/status") && last.payload == b"offline" && last.retain, "{last:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopping_with_messages_in_flight_ends_in_a_moment_and_keeps_their_rows() {
    let r = rig("stop", 4, 10, |o| o.status_topic = true).await;
    until("online and 3 rows", || r.broker.count() == 4).await; // online takes a slot
    let t = Instant::now();
    r.link.stop();
    tokio::time::timeout(Duration::from_secs(10), r.task).await.expect("the link stops by itself").unwrap();
    assert!(t.elapsed() < Duration::from_secs(5), "took {:?}", t.elapsed());
    assert_eq!(r.saf.lock().unwrap().count(), 10, "nothing was acknowledged: every row is still there");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_broker_that_goes_down_and_comes_back_gets_the_backlog_in_order_from_the_oldest_row() {
    let r = rig_acks("outage", 8, 50, Acks::Immediate, |_| {}).await;
    until("some of it delivered", || r.queued() < 40).await;
    r.broker.refuse(true);
    r.broker.cut();
    tokio::time::sleep(Duration::from_millis(400)).await;
    r.broker.refuse(false);
    until("the outbox drained", || r.queued() == 0).await;
    // every row arrived, and a row delivered once was never delivered out of order: the first sightings increase
    let all = numbers(r.broker.payloads());
    let mut seen = std::collections::HashSet::new();
    let mut firsts = Vec::new();
    for n in &all {
        if seen.insert(*n) {
            firsts.push(*n);
        }
    }
    assert_eq!(firsts, (0..50).collect::<Vec<_>>());
    assert!(all.len() - 50 <= 8, "at most max_inflight rows again: {} extra", all.len() - 50);
    r.stop().await;
}
