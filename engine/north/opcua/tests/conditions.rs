//! OPC UA Alarms and Conditions (D-582): the alarms of the node as `AlarmConditionType` events on the Server object and on
//! the device folder, `ConditionRefresh` for a client that connects after an alarm went active, and the methods that would
//! change a condition refused. The client is async-opcua's (`milo_client.rs` runs Milo's against the same server).

mod common;

use std::time::Duration;

use opcua::client::{EventCallback, Session};
use opcua::types::{
    AttributeId, ContentFilter, EventFilter, ExtensionObject, LocalizedText, MethodId, MonitoredItemCreateRequest,
    MonitoringMode, MonitoringParameters, NodeId, NumericRange, ObjectId, ObjectTypeId, QualifiedName, ReadValueId,
    SimpleAttributeOperand, StatusCode, TimestampsToReturn, Variant,
};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

use opencap_alarms::{AlarmState, Record};
use opencap_core::value::{TagValue, Value};

use common::*;

/// What the tests select, and where each field is in an event.
const SELECT: [(ObjectTypeId, &str); 13] = [
    (ObjectTypeId::BaseEventType, "EventId"),
    (ObjectTypeId::BaseEventType, "EventType"),
    (ObjectTypeId::BaseEventType, "SourceNode"),
    (ObjectTypeId::BaseEventType, "SourceName"),
    (ObjectTypeId::BaseEventType, "Message"),
    (ObjectTypeId::BaseEventType, "Severity"),
    (ObjectTypeId::ConditionType, "ConditionName"),
    (ObjectTypeId::ConditionType, "Retain"),
    (ObjectTypeId::AlarmConditionType, "ActiveState/Id"),
    (ObjectTypeId::AcknowledgeableConditionType, "AckedState/Id"),
    (ObjectTypeId::ConditionType, "ClientUserId"),
    (ObjectTypeId::BaseEventType, "Time"),
    (ObjectTypeId::ConditionType, "ConditionId"),
];

fn select_clauses() -> Vec<SimpleAttributeOperand> {
    SELECT
        .iter()
        .map(|(ty, path)| {
            if *path == "ConditionId" {
                // the NodeId of the condition: the attribute NodeId of the event itself
                SimpleAttributeOperand {
                    type_definition_id: (*ty).into(),
                    browse_path: Some(Vec::new()),
                    attribute_id: AttributeId::NodeId as u32,
                    index_range: NumericRange::None,
                }
            } else {
                SimpleAttributeOperand {
                    type_definition_id: (*ty).into(),
                    browse_path: Some(path.split('/').map(|n| QualifiedName::new(0, n)).collect()),
                    attribute_id: AttributeId::Value as u32,
                    index_range: NumericRange::None,
                }
            }
        })
        .collect()
}

/// One event as the client got it: the selected fields by name.
#[derive(Debug)]
struct Ev(Vec<Variant>);

impl Ev {
    fn get(&self, name: &str) -> &Variant {
        let at = SELECT.iter().position(|(_, n)| *n == name).unwrap();
        &self.0[at]
    }

    fn event_type(&self) -> NodeId {
        match self.get("EventType") {
            Variant::NodeId(id) => (**id).clone(),
            other => panic!("EventType is {other:?}"),
        }
    }

    fn flag(&self, name: &str) -> Option<bool> {
        match self.get(name) {
            Variant::Boolean(b) => Some(*b),
            _ => None,
        }
    }

    fn text(&self, name: &str) -> String {
        match self.get(name) {
            Variant::String(s) => s.as_ref().to_string(),
            Variant::LocalizedText(t) => t.text.as_ref().to_string(),
            other => panic!("{name} is {other:?}"),
        }
    }

    fn condition(&self) -> String {
        self.text("ConditionName")
    }
}

/// A subscription with one event monitored item on `notifier`; the events arrive on the channel.
async fn watch(s: &Session, notifier: &NodeId, queue: u32) -> (u32, u32, UnboundedReceiver<Ev>) {
    let (tx, rx) = unbounded_channel();
    let sub = s
        .create_subscription(
            Duration::from_millis(100),
            100,
            10,
            0,
            0,
            true,
            EventCallback::new(move |fields, _| {
                if let Some(f) = fields {
                    let _ = tx.send(Ev(f));
                }
            }),
        )
        .await
        .unwrap();
    let filter = EventFilter { select_clauses: Some(select_clauses()), where_clause: ContentFilter::default() };
    let request = MonitoredItemCreateRequest {
        item_to_monitor: ReadValueId {
            node_id: notifier.clone(),
            attribute_id: AttributeId::EventNotifier as u32,
            ..Default::default()
        },
        monitoring_mode: MonitoringMode::Reporting,
        requested_parameters: MonitoringParameters {
            client_handle: 1,
            sampling_interval: 0.0,
            filter: ExtensionObject::from_message(filter),
            queue_size: queue,
            discard_oldest: true,
        },
    };
    let made = s.create_monitored_items(sub, TimestampsToReturn::Both, vec![request]).await.unwrap();
    assert!(made[0].result.status_code.is_good(), "event item on {notifier}: {}", made[0].result.status_code);
    (sub, made[0].result.monitored_item_id, rx)
}

async fn next(rx: &mut UnboundedReceiver<Ev>) -> Ev {
    tokio::time::timeout(Duration::from_secs(15), rx.recv()).await.expect("an event").expect("the channel is open")
}

async fn quiet(rx: &mut UnboundedReceiver<Ev>, why: &str) {
    tokio::time::sleep(Duration::from_millis(700)).await;
    if let Ok(e) = rx.try_recv() {
        panic!("an event arrived {why}: {e:?}");
    }
}

fn server() -> NodeId {
    ObjectId::Server.into()
}

async fn call(s: &Session, method: MethodId, object: NodeId, args: Vec<Variant>) -> StatusCode {
    s.call_one((object, NodeId::from(method), Some(args))).await.unwrap().status_code
}

fn alarm_type() -> NodeId {
    ObjectTypeId::AlarmConditionType.into()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_alarm_is_an_event_when_it_goes_active_is_acknowledged_and_is_cleared() {
    let dir = Dir::new("live");
    let service = open_alarms(&dir, 1);
    let r = rig_full(1, |_| {}, &|_| None, Some(service.clone())).await;
    let (s, _h) = connect(r.port).await;
    let (_, _, mut on_server) = watch(&s, &server(), 100).await;
    let (_, _, mut on_device) = watch(&s, &nid("SITE.PLC"), 100).await;
    quiet(&mut on_server, "before any alarm").await;

    level(&service, 50.0, 1);
    quiet(&mut on_server, "for a value inside the limit").await;
    level(&service, 85.0, 2);
    for rx in [&mut on_server, &mut on_device] {
        let e = next(rx).await;
        assert_eq!(e.event_type(), alarm_type());
        assert_eq!(e.condition(), "level:hi");
        assert_eq!(e.flag("Retain"), Some(true));
        assert_eq!(e.flag("ActiveState/Id"), Some(true));
        assert_eq!(e.flag("AckedState/Id"), Some(false));
        assert_eq!(e.text("SourceName"), "SITE/PLC/Level");
        assert_eq!(e.get("SourceNode"), &Variant::from(nid("SITE.PLC.Level")));
        assert_eq!(e.get("Severity"), &Variant::from(700u16));
        assert_eq!(e.get("ConditionId"), &Variant::from(NodeId::new(2, "Alarms.level:hi")));
        assert_eq!(e.text("Message"), "Level HI limit 80");
        assert!(matches!(e.get("EventId"), Variant::ByteString(b) if b.value.as_ref().is_some_and(|v| v.len() == 16)));
    }

    // acknowledged on the alarm page or the API: the event says so, still retained, still active
    ack(&service, "level:hi", 3);
    let e = next(&mut on_server).await;
    assert_eq!(
        (e.flag("Retain"), e.flag("ActiveState/Id"), e.flag("AckedState/Id")),
        (Some(true), Some(true), Some(true))
    );
    assert_eq!(e.text("ClientUserId"), "operator1");
    assert!(e.text("Message").ends_with("(acknowledged by operator1)"), "{}", e.text("Message"));

    // cleared after the acknowledgement: nothing left to see, the client may drop it
    level(&service, 10.0, 4);
    let e = next(&mut on_server).await;
    assert_eq!(
        (e.flag("Retain"), e.flag("ActiveState/Id"), e.flag("AckedState/Id")),
        (Some(false), Some(false), Some(true))
    );

    // raised again and cleared before anybody acknowledged: retained, no longer active
    level(&service, 90.0, 5);
    assert_eq!(next(&mut on_server).await.flag("Retain"), Some(true));
    level(&service, 10.0, 6);
    let e = next(&mut on_server).await;
    assert_eq!(
        (e.flag("Retain"), e.flag("ActiveState/Id"), e.flag("AckedState/Id")),
        (Some(true), Some(false), Some(false))
    );
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_connects_after_the_alarm_went_active_gets_it_from_condition_refresh() {
    let dir = Dir::new("refresh");
    let service = open_alarms(&dir, 1);
    let r = rig_full(1, |_| {}, &|_| None, Some(service.clone())).await;
    // the alarm is active (and acknowledged, which a client would see as AckedState) before anybody looks
    level(&service, 85.0, 1);
    ack(&service, "level:hi", 2);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let (s, _h) = connect(r.port).await;
    let (sub, item, mut on_server) = watch(&s, &server(), 100).await;
    let (sub_device, _, mut on_device) = watch(&s, &nid("SITE.PLC"), 100).await;
    quiet(&mut on_server, "without a refresh: the alarm went active before this client came").await;

    let status = call(
        &s,
        MethodId::ConditionType_ConditionRefresh,
        ObjectTypeId::ConditionType.into(),
        vec![Variant::from(sub)],
    )
    .await;
    assert_eq!(status, StatusCode::Good);
    let start = next(&mut on_server).await;
    assert_eq!(start.event_type(), NodeId::from(ObjectTypeId::RefreshStartEventType));
    let alarm = next(&mut on_server).await;
    assert_eq!(alarm.event_type(), alarm_type());
    assert_eq!((alarm.condition(), alarm.flag("Retain")), ("level:hi".to_string(), Some(true)));
    assert_eq!((alarm.flag("ActiveState/Id"), alarm.flag("AckedState/Id")), (Some(true), Some(true)));
    let end = next(&mut on_server).await;
    assert_eq!(end.event_type(), NodeId::from(ObjectTypeId::RefreshEndEventType));
    quiet(&mut on_server, "after the refresh ended").await;
    quiet(&mut on_device, "on the other subscription, which did not ask").await;

    // the refresh of one subscription is for that subscription: the one on the device folder asks for itself
    let status = call(
        &s,
        MethodId::ConditionType_ConditionRefresh,
        ObjectTypeId::ConditionType.into(),
        vec![Variant::from(sub_device)],
    )
    .await;
    assert_eq!(status, StatusCode::Good);
    let kinds = [next(&mut on_device).await, next(&mut on_device).await, next(&mut on_device).await];
    let kinds: Vec<NodeId> = kinds.iter().map(Ev::event_type).collect();
    assert_eq!(
        kinds,
        [ObjectTypeId::RefreshStartEventType.into(), alarm_type(), ObjectTypeId::RefreshEndEventType.into()]
    );
    quiet(&mut on_server, "the first subscription did not ask the second time").await;

    // ConditionRefresh2 names the monitored item as well
    let args = vec![Variant::from(sub), Variant::from(item)];
    assert_eq!(
        call(&s, MethodId::ConditionType_ConditionRefresh2, ObjectTypeId::ConditionType.into(), args).await,
        StatusCode::Good
    );
    let kinds = [next(&mut on_server).await, next(&mut on_server).await, next(&mut on_server).await];
    assert_eq!(kinds[1].condition(), "level:hi");
    let args = vec![Variant::from(sub), Variant::from(item + 99)];
    assert_eq!(
        call(&s, MethodId::ConditionType_ConditionRefresh2, ObjectTypeId::ConditionType.into(), args).await,
        StatusCode::BadMonitoredItemIdInvalid
    );

    // a subscription that is not this session's, a call on the wrong object, wrong arguments
    let other = call(
        &s,
        MethodId::ConditionType_ConditionRefresh,
        ObjectTypeId::ConditionType.into(),
        vec![Variant::from(sub + 1000)],
    )
    .await;
    assert_eq!(other, StatusCode::BadSubscriptionIdInvalid);
    assert_eq!(
        call(&s, MethodId::ConditionType_ConditionRefresh, server(), vec![Variant::from(sub)]).await,
        StatusCode::BadNodeIdInvalid
    );
    assert_eq!(
        call(&s, MethodId::ConditionType_ConditionRefresh, ObjectTypeId::ConditionType.into(), vec![]).await,
        StatusCode::BadArgumentsMissing
    );
    let (s2, _h2) = connect(r.port).await;
    assert_eq!(
        call(
            &s2,
            MethodId::ConditionType_ConditionRefresh,
            ObjectTypeId::ConditionType.into(),
            vec![Variant::from(sub)]
        )
        .await,
        StatusCode::BadSubscriptionIdInvalid,
        "another session's subscription"
    );
    // a refresh later shows the state as it is by then
    level(&service, 10.0, 8);
    assert_eq!(next(&mut on_server).await.flag("Retain"), Some(false));
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refresh_of_more_conditions_than_the_queue_holds_delivers_every_one_of_them() {
    const N: usize = 150;
    let dir = Dir::new("many");
    let service = open_alarms(&dir, N);
    let r = rig_full(N, |_| {}, &|_| None, Some(service.clone())).await;
    let values: Vec<TagValue> = (0..N).map(|_| TagValue::good(Value::Float(90.0), at(1).utc)).collect();
    let names: Vec<String> = (0..N).map(|i| format!("G.T{i:04}")).collect();
    service.observe("SITE/PLC", names.iter().map(String::as_str).zip(values.iter()), at(1));
    assert_eq!(service.standing().len(), N);

    let (s, _h) = connect(r.port).await;
    // a queue of 20: the refresh has to wait for the client to take what it was given
    let (sub, _, mut rx) = watch(&s, &server(), 20).await;
    assert_eq!(
        call(
            &s,
            MethodId::ConditionType_ConditionRefresh,
            ObjectTypeId::ConditionType.into(),
            vec![Variant::from(sub)]
        )
        .await,
        StatusCode::Good
    );
    let mut seen = Vec::new();
    loop {
        let e = next(&mut rx).await;
        let end = e.event_type() == ObjectTypeId::RefreshEndEventType;
        seen.push(e);
        if end {
            break;
        }
    }
    assert_eq!(seen.len(), N + 2, "the start event, every condition, the end event");
    assert_eq!(seen[0].event_type(), NodeId::from(ObjectTypeId::RefreshStartEventType));
    let mut names: Vec<String> = seen[1..=N].iter().map(Ev::condition).collect();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), N, "each condition once");
    assert!(seen[1..=N].iter().all(|e| e.flag("Retain") == Some(true) && e.flag("ActiveState/Id") == Some(true)));
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_methods_that_would_change_a_condition_are_refused_and_change_nothing() {
    let dir = Dir::new("refused");
    let service = open_alarms(&dir, 1);
    let r = rig_full(1, |_| {}, &|_| None, Some(service.clone())).await;
    let (s, _h) = connect(r.port).await;
    let (_, _, mut rx) = watch(&s, &server(), 100).await;
    level(&service, 85.0, 1);
    let e = next(&mut rx).await;
    let condition = NodeId::new(2, "Alarms.level:hi");
    let event_id = match e.get("EventId") {
        Variant::ByteString(b) => Variant::from(b.clone()),
        other => panic!("{other:?}"),
    };
    let comment = Variant::from(LocalizedText::new("en", "I am looking at it"));
    let refused = [
        (MethodId::AcknowledgeableConditionType_Acknowledge, vec![event_id.clone(), comment.clone()]),
        (MethodId::AcknowledgeableConditionType_Confirm, vec![event_id.clone(), comment.clone()]),
        (MethodId::ConditionType_AddComment, vec![event_id, comment]),
        (MethodId::ConditionType_Enable, vec![]),
        (MethodId::ConditionType_Disable, vec![]),
    ];
    for (method, args) in refused {
        assert_eq!(call(&s, method, condition.clone(), args).await, StatusCode::BadUserAccessDenied, "{method:?}");
    }
    assert_eq!(service.standing()[0].state, AlarmState::Active, "nothing was acknowledged");
    quiet(&mut rx, "after refused methods").await;
    // the stack's own methods of the core namespace still work through the wrapper
    let sub_items = s
        .call_one((server(), NodeId::from(MethodId::Server_GetMonitoredItems), Some(vec![Variant::from(1u32)])))
        .await
        .unwrap();
    assert!(
        sub_items.status_code.is_good() || sub_items.status_code == StatusCode::BadSubscriptionIdInvalid,
        "{}",
        sub_items.status_code
    );
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_state_copied_in_on_a_standby_node_is_caught_up_and_a_node_without_notifier_bits_refuses_events() {
    let dir = Dir::new("standby");
    let service = open_alarms(&dir, 1);
    let r = rig_full(1, |_| {}, &|_| None, Some(service.clone())).await;
    let (s, _h) = connect(r.port).await;
    let (_, _, mut rx) = watch(&s, &server(), 100).await;

    // the standby takes the active node's state (no rows are written): the check of the retained table finds it
    let copy = Record {
        key: "level:hi".into(),
        alarm: "level".into(),
        condition: opencap_core::config::alarms::ConditionKind::Hi,
        tag: "SITE/PLC/Level".into(),
        state: AlarmState::Active,
        severity: 700,
        message: "LEVEL HI limit 80".into(),
        value: serde_json::json!(85.0),
        quality: "good".into(),
        occurrence: 1,
        active_since: Some("2026-12-03T10:00:01.000Z".into()),
        cleared_at: None,
        ack_by: None,
        ack_at: None,
        comment: None,
        last_change: "2026-12-03T10:00:01.000Z".into(),
    };
    service.replace_state(vec![copy]).unwrap();
    let e = next(&mut rx).await;
    assert_eq!(
        (e.condition().as_str(), e.flag("Retain"), e.flag("ActiveState/Id")),
        ("level:hi", Some(true), Some(true))
    );
    service.replace_state(vec![]).unwrap();
    let e = next(&mut rx).await;
    assert_eq!((e.condition().as_str(), e.flag("Retain")), ("level:hi", Some(false)), "gone");

    // only the Server object and the device folders are notifiers
    let request = MonitoredItemCreateRequest {
        item_to_monitor: ReadValueId {
            node_id: nid("SITE"),
            attribute_id: AttributeId::EventNotifier as u32,
            ..Default::default()
        },
        monitoring_mode: MonitoringMode::Reporting,
        requested_parameters: MonitoringParameters { client_handle: 9, queue_size: 10, ..Default::default() },
    };
    let sub = s
        .create_subscription(Duration::from_millis(100), 100, 10, 0, 0, true, EventCallback::new(|_, _| {}))
        .await
        .unwrap();
    let made = s.create_monitored_items(sub, TimestampsToReturn::Both, vec![request]).await.unwrap();
    assert_eq!(made[0].result.status_code, StatusCode::BadAttributeIdInvalid);
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_alarms_nothing_changes_the_refresh_is_answered_and_no_folder_is_a_notifier() {
    let r = rig(1, |_| {}).await;
    let (s, _h) = connect(r.port).await;
    let sub = s
        .create_subscription(Duration::from_millis(100), 100, 10, 0, 0, true, EventCallback::new(|_, _| {}))
        .await
        .unwrap();
    // a Server event item is fine and sees only the refresh events
    let request = MonitoredItemCreateRequest {
        item_to_monitor: ReadValueId {
            node_id: nid("SITE.PLC"),
            attribute_id: AttributeId::EventNotifier as u32,
            ..Default::default()
        },
        monitoring_mode: MonitoringMode::Reporting,
        requested_parameters: MonitoringParameters { client_handle: 9, queue_size: 10, ..Default::default() },
    };
    let made = s.create_monitored_items(sub, TimestampsToReturn::Both, vec![request]).await.unwrap();
    assert_eq!(
        made[0].result.status_code,
        StatusCode::BadAttributeIdInvalid,
        "no alarms, no notifier bit on the folder"
    );
    assert_eq!(
        call(
            &s,
            MethodId::ConditionType_ConditionRefresh,
            ObjectTypeId::ConditionType.into(),
            vec![Variant::from(sub)]
        )
        .await,
        StatusCode::Good,
        "nothing to refresh is not an error"
    );
    r.stop().await;
}
