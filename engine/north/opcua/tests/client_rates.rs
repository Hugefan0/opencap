//! What the server says of the intervals its clients ask for (#111, D-769): the fastest of a tag, for as long as the item lives.

mod common;

use std::sync::Arc;
use std::time::Duration;

use opcua::client::{DataChangeCallback, Session};
use opcua::types::{
    AttributeId, MonitoredItemCreateRequest, MonitoredItemModifyRequest, MonitoringMode, MonitoringParameters,
    TimestampsToReturn,
};

use common::*;
use opentag_core::client_rates::ClientRates;
use opentag_core::config::{Device, ScanMode};
use opentag_testkit::wait::eventually;

/// Tag `G.T0000` and `Raw` follow their clients, `G.T0001` has a rate of its own.
fn following() -> Device {
    let mut d = device(2);
    d.scan_mode = ScanMode::Client;
    d.tags[1].scan_ms = Some(1000);
    d
}

async fn serve(rates: &Arc<ClientRates>) -> Rig {
    rig_with(vec![following()], |c| c.max_session_timeout_s = 10, &|_| None, None, |n| n.with_client_rates(rates)).await
}

fn asked(rates: &ClientRates, tag: &str) -> Option<u32> {
    rates.fastest("SITE/PLC", &[tag.to_string()])[0]
}

async fn subscribe(s: &Session, publishing_ms: u64) -> u32 {
    let callback = DataChangeCallback::new(|_, _| {});
    s.create_subscription(Duration::from_millis(publishing_ms), 100, 10, 0, 0, true, callback).await.unwrap()
}

/// The id of a new item on `tag`.
async fn watch(s: &Session, sub: u32, tag: &str, ms: f64, mode: MonitoringMode) -> u32 {
    let request = MonitoredItemCreateRequest {
        item_to_monitor: rv(&nid(&format!("SITE.PLC.{tag}")), AttributeId::Value),
        monitoring_mode: mode,
        requested_parameters: MonitoringParameters { sampling_interval: ms, queue_size: 1, ..Default::default() },
    };
    let made = s.create_monitored_items(sub, TimestampsToReturn::Both, vec![request]).await.unwrap().remove(0);
    assert!(made.result.status_code.is_good());
    made.result.monitored_item_id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_fastest_client_counts_and_an_item_that_changes_or_goes_changes_the_rate() {
    let rates = ClientRates::new();
    let r = serve(&rates).await;
    let ((a, _ha), (b, _hb)) = (connect(r.port).await, connect(r.port).await);
    let (sa, sb) = (subscribe(&a, 100).await, subscribe(&b, 700).await);
    watch(&a, sa, "G.T0000", 2000.0, MonitoringMode::Reporting).await;
    assert_eq!(asked(&rates, "G.T0000"), Some(2000));
    let item = watch(&b, sb, "G.T0000", 500.0, MonitoringMode::Sampling).await;
    assert_eq!(asked(&rates, "G.T0000"), Some(500));
    // a tag with a rate of its own is not told to the engine
    watch(&b, sb, "G.T0001", 100.0, MonitoringMode::Reporting).await;
    assert_eq!((asked(&rates, "G.T0001"), rates.count()), (None, 1));

    let modify = |ms: f64| MonitoredItemModifyRequest {
        monitored_item_id: item,
        requested_parameters: MonitoringParameters { sampling_interval: ms, queue_size: 1, ..Default::default() },
    };
    b.modify_monitored_items(sb, TimestampsToReturn::Both, &[modify(300.0)]).await.unwrap();
    assert_eq!(asked(&rates, "G.T0000"), Some(300));
    // -1 is "with the subscription", whose publishing interval is 700
    b.modify_monitored_items(sb, TimestampsToReturn::Both, &[modify(-1.0)]).await.unwrap();
    assert_eq!(asked(&rates, "G.T0000"), Some(700));
    b.set_monitoring_mode(sb, MonitoringMode::Disabled, &[item]).await.unwrap();
    assert_eq!(asked(&rates, "G.T0000"), Some(2000), "an item that is disabled asks for nothing");
    b.set_monitoring_mode(sb, MonitoringMode::Reporting, &[item]).await.unwrap();
    assert_eq!(asked(&rates, "G.T0000"), Some(700));
    b.delete_monitored_items(sb, &[item]).await.unwrap();
    assert_eq!(asked(&rates, "G.T0000"), Some(2000));

    watch(&b, sb, "Raw", 400.0, MonitoringMode::Disabled).await;
    assert_eq!(asked(&rates, "Raw"), None);
    watch(&b, sb, "Raw", 400.0, MonitoringMode::Reporting).await;
    assert_eq!(asked(&rates, "Raw"), Some(400));
    b.delete_subscription(sb).await.unwrap();
    eventually("the requests of the deleted subscription to be gone", 30, || asked(&rates, "Raw").is_none()).await;
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_requests_go_with_the_session_with_the_connection_and_with_the_server() {
    let rates = ClientRates::new();
    let r = serve(&rates).await;
    let (a, _ha) = connect(r.port).await;
    let (b, hb) = connect(r.port).await;
    let (c, _hc) = connect(r.port).await;
    for (s, ms) in [(&a, 200.0), (&b, 400.0), (&c, 800.0)] {
        let sub = subscribe(s, 100).await;
        watch(s, sub, "Raw", ms, MonitoringMode::Reporting).await;
    }
    assert_eq!(asked(&rates, "Raw"), Some(200));
    a.disconnect().await.unwrap();
    eventually("the request of the closed session to be gone", 60, || asked(&rates, "Raw") == Some(400)).await;
    // the network goes: nothing is closed, the server finds out
    hb.abort();
    drop(b);
    eventually("the request of the lost connection to be gone", 100, || asked(&rates, "Raw") == Some(800)).await;
    assert_eq!(
        r.status.snapshot()["monitored_items"]["current"],
        1,
        "and it no longer counts as an item of the server"
    );
    r.stop().await;
    assert_eq!(rates.count(), 0, "nothing is left of a server that stopped");
}
