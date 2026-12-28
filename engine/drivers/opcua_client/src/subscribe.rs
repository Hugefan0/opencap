//! Subscriptions (D-461): with `update_mode: subscribe` every node is a monitored item and the server
//! reports its changes, which reach the tag store through the worker's push path (D-460) between scans.
//!
//! - One subscription for the device (or several of `max_items_per_subscription` items), publishing at
//!   `publishing_interval_ms`, else at the device's fastest scan rate but at least every 5 s.
//! - One monitored item per node of a rate group, sampled at `sampling_interval_ms`, else at the group's
//!   scan rate. Its queue holds the samples of one publishing interval (`queue_size` overrides), the oldest
//!   is discarded when it overflows: the newest value always arrives.
//! - A node the server refuses to monitor is answered as refused with the server's status; the worker reads
//!   it with the Read service at its scan rate and reports it.
//! - The server sends a keep-alive when nothing changed for about `keepalive_ms`; every publish response,
//!   keep-alive or data, tells the worker that the subscription lives. The lifetime is three keep-alives (the
//!   shortest OPC UA allows), so a subscription this client abandoned frees its monitored items quickly.
//! - A StatusChangeNotification (the server ended the subscription) and the end of the session are reported
//!   as lost; the worker then connects again and this runs again on the new session.
//!
//! Read-only (ADR-0008): CreateSubscription and CreateMonitoredItems are subscribe services. Nothing here
//! changes a value on the server.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use opcua::client::{MonitoredItemMap, OnSubscriptionNotificationCore, Session};
use opcua::types::{
    match_extension_object_owned, AttributeId, DataChangeNotification, ExtensionObject, MonitoredItemCreateRequest,
    MonitoringMode, MonitoringParameters, NodeId, NotificationMessage, ReadValueId, StatusChangeNotification,
    StatusCode, TimestampsToReturn,
};
use tracing::{debug, info};

use opentag_core::driver::{DriverError, PushSink, PushUpdate, SubscribeRequest, Subscribed};

use crate::params::{OpcUaParams, DEFAULT_PUBLISHING_MAX_MS};
use crate::values::{data_value_to_tag, Reading};
use crate::OpcUaBlock;

/// The tags of each monitored item; an item's client handle is its index here plus one.
type Handles = Arc<Vec<Vec<(String, Reading)>>>;

/// Values in one publish response. The stack decodes an array of at most 1000 elements; a response with
/// more is dropped by it without a word, so the server is asked to send the rest in the next response.
pub const MAX_NOTIFICATIONS_PER_PUBLISH: u32 = 1000;

/// Receives every publish response of one subscription, on the session's event loop: it must not block.
struct Notifier {
    handles: Handles,
    sink: PushSink,
    /// Sequence number of the last notification message that carried data.
    last_seq: Option<u32>,
}

impl OnSubscriptionNotificationCore for Notifier {
    fn on_subscription_notification(&mut self, notification: NotificationMessage, _items: MonitoredItemMap<'_>) {
        self.handle(notification);
    }
}

impl Notifier {
    fn handle(&mut self, notification: NotificationMessage) {
        let data = notification.notification_data.unwrap_or_default();
        if !data.is_empty() {
            // Messages with data are numbered 1, 2, 3, ... (after the largest number comes 1). A gap is a
            // message that never arrived: values are missing, so the subscription is made again and the
            // server reports every item's current value. (A keep-alive carries the next number without
            // using it; those are not checked, servers differ there.)
            let seq = notification.sequence_number;
            if let Some(last) = self.last_seq.replace(seq) {
                let expected = if last == u32::MAX { 1 } else { last + 1 };
                if seq != expected {
                    self.sink.lost(format!("a notification was lost (sequence number {seq} after {last})"));
                    return;
                }
            }
        }
        let mut updates: Vec<PushUpdate> = Vec::new();
        for obj in data {
            match_extension_object_owned!(obj,
                change: DataChangeNotification => {
                    // in the order the server queued them: several values of one item stay in order
                    for item in change.monitored_items.into_iter().flatten() {
                        let Some(tags) = (item.client_handle as usize).checked_sub(1).and_then(|i| self.handles.get(i))
                        else {
                            continue;
                        };
                        for (name, reading) in tags {
                            updates
                                .push(PushUpdate { tag: name.clone(), value: data_value_to_tag(&item.value, reading) });
                        }
                    }
                },
                status: StatusChangeNotification => {
                    // the server ended the subscription (its lifetime ran out, or it was transferred)
                    self.sink.lost(format!("the server ended the subscription: {}", status.status));
                },
                _ => {}
            );
        }
        if updates.is_empty() {
            self.sink.alive(); // a keep-alive
        } else {
            self.sink.push_all(updates);
        }
    }
}

/// What a monitored item is created from.
struct Entry {
    node: NodeId,
    sampling_ms: f64,
    queue_size: u32,
    handle: u32,
}

/// Statuses that say "this server will not do it", for a whole request: the tags are polled instead. Every
/// other failure of a request is a failed connect, which the worker tries again.
fn is_refusal(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::BadServiceUnsupported
            | StatusCode::BadNotSupported
            | StatusCode::BadNotImplemented
            | StatusCode::BadTooManySubscriptions
            | StatusCode::BadTooManyMonitoredItems
            | StatusCode::BadUserAccessDenied
    )
}

/// Publishing interval in ms: the param, else the fastest scan rate, at most [`DEFAULT_PUBLISHING_MAX_MS`].
pub fn publishing_ms(params: &OpcUaParams, fastest_rate_ms: i64) -> u32 {
    params.publishing_interval_ms.unwrap_or_else(|| {
        u32::try_from(fastest_rate_ms.max(1)).unwrap_or(DEFAULT_PUBLISHING_MAX_MS).min(DEFAULT_PUBLISHING_MAX_MS)
    })
}

/// Keep-alive count: publishing intervals without a notification before the server sends a keep-alive.
pub fn keepalive_count(params: &OpcUaParams, publishing_ms: u32) -> u32 {
    params.keepalive_ms.div_ceil(publishing_ms.max(1)).max(1)
}

/// Monitored item queue size: the param, else one more than the samples of a publishing interval (a late
/// publish must not cost a sample), between 2 and 1000; 10 when the server samples as fast as it can.
pub fn queue_size(params: &OpcUaParams, publishing_ms: u32, sampling_ms: f64) -> u32 {
    if let Some(q) = params.queue_size {
        return q;
    }
    if sampling_ms == 0.0 {
        return 10;
    }
    let sampling = if sampling_ms < 0.0 { f64::from(publishing_ms) } else { sampling_ms };
    ((f64::from(publishing_ms) / sampling).ceil() as u32).saturating_add(1).clamp(2, 1000)
}

/// Create the subscriptions and monitored items of `request` on `session`. `gone()` says whether the
/// session's event loop has ended.
pub(crate) async fn establish(
    session: &Arc<Session>,
    params: &OpcUaParams,
    request: &SubscribeRequest,
    sink: &PushSink,
    timeout: Duration,
    where_: &str,
    gone: &(dyn Fn() -> bool + Sync),
) -> Result<Subscribed, DriverError> {
    let fastest = request.groups.iter().map(|g| g.rate_ms).min().unwrap_or(1000);
    let publishing = publishing_ms(params, fastest);
    let keepalive = keepalive_count(params, publishing);

    let mut handles: Vec<Vec<(String, Reading)>> = Vec::new();
    let mut entries: Vec<Entry> = Vec::new();
    for group in &request.groups {
        let sampling_ms = params.sampling_interval_ms.map_or(group.rate_ms as f64, |s| s as f64);
        for block in &group.blocks {
            let Some(block) = block.as_any().downcast_ref::<OpcUaBlock>() else {
                return Err(DriverError::Other("opcua_client cannot subscribe to a non-OPC UA block".into()));
            };
            for item in &block.items {
                handles.push(item.tags.clone());
                entries.push(Entry {
                    node: item.node.clone(),
                    sampling_ms,
                    queue_size: queue_size(params, publishing, sampling_ms),
                    handle: handles.len() as u32,
                });
            }
        }
    }
    let handles: Handles = Arc::new(handles);
    let fail = |what: &str, e: &opcua::types::Error| {
        if gone() {
            DriverError::ConnectionLost(format!("{where_}: {what}: {e}"))
        } else {
            DriverError::Comm(format!("{where_}: {what}: {e}"))
        }
    };
    let late = |what: &str| DriverError::Comm(format!("{where_}: {what}: no reply within {} ms", timeout.as_millis()));

    let mut refused: BTreeMap<String, String> = BTreeMap::new();
    let refuse = |refused: &mut BTreeMap<String, String>, entry: &Entry, why: &str| {
        for (name, _) in &handles[entry.handle as usize - 1] {
            refused.insert(name.clone(), why.to_string());
        }
    };
    let per_subscription = params.max_items_per_subscription.unwrap_or(usize::MAX).max(1);
    let mut silence = Duration::ZERO;
    let mut subscriptions = 0usize;
    for chunk in entries.chunks(per_subscription) {
        let notifier = Notifier { handles: handles.clone(), sink: sink.clone(), last_seq: None };
        let created = tokio::time::timeout(
            timeout,
            session.create_subscription(
                Duration::from_millis(u64::from(publishing)),
                keepalive.saturating_mul(3),
                keepalive,
                MAX_NOTIFICATIONS_PER_PUBLISH,
                0,
                true,
                notifier,
            ),
        )
        .await;
        let id = match created {
            Err(_) => return Err(late("CreateSubscription")),
            Ok(Err(e)) if is_refusal(e.status()) && !gone() => {
                let why = format!("CreateSubscription: {}", e.status());
                for entry in chunk {
                    refuse(&mut refused, entry, &why);
                }
                continue;
            }
            Ok(Err(e)) => return Err(fail("CreateSubscription", &e)),
            Ok(Ok(id)) => id,
        };
        subscriptions += 1;
        // what the server made of the request: its keep-alive is what the worker waits for
        let (revised_publishing, revised_keepalive) = {
            let state = session.subscription_state().lock();
            state.get(id).map_or((Duration::from_millis(u64::from(publishing)), keepalive), |s| {
                (s.publishing_interval(), s.max_keep_alive_count())
            })
        };
        silence = silence.max(revised_publishing.saturating_mul(revised_keepalive.max(1)));
        debug!(device = %where_, subscription = id, publishing_ms = revised_publishing.as_millis() as u64,
               keepalive_count = revised_keepalive, items = chunk.len(), "opcua_client.subscription_created");

        // (the results of a request come back as one array: the same 1000 as above)
        for batch in chunk.chunks(params.max_items.clamp(1, MAX_NOTIFICATIONS_PER_PUBLISH as usize)) {
            let create: Vec<MonitoredItemCreateRequest> = batch
                .iter()
                .map(|e| MonitoredItemCreateRequest {
                    item_to_monitor: ReadValueId {
                        node_id: e.node.clone(),
                        attribute_id: AttributeId::Value as u32,
                        ..Default::default()
                    },
                    monitoring_mode: MonitoringMode::Reporting,
                    requested_parameters: MonitoringParameters {
                        client_handle: e.handle,
                        sampling_interval: e.sampling_ms,
                        filter: ExtensionObject::null(), // the default: report a change of value or status
                        queue_size: e.queue_size,
                        discard_oldest: true,
                    },
                })
                .collect();
            let res =
                tokio::time::timeout(timeout, session.create_monitored_items(id, TimestampsToReturn::Both, create))
                    .await;
            match res {
                Err(_) => return Err(late("CreateMonitoredItems")),
                Ok(Err(e)) if is_refusal(e.status()) && !gone() => {
                    let why = format!("CreateMonitoredItems: {}", e.status());
                    for entry in batch {
                        refuse(&mut refused, entry, &why);
                    }
                }
                Ok(Err(e)) => return Err(fail("CreateMonitoredItems", &e)),
                Ok(Ok(results)) => {
                    if results.len() != batch.len() {
                        return Err(DriverError::Comm(format!(
                            "{where_}: CreateMonitoredItems: asked for {} items, got {} results",
                            batch.len(),
                            results.len()
                        )));
                    }
                    for (entry, created) in batch.iter().zip(&results) {
                        let status = created.result.status_code;
                        if !status.is_good() {
                            refuse(&mut refused, entry, &status.to_string());
                        }
                    }
                }
            }
        }
    }
    info!(device = %where_, subscriptions, items = entries.len(), refused_tags = refused.len(),
          publishing_ms = publishing, keepalive_count = keepalive, "opcua_client subscribed");
    Ok(Subscribed {
        refused,
        // two keep-alives missed, and the time a reply may take: then the subscription is dead
        keepalive: (subscriptions > 0).then(|| silence.saturating_mul(2) + timeout),
        // the stack's own Publish traffic is all the wire work a subscription needs (D-461)
        service_in: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentag_core::config::{DType, Device};
    use serde_json::json;

    fn params(p: serde_json::Value) -> OpcUaParams {
        let mut d = Device::new("S/UA", "S", "UA", "opcua_client", "192.0.2.10", 4840, vec![]);
        d.params.insert("update_mode".into(), json!("subscribe"));
        for (k, v) in p.as_object().unwrap() {
            d.params.insert(k.clone(), v.clone());
        }
        OpcUaParams::from_device(&d).unwrap()
    }

    #[test]
    fn the_publishing_interval_is_the_fastest_scan_rate_up_to_five_seconds_unless_set() {
        let auto = params(json!({}));
        assert_eq!(publishing_ms(&auto, 250), 250);
        assert_eq!(publishing_ms(&auto, 1000), 1000);
        assert_eq!(publishing_ms(&auto, 60_000), 5000, "a slow device still hears of a change within 5 s");
        assert_eq!(publishing_ms(&auto, 0), 1);
        assert_eq!(publishing_ms(&params(json!({"publishing_interval_ms": 20_000})), 250), 20_000);
    }

    #[test]
    fn the_keep_alive_count_makes_about_keepalive_ms_of_silence() {
        let p = params(json!({}));
        assert_eq!(keepalive_count(&p, 100), 50);
        assert_eq!(keepalive_count(&p, 1000), 5);
        assert_eq!(keepalive_count(&p, 1500), 4, "rounded up: never sooner than asked");
        assert_eq!(keepalive_count(&p, 5000), 1);
        assert_eq!(keepalive_count(&p, 20_000), 1, "at least one publishing interval");
        assert_eq!(keepalive_count(&params(json!({"keepalive_ms": 300})), 100), 3);
    }

    #[test]
    fn the_queue_holds_the_samples_of_one_publishing_interval_and_one_more() {
        let p = params(json!({}));
        assert_eq!(queue_size(&p, 1000, 1000.0), 2, "sampled once a publish: one spare for a late publish");
        assert_eq!(queue_size(&p, 1000, 5000.0), 2);
        assert_eq!(queue_size(&p, 1000, 100.0), 11);
        assert_eq!(queue_size(&p, 1000, 250.0), 5);
        assert_eq!(queue_size(&p, 5000, 1.0), 1000, "capped");
        assert_eq!(queue_size(&p, 1000, 0.0), 10, "as fast as the server samples: its rate is not known");
        assert_eq!(queue_size(&p, 1000, -1.0), 2, "-1 is the publishing interval");
        assert_eq!(queue_size(&params(json!({"queue_size": 1})), 1000, 100.0), 1, "the param wins");
    }

    fn data(seq: u32, values: &[(u32, i32)]) -> NotificationMessage {
        let items = values
            .iter()
            .map(|(handle, v)| opcua::types::MonitoredItemNotification {
                client_handle: *handle,
                value: opcua::types::DataValue::new_now(*v),
            })
            .collect();
        NotificationMessage {
            sequence_number: seq,
            publish_time: opcua::types::DateTime::now(),
            notification_data: Some(vec![ExtensionObject::from_message(DataChangeNotification {
                monitored_items: Some(items),
                diagnostic_infos: None,
            })]),
        }
    }

    fn keep_alive(seq: u32) -> NotificationMessage {
        NotificationMessage {
            sequence_number: seq,
            publish_time: opcua::types::DateTime::now(),
            notification_data: None,
        }
    }

    fn notifier(queue: &Arc<opentag_core::push::PushQueue>) -> Notifier {
        let handles = vec![
            vec![("a".to_string(), DType::Int32.into()), ("a_text".to_string(), DType::String.into())],
            vec![("b".to_string(), DType::Int32.into())],
        ];
        Notifier { handles: Arc::new(handles), sink: queue.open(), last_seq: None }
    }

    fn ints(updates: Vec<PushUpdate>) -> Vec<(String, Option<opentag_core::value::Value>)> {
        updates.into_iter().map(|u| (u.tag, u.value.value)).collect()
    }

    #[test]
    fn a_notification_becomes_one_update_per_tag_of_the_item_in_the_servers_order() {
        use opentag_core::value::Value;
        let queue = opentag_core::push::PushQueue::new(64);
        let mut n = notifier(&queue);
        // item 2, then item 1 twice (two queued samples), and a handle this client never gave
        n.handle(data(1, &[(2, 7), (1, 1), (1, 2), (99, 5), (0, 5)]));
        let got = ints(queue.take());
        assert_eq!(
            got,
            vec![
                ("b".to_string(), Some(Value::Int(7))),
                ("a".to_string(), Some(Value::Int(1))),
                ("a_text".to_string(), Some(Value::Str("1".into()))),
                ("a".to_string(), Some(Value::Int(2))),
                ("a_text".to_string(), Some(Value::Str("2".into()))),
            ]
        );
        assert_eq!(queue.lost(), None);
    }

    #[test]
    fn a_keep_alive_is_a_sign_of_life_and_a_status_change_ends_the_subscription() {
        let queue = opentag_core::push::PushQueue::with_clock(8, None);
        let mut n = notifier(&queue);
        n.handle(keep_alive(1));
        assert!(queue.is_empty() && queue.lost().is_none());
        assert!(queue.silent_for().unwrap() < 5.0);
        n.handle(NotificationMessage {
            sequence_number: 1,
            publish_time: opcua::types::DateTime::now(),
            notification_data: Some(vec![ExtensionObject::from_message(StatusChangeNotification {
                status: StatusCode::BadTimeout,
                diagnostic_info: Default::default(),
            })]),
        });
        assert!(queue.lost().unwrap().contains("BadTimeout"), "{:?}", queue.lost());
    }

    #[test]
    fn a_gap_in_the_sequence_numbers_of_data_messages_is_reported_as_lost() {
        let queue = opentag_core::push::PushQueue::new(64);
        let mut n = notifier(&queue);
        n.handle(data(1, &[(2, 1)]));
        n.handle(keep_alive(2)); // carries the next number, uses none
        n.handle(keep_alive(2));
        n.handle(data(2, &[(2, 2)]));
        assert_eq!(queue.lost(), None);
        assert_eq!(queue.take().len(), 2);
        n.handle(data(4, &[(2, 4)])); // 3 never arrived
        assert!(queue.lost().unwrap().contains("sequence number 4 after 2"), "{:?}", queue.lost());
        assert!(queue.take().is_empty(), "nothing is delivered across the gap: the subscription is made again");

        // after the largest number comes 1
        let queue = opentag_core::push::PushQueue::new(64);
        let mut n = notifier(&queue);
        n.handle(data(u32::MAX, &[(2, 1)]));
        n.handle(data(1, &[(2, 2)]));
        assert_eq!(queue.lost(), None);
    }

    #[test]
    fn only_statuses_that_mean_not_here_are_refusals() {
        assert!(is_refusal(StatusCode::BadServiceUnsupported));
        assert!(is_refusal(StatusCode::BadTooManySubscriptions));
        assert!(is_refusal(StatusCode::BadTooManyMonitoredItems));
        assert!(!is_refusal(StatusCode::BadTimeout));
        assert!(!is_refusal(StatusCode::BadSessionClosed));
        assert!(!is_refusal(StatusCode::BadConnectionClosed));
    }
}
