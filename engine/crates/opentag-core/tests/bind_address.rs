//! What the channel worker does for `params.bind_address` (D-781): a device whose local address is not on this computer is
//! not connected, `channel.bind_failed` says so once per outage, and the others go on. Drivers are not involved: their own
//! tests are in `opentag-drivers`.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use serde_json::json;

use opentag_core::config::{Channel, DType, Device, HostPort, Tag};
use opentag_core::driver::{Block, Driver, DriverError, DriverFactory, Plan, ReadResult};
use opentag_core::registry::plan_device;
use opentag_core::store::TagStore;
use opentag_core::worker::{ChannelWorker, WorkerOptions};
use opentag_testkit::log::capture;
use opentag_testkit::wait::eventually;

const PEER: &str = "192.0.2.50:502";

#[derive(Debug)]
struct One(Vec<String>);

impl Block for One {
    fn tags(&self) -> &[String] {
        &self.0
    }
    fn describe(&self) -> String {
        "fake".into()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct Connects {
    count: Arc<AtomicUsize>,
    connected: bool,
}

#[async_trait]
impl Driver for Connects {
    fn name(&self) -> &'static str {
        "fake"
    }
    fn plan(&self, _tags: &[&Tag]) -> Plan {
        Plan { blocks: vec![Arc::new(One(vec!["T".into()]))], invalid: Default::default() }
    }
    fn peer_address(&self) -> Option<SocketAddr> {
        self.connected.then(|| PEER.parse().unwrap())
    }
    async fn connect(&mut self) -> Result<(), DriverError> {
        self.count.fetch_add(1, Ordering::SeqCst);
        self.connected = true;
        Ok(())
    }
    async fn read(&mut self, _block: &dyn Block) -> ReadResult {
        Ok(Default::default())
    }
}

fn worker(channel: &str, bind: &str) -> (Arc<ChannelWorker>, Arc<AtomicUsize>, String) {
    worker_at(channel, bind, "plc.example.invalid", &[])
}

fn worker_at(channel: &str, bind: &str, host: &str, others: &[&str]) -> (Arc<ChannelWorker>, Arc<AtomicUsize>, String) {
    let id = format!("{channel}/D");
    let tags = vec![Tag::new("T", "a", DType::Int32)];
    let mut device = Device::new(&id, channel, "D", "fake", host, 502, tags);
    device.hosts = others.iter().map(|h| HostPort { host: h.to_string(), port: 502 }).collect();
    device.params.insert("bind_address".into(), json!(bind));
    let count = Arc::new(AtomicUsize::new(0));
    let connects = count.clone();
    let factory: DriverFactory =
        Arc::new(move |_| Ok(Box::new(Connects { count: connects.clone(), connected: false }) as Box<dyn Driver>));
    let plans = IndexMap::from([(id.clone(), Arc::new(plan_device(&device, &factory)))]);
    let options = WorkerOptions { backoff_base_s: 0.01, backoff_max_s: 0.02, ..WorkerOptions::default() };
    let channel = Channel::new(channel, vec![device]);
    (ChannelWorker::new(&channel, &plans, Arc::new(TagStore::new()), factory, options), count, id)
}

#[tokio::test]
async fn a_local_address_that_is_not_here_is_reported_once_and_nothing_is_connected() {
    let log = capture();
    let (bad, bad_connects, bad_id) = worker("Bad", "192.0.2.9");
    let (good, good_connects, good_id) = worker("Good", "127.0.0.1");

    for _ in 0..3 {
        let _ = bad.read_once(&bad_id).await;
        // past the backoff of the failed attempt
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    }
    good.read_once(&good_id).await.unwrap();

    assert_eq!(bad_connects.load(Ordering::SeqCst), 0, "the driver was never asked to connect");
    assert_eq!(good_connects.load(Ordering::SeqCst), 1, "the other channel connects");
    let failed = log.of("channel.bind_failed");
    assert_eq!(failed.len(), 1, "once per outage, not at each attempt: {failed:?}");
    let line = &failed[0];
    assert_eq!(
        (&line["level"], &line["channel"], &line["device"], &line["address"], &line["reason"]),
        (&json!("ERROR"), &json!("Bad"), &json!("Bad/D"), &json!("192.0.2.9"), &json!("unreachable"))
    );
    assert!(line["error"].as_str().unwrap().contains("not an address of this computer"), "{line}");
    let status = bad.device_status(&bad_id).unwrap();
    let why = status.last_error.unwrap();
    assert!(why.contains("cannot bind to the local address 192.0.2.9"), "{why}");
    assert_eq!(status.last_reason.as_deref(), Some("unreachable"));

    let connected = log.of("device.connected");
    assert_eq!(connected.len(), 1, "{connected:?}");
    assert_eq!((&connected[0]["device"], &connected[0]["address"]), (&json!("Good/D"), &json!(PEER)));
}

/// It is retried with the backoff: the poll loop keeps asking, and the line is not repeated.
#[tokio::test]
async fn the_poll_loop_retries_without_logging_each_attempt() {
    let log = capture();
    let (bad, connects, id) = worker("Away", "192.0.2.9");
    bad.start();
    let errors = || bad.device_status(&id).map_or(0, |s| s.errors);
    eventually("three attempts", 10, || errors() >= 3).await;
    bad.stop().await;
    assert_eq!(connects.load(Ordering::SeqCst), 0);
    assert_eq!(log.of("channel.bind_failed").len(), 1);
}

/// With other addresses (D-767) it is the one in use that has to go with the local address.
#[tokio::test]
async fn the_address_in_use_is_the_one_that_is_checked() {
    let (worker, connects, id) = worker_at("Paths", "127.0.0.1", "2001:db8::1", &["192.0.2.60"]);
    worker.start();
    eventually("a connect over the second address", 10, || connects.load(Ordering::SeqCst) == 1).await;
    assert_eq!(worker.device_status(&id).unwrap().path.unwrap().active, "192.0.2.60:502");
    worker.stop().await;
}
