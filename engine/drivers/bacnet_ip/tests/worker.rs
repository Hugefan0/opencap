//! The driver under the engine's channel worker, where qualities are also judged by age (ADR-0006).

use std::sync::Arc;
use std::time::Duration;

use opentag_bacnet::names;
use opentag_core::config::{Channel, DType, Device, Tag};
use opentag_core::driver::{Driver, DriverFactory};
use opentag_core::registry::plan_device;
use opentag_core::store::{Change, TagStore};
use opentag_core::value::Quality;
use opentag_core::worker::{ChannelWorker, WorkerOptions};
use opentag_driver_bacnet_ip::BacnetDriver;
use opentag_testkit::{BacnetOptions, BacnetSim};

/// A subscribed value that does not change keeps the time of its last notification as `source_ts`, far older than
/// three scans: it is read good at every scan all the same, so it must never be expired to stale.
#[tokio::test(flavor = "multi_thread")]
async fn a_quiet_cov_value_is_not_stale() {
    let sim = BacnetSim::start(BacnetOptions::default()).await.unwrap();
    sim.analog(names::ANALOG_INPUT, 1, "ZoneTemp", 21.5, 62);
    let tags = vec![Tag::new("t", "AI:1 COV", DType::Float32)];
    let mut device = Device::new("S/D", "S", "D", "bacnet_ip", "127.0.0.1", i64::from(sim.port()), tags);
    (device.scan_ms, device.min_scan_ms, device.timeout_ms) = (100, 100, 400);
    let factory: DriverFactory = Arc::new(|d| Ok(Box::new(BacnetDriver::new(d)?) as Box<dyn Driver>));
    let plans = [(device.id.clone(), Arc::new(plan_device(&device, &factory)))].into_iter().collect();
    let channel = Channel { name: "S".into(), enabled: true, description: None, devices: vec![device] };
    let store = Arc::new(TagStore::new());
    let worker = ChannelWorker::new(&channel, &plans, store.clone(), factory, WorkerOptions::default());
    let mut events = store.subscribe("test");
    worker.start();
    let quality = || store.get("S/D", "t").map(|v| v.quality);
    for _ in 0..100 {
        if quality() == Some(Quality::Good) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(quality(), Some(Quality::Good));
    while events.try_recv().is_ok() {}
    // many times three scans, and several rounds of the expiry task
    tokio::time::sleep(Duration::from_millis(1500)).await;
    while let Ok(change) = events.try_recv() {
        if let Change::Batch(batch) = change {
            assert!(batch.changes.iter().all(|c| c.1.quality == Quality::Good), "{:?}", batch.changes);
        }
    }
    assert_eq!(quality(), Some(Quality::Good));
    assert_eq!(sim.counters().subscribe, 1);
    assert_eq!(sim.counters().read_property_multiple + sim.counters().read_property, 0, "nothing was polled");
    worker.stop().await;
}
