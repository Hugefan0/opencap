//! The protocol trace (#137, D-783) against a real client session: what each request leaves behind, what is never
//! recorded, and that nothing is recorded while no trace runs. It has a binary of its own: the trace and the subscriber
//! it listens on are those of the process.

mod common;

use std::time::Duration;

use common::*;
use opcua::client::{DataChangeCallback, IdentityToken};
use opcua::types::{
    AttributeId, BrowseDescription, BrowseDirection, MonitoredItemCreateRequest, NodeClassMask, ReferenceTypeId,
    TimestampsToReturn, Variant, WriteValue,
};
use opentag_north_opcua::trace::{self, TraceOptions};
use serde_json::Value;
use tracing_subscriber::layer::SubscriberExt;

fn entries() -> Vec<Value> {
    trace::global().read(0, 10_000)["items"].as_array().unwrap().clone()
}

/// The entry of `service`, waited for: an entry is made when the server is done with the request.
async fn entry(service: &str) -> Value {
    for _ in 0..500 {
        // the client reads nodes of the server's own namespace on its own: those Reads name none of the tag nodes
        let wanted = |e: &Value| e["service"] == service && (service != "Read" || e.get("nodes").is_some());
        if let Some(found) = entries().into_iter().find(wanted) {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no entry of {service}: {:#?}", entries());
}

fn browse_of(path: &str) -> BrowseDescription {
    BrowseDescription {
        node_id: nid(path),
        browse_direction: BrowseDirection::Forward,
        reference_type_id: ReferenceTypeId::HierarchicalReferences.into(),
        include_subtypes: true,
        node_class_mask: NodeClassMask::all().bits(),
        result_mask: 63,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_leaves_an_entry_for_each_request_while_a_trace_runs() {
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(trace::layer())).unwrap();
    let env = |name: &str| match name {
        "OPC_U" => Some("operator".to_string()),
        "OPC_P" => Some("s3cret-pw".to_string()),
        _ => None,
    };
    let r = rig_env(
        20,
        |c| {
            c.username_env = Some("OPC_U".into());
            c.password_env = Some("OPC_P".into());
        },
        &env,
    )
    .await;

    // off: a whole session leaves nothing
    let (session, events) = connect(r.port).await;
    read_attr(&session, &nid("SITE.PLC.Level"), AttributeId::Value).await;
    session.disconnect().await.unwrap();
    events.abort();
    assert!(entries().is_empty(), "nothing while no trace runs");

    trace::global().start(TraceOptions { max_nodes: 3, ..TraceOptions::default() }, "ada").unwrap();
    let (session, events) = connect(r.port).await;
    let create = entry("CreateSession").await;
    assert_eq!(create["status"], "Good", "{create}");
    let number = create["session"].as_u64().unwrap();
    let activate = entry("ActivateSession").await;
    assert_eq!((activate["status"].as_str(), activate["user"].as_str()), (Some("Good"), Some("ANONYMOUS")));
    assert_eq!(activate["session"], number);

    session.browse(&[browse_of("SITE.PLC")], 0, None).await.unwrap();
    let browse = entry("Browse").await;
    assert_eq!((browse["status"].as_str(), browse["session"].as_u64()), (Some("Good"), Some(number)), "{browse}");
    assert_eq!(browse["nodes"][0]["node"], "ns=2;s=SITE.PLC");
    assert!(browse["duration_ms"].as_f64().is_some() && browse["request_handle"].is_u64(), "{browse}");

    let ids: Vec<_> = (0..5).map(|i| rv(&nid(&format!("SITE.PLC.G.T{i:04}")), AttributeId::Value)).collect();
    session.read(&ids, TimestampsToReturn::Both, 0.0).await.unwrap();
    let read = entry("Read").await;
    assert_eq!(read["node_count"], 5, "{read}");
    assert_eq!(read["nodes"].as_array().unwrap().len(), 3, "cut to max_nodes");
    assert!(read["nodes"][0]["status"].is_string() && read["nodes"][0].get("value").is_none(), "no values: {read}");
    assert_eq!(read["user"], "ANONYMOUS");

    let sub = session
        .create_subscription(Duration::from_millis(100), 100, 10, 0, 0, true, DataChangeCallback::new(|_, _| {}))
        .await
        .unwrap();
    assert_eq!(entry("CreateSubscription").await["status"], "Good");
    let item = MonitoredItemCreateRequest::from(nid("SITE.PLC.Level"));
    session.create_monitored_items(sub, TimestampsToReturn::Both, vec![item]).await.unwrap();
    let items = entry("CreateMonitoredItems").await;
    assert_eq!(items["nodes"][0]["node"], "ns=2;s=SITE.PLC.Level", "{items}");
    assert_eq!(items["nodes"][0]["status"], "Good");
    let publish = entry("Publish").await;
    assert!(publish["duration_ms"].is_null() && publish["status"].is_null(), "{publish}");
    assert_eq!(publish["note"], "the answer to a Publish is not visible");

    session.delete_subscription(sub).await.unwrap();
    let deleted = entry("DeleteSubscriptions").await;
    assert_eq!(deleted["status"], "Good", "{deleted}");
    assert_eq!(deleted["nodes"][0]["node"], "ns=2;s=SITE.PLC.Level", "{deleted}");
    session.disconnect().await.unwrap();
    events.abort();
    assert_eq!(entry("CloseSession").await["status"], "Good");
    let stopped = trace::global().stop();
    assert_eq!(stopped["running"], false);
    assert!(entries().iter().all(|e| e["source"] == "north.opcua_server.trace"));

    // values only when asked for, and never a password; a refused login and a refused write say why
    trace::global().start(TraceOptions { include_values: true, ..TraceOptions::default() }, "ada").unwrap();
    assert!(try_connect_as(r.port, IdentityToken::UserName("operator".into(), "wr0ng-pw".into())).await.is_err());
    let refused = entry("ActivateSession").await;
    assert_eq!(refused["user"], "operator", "{refused}");
    assert!(refused["status"].as_str().unwrap().starts_with("Bad"), "{refused}");
    trace::global().stop();

    trace::global().start(TraceOptions { include_values: true, ..TraceOptions::default() }, "ada").unwrap();
    let identity = IdentityToken::UserName("operator".into(), "s3cret-pw".into());
    let (session, events) = try_connect_as(r.port, identity).await.unwrap();
    let both = [rv(&nid("SITE.PLC.Level"), AttributeId::DisplayName), rv(&nid("SITE.PLC.Raw"), AttributeId::Value)];
    let got = session.read(&both, TimestampsToReturn::Both, 0.0).await.unwrap();
    assert_eq!(got[1].value, Some(Variant::from(-4i16)), "the answer is the one without a trace");
    let read = entry("Read").await;
    assert_eq!(read["user"], "operator");
    assert!(read["nodes"][1]["value"].as_str().unwrap().contains("-4"), "{read}");
    assert!(read["nodes"][0].get("value").is_none() || read["nodes"][0]["value"].is_string());
    let write = WriteValue {
        node_id: nid("SITE.PLC.Raw"),
        attribute_id: AttributeId::Value as u32,
        value: Variant::from(7i16).into(),
        ..Default::default()
    };
    session.write(&[write]).await.unwrap();
    let write = entry("Write").await;
    assert_eq!(write["nodes"][0]["status"], "BadNotWritable", "{write}");
    assert!(write["nodes"][0]["value"].as_str().unwrap().contains('7'), "{write}");
    session.disconnect().await.unwrap();
    events.abort();
    let all = serde_json::to_string(&entries()).unwrap();
    assert!(!all.contains("s3cret-pw") && !all.contains("wr0ng-pw"), "a password in the trace");
    trace::global().stop();
    r.stop().await;
}

/// The overhead of a running trace on Read, written into D-783:
/// `cargo test --release -p opentag-north-opcua --test trace read_overhead -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn read_overhead() {
    let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry().with(trace::layer()));
    let r = rig(1000, |_| {}).await;
    let (session, events) = connect(r.port).await;
    for (nodes, reads) in [(1usize, 5000usize), (100, 2000), (1000, 500)] {
        let ids: Vec<_> = (0..nodes).map(|i| rv(&nid(&format!("SITE.PLC.G.T{i:04}")), AttributeId::Value)).collect();
        let cases = [
            ("off", None),
            ("on", Some(TraceOptions { max_entries_per_s: 5000, ..TraceOptions::default() })),
            (
                "on, values",
                Some(TraceOptions { max_entries_per_s: 5000, include_values: true, ..TraceOptions::default() }),
            ),
        ];
        // seven rounds, the best of each: the machine is shared
        let mut best = [f64::MAX; 3];
        for _ in 0..7 {
            for (case, (_, options)) in cases.iter().enumerate() {
                if let Some(options) = options {
                    trace::global().start(*options, "bench").unwrap();
                }
                let started = std::time::Instant::now();
                for _ in 0..reads {
                    session.read(&ids, TimestampsToReturn::Both, 0.0).await.unwrap();
                }
                best[case] = best[case].min(started.elapsed().as_secs_f64() * 1e6 / reads as f64);
                trace::global().stop();
            }
        }
        for (case, (name, _)) in cases.iter().enumerate() {
            println!(
                "Read of {nodes} nodes, trace {name}: {:.1} us ({:+.1}%)",
                best[case],
                (best[case] / best[0] - 1.0) * 100.0
            );
        }
    }
    session.disconnect().await.unwrap();
    events.abort();
    r.stop().await;
}
