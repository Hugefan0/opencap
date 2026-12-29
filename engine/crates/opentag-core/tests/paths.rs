//! The alternates of a device (DEV-18, D-767): against two PLCs of which one goes away, and what a write may rest on after it.

mod plant;

use std::sync::Arc;

use opentag_core::config::{Channel, Device, HostPort};
use opentag_core::metrics::METRICS;
use opentag_core::store::TagStore;
use opentag_core::value::{Quality, Value};
use opentag_core::worker::ChannelWorker;
use opentag_testkit::wait::eventually;
use plant::{device, opts, Plant};

const A: &str = "192.0.2.1:502";
const B: &str = "192.0.2.2:502";

/// One device on 192.0.2.1 with the alternate 192.0.2.2; the PLC at each answers with another value.
fn two_paths(id: &str) -> (Plant, Device) {
    let plant = Plant::default();
    plant.site().value.extend([(A.to_string(), 1), (B.to_string(), 2)]);
    let mut d = device(id, "192.0.2.1", 1);
    d.hosts = vec![HostPort { host: "192.0.2.2".into(), port: 502 }];
    (plant, d)
}

fn active(w: &ChannelWorker, id: &str) -> (String, u64) {
    let path = w.device_status(id).unwrap().path.unwrap();
    (path.active, path.switches)
}

fn reads(store: &TagStore, id: &str) -> Option<Value> {
    store.get(id, "T0").filter(|v| v.quality == Quality::Good).and_then(|v| v.value)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_whose_path_is_cut_goes_on_over_the_alternate() {
    let (plant, d) = two_paths("Cut/D1");
    let store = Arc::new(TagStore::new());
    let w = plant.worker(Channel::new("Cut", vec![d]), &store, opts());
    w.start();
    eventually("read over the first", 10.0, || reads(&store, "Cut/D1") == Some(Value::Int(1))).await;
    assert_eq!(active(&w, "Cut/D1"), (A.to_string(), 0));
    plant.site().down.insert(A.into());
    eventually("read over the second", 10.0, || reads(&store, "Cut/D1") == Some(Value::Int(2))).await;
    assert_eq!(active(&w, "Cut/D1"), (B.to_string(), 1));
    assert_eq!(METRICS.device_path_switches.with_label_values(&["Cut/D1"]).get(), 1);
    // the first one is back: nothing is wrong with the second, so it stays
    plant.site().down.clear();
    let before = plant.count("read", "Cut/D1");
    eventually("more reads", 10.0, || plant.count("read", "Cut/D1") > before + 5).await;
    assert_eq!(active(&w, "Cut/D1"), (B.to_string(), 1));
    w.stop().await;
    assert_eq!(plant.site().most_open["Cut/D1"], 1, "never two connections");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_path_that_connects_and_does_not_answer_is_left_at_the_demotion_without_its_pause() {
    let (plant, mut d) = two_paths("Mute/D1");
    (d.timeout_ms, d.demote_after, d.demote_for_ms) = (20, 2, 60_000);
    plant.site().mute.insert(A.into());
    let store = Arc::new(TagStore::new());
    let w = plant.worker(Channel::new("Mute", vec![d]), &store, opts());
    w.start();
    eventually("read over the second", 10.0, || reads(&store, "Mute/D1") == Some(Value::Int(2))).await;
    assert_eq!(active(&w, "Mute/D1"), (B.to_string(), 1));
    w.stop().await;
    let site = plant.site();
    assert_eq!(site.requests.iter().filter(|r| r.what == "read" && r.at == A).count(), 2, "until the demotion");
    assert_eq!(site.most_open["Mute/D1"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn with_every_path_down_they_are_tried_in_turn_also_through_a_demotion() {
    let (plant, mut d) = two_paths("Down/D1");
    d.hosts.push(HostPort { host: "192.0.2.3".into(), port: 502 });
    (d.demote_after, d.demote_for_ms) = (2, 30);
    plant.site().down.extend([A.to_string(), B.to_string(), "192.0.2.3:502".to_string()]);
    let w = plant.worker(Channel::new("Down", vec![d]), &Arc::new(TagStore::new()), opts());
    w.start();
    eventually("seven attempts", 10.0, || plant.count("connect", "Down/D1") >= 7).await;
    w.stop().await;
    let at: Vec<String> = plant.site().requests.iter().map(|r| r.at.clone()).collect();
    let want = [A, B, "192.0.2.3:502", A, B, "192.0.2.3:502", A];
    assert_eq!(at[..7], want, "each in its turn, none left out by the demotion");
}

#[tokio::test]
async fn a_device_with_one_address_has_no_path_in_its_status() {
    let plant = Plant::default();
    let w =
        plant.worker(Channel::new("One", vec![device("One/D1", "192.0.2.1", 1)]), &Arc::new(TagStore::new()), opts());
    plant.site().down.insert(A.into());
    assert!(w.read_once("One/D1").await.is_ok());
    assert!(w.device_status("One/D1").unwrap().path.is_none());
}

#[cfg(feature = "writes")]
mod writes {
    use opentag_core::config::grants::DeviceWrites;
    use opentag_core::writes::{Code, Look, Refusal, WriteFrame, WriteOutcome};
    use serde_json::json;

    use super::*;

    async fn write(w: &ChannelWorker, id: &str) -> Result<WriteOutcome, Refusal> {
        let d = device(id, "192.0.2.1", 1);
        let frame = WriteFrame::unchecked_for_tests(&d, &d.tags[0], Value::Int(1));
        w.write(id, &frame, Look { checks: &|_| Ok(()), switches: &|| Ok(()) }).await
    }

    fn pinned(id: &str, pin: serde_json::Value) -> (Plant, Arc<TagStore>, Arc<ChannelWorker>) {
        let (plant, mut d) = two_paths(id);
        plant.site().serial.extend([(A.to_string(), "77".to_string()), (B.to_string(), "77".to_string())]);
        d.writes = Some(DeviceWrites { enabled: true, identity: Some(pin) });
        let store = Arc::new(TagStore::new());
        let w = plant.worker(Channel::new(id.split_once('/').unwrap().0, vec![d]), &store, opts());
        (plant, store, w)
    }

    fn refused(answer: Result<WriteOutcome, Refusal>) -> String {
        let refusal = answer.expect_err("refused");
        assert_eq!(refusal.code, Code::Identity);
        refusal.message
    }

    /// Cut the first path: the read that meets it fails, and the next one goes over the second.
    async fn switch(plant: &Plant, w: &ChannelWorker, id: &str) {
        plant.site().down.insert(A.into());
        w.read_once(id).await.unwrap();
        assert_eq!(active(w, id), (B.to_string(), 1));
    }

    #[tokio::test]
    async fn after_a_switch_the_identity_counts_as_unverified_until_it_is_read_again() {
        let (plant, _store, w) = pinned("Pin/D1", json!({"serial": "77"}));
        w.read_once("Pin/D1").await.unwrap();
        refused(write(&w, "Pin/D1").await);
        w.identity("Pin/D1").await.unwrap();
        assert!(matches!(write(&w, "Pin/D1").await, Ok(WriteOutcome::Written { .. })));

        switch(&plant, &w, "Pin/D1").await;
        assert!(matches!(write(&w, "Pin/D1").await, Ok(WriteOutcome::NotSent { .. })), "not connected yet");
        w.read_once("Pin/D1").await.unwrap();
        assert!(refused(write(&w, "Pin/D1").await).contains(B), "it says over which path");
        w.identity("Pin/D1").await.unwrap();
        assert!(matches!(write(&w, "Pin/D1").await, Ok(WriteOutcome::Written { .. })), "the same PLC, another way");
        assert_eq!(plant.count("write", "Pin/D1"), 2);
    }

    #[tokio::test]
    async fn another_plc_behind_the_alternate_is_never_written() {
        let (plant, _store, w) = pinned("Other/D1", json!({"serial": "77"}));
        plant.site().serial.insert(B.into(), "78".into());
        w.read_once("Other/D1").await.unwrap();
        w.identity("Other/D1").await.unwrap();
        switch(&plant, &w, "Other/D1").await;
        w.read_once("Other/D1").await.unwrap();
        w.identity("Other/D1").await.unwrap();
        refused(write(&w, "Other/D1").await);
        assert_eq!(plant.count("write", "Other/D1"), 0);
    }

    #[tokio::test]
    async fn a_device_without_a_pinned_identity_is_written_over_its_own_address_only() {
        let (plant, _store, w) = pinned("None/D1", json!("none"));
        w.read_once("None/D1").await.unwrap();
        assert!(matches!(write(&w, "None/D1").await, Ok(WriteOutcome::Written { .. })));
        switch(&plant, &w, "None/D1").await;
        w.read_once("None/D1").await.unwrap();
        w.identity("None/D1").await.unwrap();
        refused(write(&w, "None/D1").await);
        assert_eq!(plant.count("write", "None/D1"), 1);
    }

    /// What a write is checked against (the step, the interlocks) and what is read back after it are values of one PLC.
    #[tokio::test]
    async fn a_value_from_before_the_switch_is_not_what_a_write_rests_on() {
        let (plant, d) = two_paths("Step/D1");
        let store = Arc::new(TagStore::new());
        let w = plant.worker(Channel::new("Step", vec![d]), &store, opts());
        w.read_once("Step/D1").await.unwrap();
        w.identity("Step/D1").await.unwrap();
        assert_eq!(store.get_current("Step/D1", "T0").unwrap().value, Some(Value::Int(1)));
        assert!(w.on_the_path_of_the_write("Step/D1"));
        switch(&plant, &w, "Step/D1").await;
        assert!(!w.on_the_path_of_the_write("Step/D1"), "a read-back over another path says nothing about the write");
        w.browse("Step/D1", &Default::default()).await.unwrap_err(); // connects, and reads no tag
        assert_eq!(w.device_status("Step/D1").unwrap().path.unwrap().active, B);
        assert!(w.device_status("Step/D1").unwrap().connected);
        assert!(store.get("Step/D1", "T0").is_some(), "shown as before");
        assert_eq!(store.get_current("Step/D1", "T0"), None);
        w.read_once("Step/D1").await.unwrap();
        assert_eq!(store.get_current("Step/D1", "T0").unwrap().value, Some(Value::Int(2)));
    }
}
