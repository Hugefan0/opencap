//! Publisher: when to send what, as the `mqtt` north plugin (03 §3.5). It reads the tag store
//! and wakes on the change-event bus (ADR-0005): a batch for a device wakes that device's
//! on_change loop; `Lagged` wakes every device loop, which then resynchronises from its
//! snapshot, as on every wake-up.
//!
//! Data messages (topic `device.publish.topic`, not retained):
//! - `interval`: the full snapshot every `interval_ms`; the first one interval after start;
//!   missed slots are skipped, never sent in a burst.
//! - `on_change`: a message when a tag goes between good and not good, or a good value
//!   moves by more than `deadband` (absolute, on the rounded value, compared with the last
//!   PUBLISHED value); bools and strings on any difference; plus a heartbeat every
//!   `heartbeat_ms`. Checked on every change batch for the device and every
//!   `on_change_poll_s`.
//! - A device that never had a good read since start publishes no data, only status.
//! - A device with `publish.enabled: false` never publishes data, only status (D-812).
//!
//! Status messages (`status_topic(device, topic_prefix)`, retained): `{"state","last_good","errors"}`
//! at start, on every state change (checked every `status_check_s`) and every
//! `status_refresh_s`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use opentag_core::time::Timestamp;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use opentag_core::config::{default_topic, Device, PayloadCfg, PublishFormat, PublishMode};
use opentag_core::store::{Change, DeviceId, Snapshot, TagStoreReader};
use opentag_core::value::{Quality, TagValue, Value};

use opentag_core::system_tags::device_folder;

use crate::payload::{build_payload, clean_value, encode, encode_status, status_topic, system_entries};
use crate::payload_iotgw::build_iotgw;
use crate::plugin::{DeviceStatusReader, NorthContext, NorthError, NorthPlugin};

/// Floor for interval_ms / heartbeat_ms (protects against 0 in config).
pub const MIN_PERIOD_MS: i64 = 50;

/// Where messages go (the MQTT link; a fake in tests).
pub trait Sink: Send + Sync {
    fn is_secure(&self) -> bool;
    fn publish(&self, topic: &str, payload: &[u8], retain: bool) -> Result<(), String>;
}

impl Sink for crate::mqtt::MqttLink {
    fn is_secure(&self) -> bool {
        crate::mqtt::MqttLink::is_secure(self)
    }
    fn publish(&self, topic: &str, payload: &[u8], retain: bool) -> Result<(), String> {
        crate::mqtt::MqttLink::publish(self, topic, payload, retain)
    }
}

/// True once any tag of the device has had a good read (the store keeps the last good ts).
pub fn ever_good(snapshot: &Snapshot) -> bool {
    snapshot.values().any(|tv| tv.source_ts.is_some())
}

fn good_value(tv: Option<&TagValue>, decimals: i64) -> Option<Value> {
    let tv = tv?;
    if tv.quality != Quality::Good {
        return None;
    }
    clean_value(tv.value.as_ref(), decimals)
}

fn finite_number(v: &Value) -> Option<f64> {
    v.as_f64().filter(|f| f.is_finite())
}

/// on_change rule: good <-> not good, or a value move beyond the device's deadband.
pub fn changed(device: &Device, old: &Snapshot, new: &Snapshot, decimals: i64) -> bool {
    let deadband = device.publish.deadband;
    for tag in device.tags.iter().filter(|t| t.enabled) {
        let a = good_value(old.get(&tag.name), decimals);
        let b = good_value(new.get(&tag.name), decimals);
        match (a, b) {
            (None, None) => continue,
            (None, Some(_)) | (Some(_), None) => return true,
            (Some(a), Some(b)) => match (finite_number(&a), finite_number(&b)) {
                (Some(x), Some(y)) => {
                    if (y - x).abs() > deadband {
                        return true;
                    }
                }
                _ => {
                    if !py_eq(&a, &b) {
                        return true;
                    }
                }
            },
        }
    }
    false
}

/// Equal as published values: numbers and bools by their number (1 is 1.0, true is 1), so a tag that changes only its
/// type sends nothing.
fn py_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::List(x), Value::List(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| py_eq(p, q)),
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        _ => match (a.number(), b.number()) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        },
    }
}

#[derive(Debug, Clone)]
pub struct PublisherOptions {
    pub status_check_s: f64,
    pub status_refresh_s: f64,
    pub on_change_poll_s: f64,
}

impl Default for PublisherOptions {
    fn default() -> Self {
        Self { status_check_s: 1.0, status_refresh_s: 60.0, on_change_poll_s: 1.0 }
    }
}

/// The MQTT north plugin. Run it with `plugin::spawn(Box::new(publisher.clone()), ctx)`;
/// the `Arc` stays usable for counters.
pub struct Publisher {
    /// The enabled devices, shared with whoever else serves the same set (the poller hands every agent one allocation).
    devices: Arc<Vec<Device>>,
    sink: Arc<dyn Sink>,
    cfg: PayloadCfg,
    opts: PublisherOptions,
    data_topic: HashMap<String, String>,
    status_topic: HashMap<String, String>,
    /// One per device, same order as `devices`.
    wake: Vec<Notify>,
    data_published: HashMap<String, AtomicU64>,
}

#[async_trait]
impl NorthPlugin for Arc<Publisher> {
    fn kind(&self) -> &'static str {
        "mqtt"
    }

    async fn run(self: Box<Self>, ctx: NorthContext) -> Result<(), NorthError> {
        (*self).serve(ctx).await;
        Ok(())
    }
}

impl Publisher {
    pub fn new(
        devices: impl Into<Arc<Vec<Device>>>,
        sink: Arc<dyn Sink>,
        cfg: PayloadCfg,
        opts: PublisherOptions,
        topic_prefix: &str,
    ) -> Arc<Self> {
        let devices: Arc<Vec<Device>> = devices.into();
        // the set the poller hands out holds enabled devices only (derived ones aside): then it is kept as it is
        let devices = if devices.iter().all(|d| d.enabled) {
            devices
        } else {
            Arc::new(devices.iter().filter(|d| d.enabled).cloned().collect())
        };
        let data_topic = devices
            .iter()
            .map(|d| (d.id.clone(), d.publish.topic.clone().unwrap_or_else(|| default_topic(d, topic_prefix))))
            .collect();
        let status_topic = devices.iter().map(|d| (d.id.clone(), status_topic(d, topic_prefix))).collect();
        let wake = devices.iter().map(|_| Notify::new()).collect();
        let data_published = devices.iter().map(|d| (d.id.clone(), AtomicU64::new(0))).collect();
        Arc::new(Self { devices, sink, cfg, opts, data_topic, status_topic, wake, data_published })
    }

    pub fn data_published(&self, device_id: &str) -> u64 {
        self.data_published.get(device_id).map(|c| c.load(Ordering::Relaxed)).unwrap_or(0)
    }

    /// Run every device loop and the status loop; dispatch bus events until shutdown.
    async fn serve(self: Arc<Self>, mut ctx: NorthContext) {
        let ids: HashMap<DeviceId, usize> =
            self.devices.iter().enumerate().map(|(i, d)| (ctx.store.intern(&d.id), i)).collect();
        let mut set = JoinSet::new();
        for i in 0..self.devices.len() {
            if !self.devices[i].publish.enabled {
                continue;
            }
            let me = self.clone();
            let store = ctx.store.clone();
            if self.devices[i].publish.mode == PublishMode::OnChange {
                set.spawn(async move { me.on_change_loop(i, store).await });
            } else {
                set.spawn(async move { me.interval_loop(i, store).await });
            }
        }
        let me = self.clone();
        let status = ctx.status.clone();
        set.spawn(async move { me.status_loop(status).await });
        let shutdown = ctx.shutdown.clone();
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                change = ctx.events.recv() => match change {
                    Some(Change::Batch(batch)) => {
                        if let Some(i) = ids.get(&batch.device) {
                            self.wake[*i].notify_one();
                        }
                    }
                    // Skipped batches: every loop re-reads its device's snapshot.
                    Some(Change::Lagged(_)) => self.wake.iter().for_each(Notify::notify_one),
                    None => {
                        shutdown.cancelled().await;
                        break;
                    }
                },
                Some(ended) = set.join_next() => {
                    error!(agent = %ctx.agent, error = ?ended.err(), "publisher_loop_ended");
                }
            }
        }
        set.shutdown().await;
    }

    fn publish_data(&self, dev: &Device, snapshot: &Snapshot, store: &TagStoreReader) {
        let body = if dev.publish.format == PublishFormat::IotgwJson {
            build_iotgw(dev, snapshot, &self.cfg, Timestamp::now())
        } else {
            match build_payload(dev, snapshot, &self.cfg, self.sink.is_secure(), None) {
                Ok(mut p) => {
                    if dev.publish.include_system_tags {
                        let folder = |part| store.snapshot(&device_folder(&dev.channel, &dev.name, part));
                        p.system = system_entries(dev, &folder("_System"), &folder("_Statistics"));
                    }
                    encode(&p)
                }
                Err(e) => {
                    warn!(device = %dev.id, error = %e, "publish_failed");
                    return;
                }
            }
        };
        match self.sink.publish(&self.data_topic[&dev.id], &body, false) {
            Ok(()) => {
                self.data_published[&dev.id].fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => warn!(device = %dev.id, error = %e, "publish_failed"),
        }
    }

    async fn interval_loop(&self, i: usize, store: TagStoreReader) {
        let dev = &self.devices[i];
        let period = Duration::from_millis(dev.publish.interval_ms.max(MIN_PERIOD_MS) as u64);
        let mut next_t = Instant::now() + period;
        loop {
            tokio::time::sleep_until(next_t).await;
            let snap = store.snapshot(&dev.id);
            if ever_good(&snap) {
                self.publish_data(dev, &snap, &store);
            }
            next_t += period;
            let now = Instant::now();
            if next_t <= now {
                next_t = now + period; // fell behind: skip, do not burst
            }
        }
    }

    async fn on_change_loop(&self, i: usize, store: TagStoreReader) {
        let dev = &self.devices[i];
        let heartbeat = Duration::from_millis(dev.publish.heartbeat_ms.max(MIN_PERIOD_MS) as u64);
        let poll = Duration::from_secs_f64(self.opts.on_change_poll_s);
        let decimals = self.cfg.float_decimals;
        let wake = &self.wake[i];
        let mut last_version: Option<u64> = None;
        let mut last_sent: Option<Snapshot> = None;
        let mut last_sent_t = Instant::now();
        loop {
            let mut timeout = poll;
            if last_sent.is_some() {
                timeout = timeout.min((last_sent_t + heartbeat).saturating_duration_since(Instant::now()));
            }
            let _ = tokio::time::timeout(timeout, wake.notified()).await;
            let now = Instant::now();
            let due = last_sent.is_some() && now.duration_since(last_sent_t) >= heartbeat;
            let version = store.version(&dev.id);
            if Some(version) == last_version && !due {
                continue;
            }
            last_version = Some(version);
            let snap = store.snapshot(&dev.id);
            if !ever_good(&snap) {
                continue;
            }
            let send = match &last_sent {
                None => true,
                Some(old) => due || changed(dev, old, &snap, decimals),
            };
            if send {
                self.publish_data(dev, &snap, &store);
                last_sent = Some(snap);
                last_sent_t = now;
            }
        }
    }

    async fn status_loop(&self, status_of: DeviceStatusReader) {
        let mut last_state: HashMap<String, &'static str> = HashMap::new();
        let mut last_sent: HashMap<String, Instant> = HashMap::new();
        let refresh = Duration::from_secs_f64(self.opts.status_refresh_s);
        loop {
            let now = Instant::now();
            for dev in self.devices.iter() {
                let Some(status) = status_of.get(&dev.id) else {
                    debug!(device = %dev.id, "status_unavailable");
                    continue;
                };
                let state = status.state.as_str();
                let state_changed = last_state.get(&dev.id) != Some(&state);
                let stale = last_sent.get(&dev.id).is_none_or(|t| now.duration_since(*t) >= refresh);
                if !(state_changed || stale) {
                    continue;
                }
                if let Err(e) = self.sink.publish(&self.status_topic[&dev.id], &encode_status(&status), true) {
                    warn!(device = %dev.id, error = %e, "status_publish_failed");
                    continue;
                }
                if state_changed {
                    if let Some(old) = last_state.get(&dev.id) {
                        info!(device = %dev.id, old = %old, new = %state, "device_status_changed");
                    }
                }
                last_state.insert(dev.id.clone(), state);
                last_sent.insert(dev.id.clone(), now);
            }
            tokio::time::sleep(Duration::from_secs_f64(self.opts.status_check_s)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::{spawn, NorthHandle};
    use opentag_core::config::{DType, Tag};
    use opentag_core::health::{HealthStatus, State};
    use opentag_core::metrics::METRICS;
    use opentag_core::store::{DeviceWriter, TagStore};
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeSink {
        sent: Mutex<Vec<(String, Vec<u8>, bool)>>,
    }

    impl FakeSink {
        fn data(&self) -> Vec<String> {
            let sent = self.sent.lock().unwrap();
            sent.iter().filter(|m| m.0.ends_with("/data")).map(|m| String::from_utf8(m.1.clone()).unwrap()).collect()
        }
    }

    impl Sink for FakeSink {
        fn is_secure(&self) -> bool {
            false
        }
        fn publish(&self, topic: &str, payload: &[u8], retain: bool) -> Result<(), String> {
            self.sent.lock().unwrap().push((topic.into(), payload.to_vec(), retain));
            Ok(())
        }
    }

    fn dev(mode: PublishMode, deadband: f64) -> Device {
        let mut d = Device::new(
            "S/D",
            "S",
            "D",
            "modbus_tcp",
            "h",
            1,
            vec![Tag::new("A", "400001", DType::Float32), Tag::new("B", "400003", DType::Bool)],
        );
        d.publish.mode = mode;
        d.publish.deadband = deadband;
        d.publish.interval_ms = 100;
        d.publish.heartbeat_ms = 10_000;
        d
    }

    fn snap(a: Option<f64>, b: bool) -> Snapshot {
        let ts = Timestamp::utc(2026, 11, 16, 10, 0, 0).unwrap();
        let a = match a {
            Some(v) => TagValue::good(Value::Float(v), ts),
            None => TagValue::bad(Quality::BadComm, Some(ts)),
        };
        Snapshot::from_pairs("S/D", [("A", a), ("B", TagValue::good(Value::Bool(b), ts))])
    }

    fn write(w: &DeviceWriter, s: &Snapshot) {
        assert!(w.update(s.iter()));
    }

    struct Rig {
        store: Arc<TagStore>,
        writer: DeviceWriter,
        sink: Arc<FakeSink>,
        publisher: Arc<Publisher>,
        handle: NorthHandle,
    }

    fn rig(d: Device, capacity: usize, agent: &str, opts: PublisherOptions) -> Rig {
        let store = Arc::new(TagStore::with_options(capacity, None));
        let writer = store.register(&d);
        let sink = Arc::new(FakeSink::default());
        let publisher = Publisher::new(vec![d], sink.clone(), PayloadCfg::default(), opts, "opentag");
        let status = DeviceStatusReader::new(|_| Some(HealthStatus { state: State::Ok, last_good: None, errors: 0 }));
        let ctx = NorthContext::new(agent, store.reader(), status);
        let handle = spawn(Box::new(publisher.clone()), ctx);
        Rig { store, writer, sink, publisher, handle }
    }

    #[test]
    fn the_publisher_keeps_the_device_set_it_is_given_and_only_filters_it_when_it_must() {
        let sink: Arc<dyn Sink> = Arc::new(FakeSink::default());
        let make = |set: &Arc<Vec<Device>>| {
            Publisher::new(set.clone(), sink.clone(), PayloadCfg::default(), PublisherOptions::default(), "opentag")
        };
        // every device enabled: the publisher holds the caller's allocation, not a copy of every tag
        let set = Arc::new(vec![dev(PublishMode::Interval, 0.0)]);
        assert!(Arc::ptr_eq(&make(&set).devices, &set));
        // a disabled device is not published: the publisher holds a filtered copy and the caller's set is untouched
        let mut off = dev(PublishMode::Interval, 0.0);
        off.id = "S/OFF".into();
        off.name = "OFF".into();
        off.enabled = false;
        let mixed = Arc::new(vec![dev(PublishMode::Interval, 0.0), off]);
        let p = make(&mixed);
        assert_eq!(p.devices.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(), ["S/D"]);
        assert_eq!(mixed.len(), 2);
        // an owned list still works
        assert_eq!(
            Publisher::new(
                vec![dev(PublishMode::Interval, 0.0)],
                sink,
                PayloadCfg::default(),
                PublisherOptions::default(),
                "x"
            )
            .devices
            .len(),
            1
        );
    }

    #[test]
    fn change_rule() {
        let d = dev(PublishMode::OnChange, 0.5);
        assert!(!changed(&d, &snap(Some(1.0), true), &snap(Some(1.4), true), 4));
        assert!(changed(&d, &snap(Some(1.0), true), &snap(Some(1.6), true), 4));
        assert!(changed(&d, &snap(Some(1.0), true), &snap(None, true), 4));
        assert!(changed(&d, &snap(Some(1.0), true), &snap(Some(1.0), false), 4));
        assert!(!changed(&d, &snap(None, true), &snap(None, true), 4));
    }

    #[tokio::test(start_paused = true)]
    async fn interval_and_status_messages() {
        let r = rig(dev(PublishMode::Interval, 0.0), 64, "mqtt", PublisherOptions::default());
        tokio::time::sleep(Duration::from_millis(350)).await;
        // never read good: no data, but a retained status message
        {
            let sent = r.sink.sent.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0, "opentag/s/d/status");
            assert!(sent[0].2);
        }
        write(&r.writer, &snap(Some(2.5), true));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let data = r.sink.data();
        assert_eq!(data.len(), 3);
        assert!(data[0].contains("\"Data\":{\"A\":2.5,\"B\":true}"), "{}", data[0]);
        assert_eq!(r.publisher.data_published("S/D"), 3);
        r.handle.stop(Duration::from_secs(1)).await;
        assert_eq!(r.store.version("S/D"), 2);
    }

    /// `publish.enabled: false`: the values go another way, and the broker still learns how the device is.
    #[tokio::test(start_paused = true)]
    async fn a_device_that_does_not_publish_keeps_its_status_message() {
        for mode in [PublishMode::Interval, PublishMode::OnChange] {
            let mut d = dev(mode, 0.0);
            d.publish.enabled = false;
            let r = rig(d, 64, "mqtt", PublisherOptions::default());
            write(&r.writer, &snap(Some(2.5), true));
            tokio::time::sleep(Duration::from_secs(30)).await;
            assert_eq!(r.sink.data(), [""; 0]);
            assert_eq!(r.sink.sent.lock().unwrap()[0].0, "opentag/s/d/status");
            r.handle.stop(Duration::from_secs(1)).await;
        }
    }

    /// `publish.format: iotgw_json` (#170): the standard template on the same topic, schedule and status message.
    #[tokio::test(start_paused = true)]
    async fn iotgw_format_publishes_the_standard_template() {
        let mut d = dev(PublishMode::Interval, 0.0);
        d.publish.format = PublishFormat::IotgwJson;
        let r = rig(d, 64, "mqtt", PublisherOptions::default());
        write(&r.writer, &snap(None, true)); // A is bad, B good
        tokio::time::sleep(Duration::from_millis(150)).await;
        let data = r.sink.data();
        assert_eq!(data.len(), 1, "{data:?}");
        let v: serde_json::Value = serde_json::from_str(&data[0]).unwrap();
        assert!(v["timestamp"].as_i64().unwrap() > 1_700_000_000_000, "epoch ms: {v}");
        let values = v["values"].as_array().unwrap();
        let ids: Vec<&str> = values.iter().map(|e| e["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["S.D.A", "S.D.B"]);
        assert_eq!(
            (values[0]["q"].as_bool(), values[0]["v"].is_null()),
            (Some(false), true),
            "bad tag: q false, v null"
        );
        assert_eq!((values[1]["q"].as_bool(), values[1]["v"].as_bool()), (Some(true), Some(true)));
        assert_eq!(values[1]["t"], 1_794_823_200_000i64, "source_ts of the read, in ms");
        assert!(!data[0].contains("SubDeviceId") && !data[0].contains("DataValid"));
        r.handle.stop(Duration::from_secs(1)).await;
    }

    /// on_change wakes on the device's change batches, not on the poll timer.
    #[tokio::test(start_paused = true)]
    async fn on_change_is_woken_by_the_bus() {
        let opts = PublisherOptions { on_change_poll_s: 3600.0, ..PublisherOptions::default() };
        let r = rig(dev(PublishMode::OnChange, 0.5), 64, "mqtt", opts);
        tokio::time::sleep(Duration::from_millis(10)).await;
        write(&r.writer, &snap(Some(1.0), true));
        tokio::time::sleep(Duration::from_millis(10)).await;
        write(&r.writer, &snap(Some(1.2), true)); // inside the deadband
        tokio::time::sleep(Duration::from_millis(10)).await;
        write(&r.writer, &snap(Some(2.0), true));
        tokio::time::sleep(Duration::from_millis(10)).await;
        let data = r.sink.data();
        assert_eq!(data.len(), 2, "{data:?}");
        assert!(data[0].contains("\"A\":1.0") && data[1].contains("\"A\":2.0"), "{data:?}");
        r.handle.stop(Duration::from_secs(1)).await;
    }

    /// A publisher that falls behind the bus is told so, counts it, and resynchronises: it
    /// publishes the device's latest values from the store.
    #[tokio::test(start_paused = true)]
    async fn lagging_publisher_resyncs_from_the_store() {
        let opts = PublisherOptions { on_change_poll_s: 3600.0, ..PublisherOptions::default() };
        let r = rig(dev(PublishMode::OnChange, 0.0), 2, "lag-test", opts);
        tokio::time::sleep(Duration::from_millis(10)).await;
        let before = METRICS.north_lagged.with_label_values(&["lag-test"]).get();
        // The test task does not yield, so the publisher cannot keep up with 10 batches on a
        // bus of 2.
        for i in 1..=10 {
            write(&r.writer, &snap(Some(i as f64), i % 2 == 0));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(METRICS.north_lagged.with_label_values(&["lag-test"]).get() - before, 10);
        let data = r.sink.data();
        assert_eq!(data.len(), 1, "conflated to the latest value: {data:?}");
        assert!(data[0].contains("\"Data\":{\"A\":10.0,\"B\":true}"), "{}", data[0]);
        r.handle.stop(Duration::from_secs(1)).await;
    }
}
