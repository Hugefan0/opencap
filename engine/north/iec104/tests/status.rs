//! What the IEC 104 server reports about itself (`GET /api/v1/iec104-server/status`, D-610): that it listens and where, the
//! points it serves and the entries that did not resolve, the connections with their STARTDT state, the requests answered
//! and refused (the commands among them, counted on their own), the spontaneous ASDUs, the bytes, and why it failed to start.

mod rig;

use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use tokio_util::sync::CancellationToken;

use opencap_core::config::iec104_server::Iec104ServerCfg;
use opencap_core::health::{HealthStatus, State};
use opencap_core::store::TagStore;
use opencap_core::value::Value;
use opencap_north::plugin::{DeviceStatusReader, NorthContext, NorthPlugin};
use opencap_north_iec104::{Iec104North, Iec104Status};
use rig::*;

/// Wait until `f` holds: the server updates its status after it has answered, so a read right after a reply may be early.
async fn until(what: &str, f: impl Fn() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn gi(send: u16, recv: u16) -> Vec<u8> {
    i_frame(send, recv, "64 01 06 00 01 00 00 00 00 14")
}

#[tokio::test]
async fn the_status_says_it_listens_which_points_it_serves_and_which_it_could_not_resolve() {
    let r = rig(|_| {}).await;
    until("the server to listen", || r.status.core().running()).await;
    let v = r.status.snapshot();
    assert_eq!(
        (v["name"].clone(), v["enabled"].clone(), v["running"].clone()),
        (json!("iec104"), json!(true), json!(true))
    );
    assert_eq!(v["listen"], format!("127.0.0.1:{}", r.port));
    assert_eq!(v["common_address"], 1);
    assert_eq!(v["points"]["mapped"], 5);
    assert_eq!(v["points"]["unresolved"], 1);
    assert_eq!(
        v["points"]["unresolved_list"][0],
        json!({"tag": "SITE.PLC.Gone", "reason": "device SITE.PLC has no tag Gone"})
    );
    assert!(v["last_error"].is_null());
    assert_eq!(v["connections"]["current"], 0);
    let core = r.status.core().clone();
    r.stop().await;
    assert!(!core.running());
}

#[tokio::test]
async fn a_master_is_listed_with_its_startdt_state_and_its_requests_are_counted() {
    let r = rig(|_| {}).await;
    let mut c = Raw::connect(r.port).await;
    // connected, data transfer not started yet
    let core = r.status.core().clone();
    until("the connection", || core.connections() == 1).await;
    let v = r.status.snapshot();
    let conn = &v["connections"]["listed"][0];
    assert!(conn["peer"].as_str().is_some_and(|p| p.starts_with("127.0.0.1:")), "{conn}");
    assert_eq!(conn["started"], false);
    assert_eq!(v["data_transfer_started"], 0);

    c.send(&STARTDT_ACT).await;
    assert_eq!(c.frame().await, STARTDT_CON.to_vec());
    c.send(&gi(0, 0)).await;
    let _ = c.asdus(6).await;
    until("the interrogation to be counted", || core.answered() == 1).await;
    let v = r.status.snapshot();
    assert_eq!(v["connections"]["listed"][0]["started"], true, "STARTDT is confirmed");
    assert_eq!(v["data_transfer_started"], 1);
    assert_eq!(v["interrogations"], json!({"general": 1, "counter": 0}));
    assert_eq!(v["requests"], json!({"answered": 1, "refused": 0, "refused_commands": 0}));
    // the master's bytes: STARTDT act (6) and the interrogation I frame (16); ours: STARTDT con (6) and six I frames (16, 20, 18, 16, 16, 16)
    assert_eq!(v["connections"]["listed"][0]["bytes_in"], 22);
    assert_eq!(v["connections"]["listed"][0]["bytes_out"], 6 + 16 + 20 + 18 + 16 + 16 + 16);
    assert_eq!(v["asdus"]["out"], 6);
    assert_eq!(v["asdus"]["in"], 1);

    c.send(&STOPDT_ACT).await;
    assert_eq!(c.frame().await, STOPDT_CON.to_vec());
    until("STOPDT", || r.status.snapshot()["connections"]["listed"][0]["started"] == false).await;
    drop(c);
    until("the connection to leave", || core.connections() == 0).await;
    let v = r.status.snapshot();
    assert_eq!(v["connections"]["total"], 1);
    assert_eq!(v["data_transfer_started"], 0);
    assert_eq!(v["connections"]["listed"].as_array().unwrap().len(), 0);
    r.stop().await;
}

#[tokio::test]
async fn commands_are_refused_and_counted_on_their_own_and_a_negative_answer_is_a_refusal_but_not_a_command() {
    let r = rig(|_| {}).await;
    let mut c = Raw::started(r.port).await;
    // a single command (C_SC_NA_1), a set point (C_SE_NC_1), a clock synchronisation (C_CS_NA_1): commands
    c.send(&i_frame(0, 0, "2D 01 06 00 01 00 88 13 00 01")).await;
    c.send(&i_frame(1, 0, "32 01 06 00 01 00 88 13 00 00 00 80 3F 00")).await;
    c.send(&i_frame(2, 0, "67 01 06 00 01 00 00 00 00 DC 05 1E 0C 2F 06 1A")).await;
    // a type id the server does not know: refused, not a command; an interrogation of another station: a negative answer
    c.send(&i_frame(3, 0, "00 01 06 00 01 00 00 00 00 00")).await;
    c.send(&i_frame(4, 0, "64 01 06 00 09 00 00 00 00 14")).await;
    // a read of one object: answered
    c.send(&i_frame(5, 0, "66 01 05 00 01 00 E9 03 00")).await;
    let core = r.status.core().clone();
    until("six requests", || core.answered() + core.refused() == 6).await;
    let v = r.status.snapshot();
    assert_eq!(v["requests"], json!({"answered": 1, "refused": 5, "refused_commands": 3}));
    assert_eq!(v["unknown_types"], 1);
    assert_eq!(v["negative_confirmations"], 5);
    assert_eq!(v["reads"], 1);
    let conn = &v["connections"]["listed"][0];
    assert_eq!((conn["requests"].clone(), conn["refused_commands"].clone()), (json!(6), json!(3)));
    r.stop().await;
}

#[tokio::test]
async fn spontaneous_asdus_are_counted() {
    let r = rig(|_| {}).await;
    let mut c = Raw::started(r.port).await;
    // the station interrogation first (a started master does not need it to get changes, but the counts are cleaner)
    c.send(&gi(0, 0)).await;
    let _ = c.asdus(6).await;
    let core = r.status.core().clone();
    r.set("Temp", Value::Int(10));
    r.set("Run", Value::Bool(false));
    let got = c.asdus(2).await;
    assert!(got.iter().all(|a| a[2] & 0x3F == 3), "cause 3: {got:?}");
    until("two spontaneous ASDUs", || r.status.counters.spontaneous_asdus.load(Relaxed) >= 2).await;
    let v = r.status.snapshot();
    assert!(v["spontaneous"]["asdus"].as_u64().unwrap() >= 2, "{v}");
    assert!(v["spontaneous"]["objects"].as_u64().unwrap() >= 2);
    assert_eq!(v["spontaneous"]["dropped"], 0);
    assert_eq!(core.refused(), 0);
    r.stop().await;
}

#[tokio::test]
async fn a_link_error_is_the_last_error_and_names_the_master() {
    let r = rig(|_| {}).await;
    let mut c = Raw::connect(r.port).await;
    c.send(&gi(0, 0)).await; // an I frame before STARTDT: the connection is closed
    assert!(c.closed().await);
    let core = r.status.core().clone();
    until("the link error", || core.last_error().is_some()).await;
    let v = r.status.snapshot();
    assert!(v["last_error"].as_str().unwrap().starts_with("127.0.0.1:"), "{v}");
    assert_eq!(v["link_errors"], 1);
    assert!(v["last_error_at"].is_string());
    r.stop().await;
}

#[tokio::test]
async fn a_connection_over_the_limit_is_turned_away_and_never_accepted() {
    let r = rig(|c| c.max_connections = 1).await;
    let _first = Raw::started(r.port).await;
    let mut second = Raw::connect(r.port).await;
    second.try_send(&STARTDT_ACT).await;
    assert!(second.closed().await);
    let v = r.status.snapshot();
    assert_eq!((v["connections"]["current"].clone(), v["connections"]["turned_away"].clone()), (json!(1), json!(1)));
    assert_eq!(v["connections"]["total"], 1);
    r.stop().await;
}

#[tokio::test]
async fn a_server_that_cannot_bind_says_why_and_is_not_running() {
    let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = taken.local_addr().unwrap().port();
    let mut cfg: Iec104ServerCfg = serde_json::from_value(json!({"enabled": true, "port": port})).unwrap();
    cfg.map = base_cfg().map;
    let north = Iec104North::new(cfg, &[device()]).unwrap();
    let status = north.status();
    let store = Arc::new(TagStore::with_options(64, None));
    let st = DeviceStatusReader::new(|_| Some(HealthStatus { state: State::Ok, last_good: None, errors: 0 }));
    let mut ctx = NorthContext::new("iec104", store.reader(), st);
    ctx.shutdown = CancellationToken::new();
    let err = Box::new(north).run(ctx).await.unwrap_err().to_string();
    assert!(err.contains("cannot listen"), "{err}");
    let v = status.snapshot();
    assert_eq!(v["running"], false);
    assert!(v["last_error"].as_str().unwrap().contains(&format!("127.0.0.1:{port}")), "{v}");
    assert_eq!(v["points"]["mapped"], 5);
}

#[tokio::test]
async fn a_status_made_for_a_server_that_is_off_has_the_settings_and_zeros() {
    let cfg: Iec104ServerCfg = serde_json::from_value(json!({"enabled": false, "port": 12404})).unwrap();
    let status = Iec104Status::new(&cfg);
    let v = status.snapshot();
    assert_eq!(
        (v["enabled"].clone(), v["running"].clone(), v["port"].clone()),
        (json!(false), json!(false), json!(12404))
    );
    assert_eq!(v["requests"], json!({"answered": 0, "refused": 0, "refused_commands": 0}));
    assert_eq!(v["interrogations"], json!({"general": 0, "counter": 0}));
}
