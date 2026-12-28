//! The delays on the wire and the connect timeout (CH-05, DEV-16, DEV-17, D-766), against a driver that writes down when
//! each request began and ended.

mod plant;

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use opentag_core::config::Channel;
use opentag_core::store::TagStore;
use opentag_core::value::mono;
use opentag_core::worker::{fence_in, open_fence, WorkerOptions};
use opentag_testkit::wait::eventually;
use plant::{device, opts, Plant, Request};

#[tokio::test(flavor = "multi_thread")]
async fn the_wire_is_idle_between_two_devices_and_not_between_requests_to_one() {
    let plant = Plant::default();
    let store = Arc::new(TagStore::new());
    let channel = Channel {
        inter_device_delay_ms: 100,
        ..Channel::new("A", vec![device("A/D1", "192.0.2.1", 3), device("A/D2", "192.0.2.2", 1)])
    };
    let w = plant.worker(channel, &store, opts());
    // alone on the channel: three requests in a row, no gap
    w.read_once("A/D1").await.unwrap();
    let first: Vec<Request> = plant.site().requests.clone();
    assert_eq!(first.len(), 4, "a connect and three reads");
    assert!(first[3].began - first[0].ended < 0.100, "no gap within a device: {first:?}");
    w.start();
    eventually("both are read", 10.0, || plant.count("read", "A/D1") > 9 && plant.count("read", "A/D2") > 3).await;
    w.stop().await;
    let all = plant.site().requests.clone();
    let mut changes = 0;
    for pair in all.windows(2) {
        assert!(pair[1].began >= pair[0].ended, "one at a time: {pair:?}");
        if pair[0].device != pair[1].device {
            changes += 1;
            assert!(pair[1].began - pair[0].ended >= 0.099, "the gap: {pair:?}");
        }
    }
    assert!(changes >= 4, "the devices took turns: {changes}");
    assert_eq!(w.in_flight().1, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_with_a_pause_holds_up_the_other_devices_of_its_channel() {
    let plant = Plant::default();
    let store = Arc::new(TagStore::new());
    let mut slow = device("A/SLOW", "192.0.2.1", 2);
    slow.inter_request_delay_ms = 60;
    let w = plant.worker(Channel::new("A", vec![slow, device("A/D2", "192.0.2.2", 1)]), &store, opts());
    w.start();
    eventually("the slow device is read", 10.0, || plant.count("read", "A/SLOW") >= 6).await;
    w.stop().await;
    let all = plant.site().requests.clone();
    let slow: Vec<&Request> = all.iter().filter(|r| r.device == "A/SLOW").collect();
    for pair in slow.windows(2) {
        assert!(pair[1].began - pair[0].ended >= 0.059, "the pause after its own request: {pair:?}");
    }
    // while the slow device waits it has the channel: of the time between two of its requests the other device gets what
    // comes before the wait, one request
    for pair in slow.windows(2) {
        let between = all.iter().filter(|r| r.began >= pair[0].ended && r.ended <= pair[1].began).count();
        assert!(between <= 2, "the channel waits too: {between} requests between {pair:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_a_channel_does_not_wait_for_a_delay() {
    let plant = Plant::default();
    let mut d = device("A/D1", "192.0.2.1", 2);
    d.inter_request_delay_ms = 300_000;
    let w = plant.worker(Channel::new("A", vec![d]), &Arc::new(TagStore::new()), opts());
    w.start();
    eventually("the connect", 10.0, || plant.count("connect", "A/D1") == 1).await;
    let t0 = mono();
    w.stop().await;
    assert!(mono() - t0 < 5.0, "stopped after {:.1} s", mono() - t0);
    assert_eq!(plant.count("read", "A/D1"), 0, "what waited was not sent");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connect_nobody_answers_ends_at_the_connect_timeout() {
    let plant = Plant::default();
    plant.site().black_hole.insert("192.0.2.1:502".into());
    let mut d = device("A/D1", "192.0.2.1", 1);
    (d.timeout_ms, d.connect_timeout_ms) = (60_000, Some(1_000));
    let w = plant.worker(Channel::new("A", vec![d]), &Arc::new(TagStore::new()), opts());
    w.read_once("A/D1").await.unwrap();
    let request = plant.site().requests[0].clone();
    assert!((1.0..20.0).contains(&(request.ended - request.began)), "{request:?}");
    let status = w.device_status("A/D1").unwrap();
    assert_eq!(status.last_error.as_deref(), Some("connect failed: no answer within the connect timeout (1000 ms)"));
    assert_eq!(status.last_reason.as_deref(), Some("timeout"));
}

/// The lease ends while a request waits for its delay (RFC 0003 §10): the request stays here.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_loses_its_lease_during_a_delay_sends_nothing() {
    let plant = Plant::default();
    let mut d = device("A/D1", "192.0.2.1", 1);
    d.inter_request_delay_ms = 400;
    let fence = open_fence();
    let options = WorkerOptions { fence: Some(fence.clone()), ..opts() };
    let w = plant.worker(Channel::new("A", vec![d]), &Arc::new(TagStore::new()), options);
    w.start();
    eventually("the connect", 10.0, || plant.count("connect", "A/D1") == 1).await;
    fence.store(0, Ordering::SeqCst); // the read waits for its delay now
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(plant.count("read", "A/D1"), 0, "the lease is gone");
    fence.store(fence_in(Duration::from_secs(600)), Ordering::SeqCst);
    eventually("the read", 10.0, || plant.count("read", "A/D1") >= 1).await;
    w.stop().await;
}

#[cfg(feature = "writes")]
mod writes {
    use opentag_core::value::Value;
    use opentag_core::writes::{Code, Look, Refusal, WriteFrame, WriteOutcome};

    use super::*;

    fn frame() -> WriteFrame {
        let d = device("A/D1", "192.0.2.1", 1);
        WriteFrame::unchecked_for_tests(&d, &d.tags[0], Value::Int(1))
    }

    /// A write takes the delay like any request, and its last look comes after it (D-753).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_waits_its_delay_and_is_looked_at_after_it() {
        let plant = Plant::default();
        let mut d = device("A/D1", "192.0.2.1", 1);
        d.inter_request_delay_ms = 80;
        let w = plant.worker(Channel::new("A", vec![d]), &Arc::new(TagStore::new()), opts());
        w.read_once("A/D1").await.unwrap();
        let looked = std::sync::Mutex::new(0.0);
        let look = Look {
            checks: &|_| {
                *looked.lock().unwrap() = mono();
                Ok(())
            },
            switches: &|| Ok(()),
        };
        assert!(matches!(w.write("A/D1", &frame(), look).await, Ok(WriteOutcome::Written { .. })));
        let all = plant.site().requests.clone();
        let (read, write) = (&all[all.len() - 2], &all[all.len() - 1]);
        assert_eq!((read.what, write.what), ("read", "write"));
        assert!(write.began - read.ended >= 0.079, "the delay: {all:?}");
        let looked = *looked.lock().unwrap();
        assert!(looked - read.ended >= 0.079 && looked <= write.began, "the look is after the wait");
        // an approval that ran out during the wait
        let look = Look { checks: &|_| Err(Refusal::new(Code::NotSent, "too late")), switches: &|| Ok(()) };
        assert!(w.write("A/D1", &frame(), look).await.is_err());
        assert_eq!(plant.count("write", "A/D1"), 1);
    }

    /// `stop()` lets a write that is on the wire end, and refuses the one that still waits for its delay.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_that_waits_when_the_channel_stops_is_not_sent() {
        let plant = Plant::default();
        let mut d = device("A/D1", "192.0.2.1", 1);
        d.inter_request_delay_ms = 1_500;
        let w = plant.worker(Channel::new("A", vec![d]), &Arc::new(TagStore::new()), opts());
        w.read_once("A/D1").await.unwrap();
        let writing = {
            let w = w.clone();
            tokio::spawn(
                async move { w.write("A/D1", &frame(), Look { checks: &|_| Ok(()), switches: &|| Ok(()) }).await },
            )
        };
        tokio::time::sleep(Duration::from_millis(100)).await; // it waits now; if not yet, it is refused for the same reason
        w.stop().await;
        let answer = writing.await.unwrap();
        assert!(!matches!(answer, Ok(WriteOutcome::Written { .. })), "{answer:?}");
        assert_eq!(plant.count("write", "A/D1"), 0);
    }
}
