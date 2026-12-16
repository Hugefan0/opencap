//! OPC UA Alarms and Conditions (OPC 10000-9) for the alarms of this node, read-only (D-582).
//!
//! The alarms of the node (`opencap-alarms`, the state machine behind the alarm page and MQTT) are shown to OPC UA
//! clients as `AlarmConditionType` events:
//!
//! - **live events**: every change of a condition (active, cleared, acknowledged, removed) is one event, delivered to the
//!   event monitored items on the Server object and on the device folder of the alarm's tag (the folders carry the
//!   `SubscribeToEvents` bit when alarms are served);
//! - **a retained-condition table** ([`Conditions`]): the conditions that are active or not yet acknowledged, with the last
//!   event of each, kept up to date from the alarm service's row stream and checked against its state every two seconds
//!   (a lagging stream, or a state copied in on a standby node, is caught up by the check);
//! - **`ConditionRefresh` and `ConditionRefresh2`**: the retained events of the table are replayed to the one subscription
//!   that asks, between a `RefreshStartEvent` and a `RefreshEndEvent`, so that a client that connects after an alarm went
//!   active sees it. The replay is paced to the event queue of each monitored item (see [`Refresh`]): a queue holds
//!   what the client asked for, and the stack drops the oldest event of a full one without a word;
//! - **no writes**: `Acknowledge`, `Confirm`, `AddComment`, `Enable` and `Disable` are answered `BadUserAccessDenied` for every
//!   user (ADR-0008, RFC 0002 phase 2). Acknowledging is done on the alarm page, the API and nowhere else.
//!
//! The stack gives an `InMemoryNodeManager` nothing to answer a method of the core namespace with, and routes a `Call` to the
//! first node manager that owns the method's NodeId. [`WithConditions`] therefore wraps the core node manager: every service
//! goes to it unchanged, and only the calls of the methods above are answered here.
//!
//! What is not done is in `docs/northbound/opcua-server/gaps.md`: condition instances are not nodes of the address space
//! (the `ConditionId` of an event names none, so a client cannot browse to it), only `AlarmConditionType` is used (no limit
//! alarm types, no `LimitState`), no `ConfirmedState`, no shelving, suppression or branches.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use opcua::nodes::{DefaultTypeTree, Event, EventField};
use opcua::server::node_manager::memory::{CoreNodeManagerBuilder, InMemoryNodeManagerBuilder};
use opcua::server::node_manager::{
    AddNodeItem, AddReferenceItem, BrowseNode, BrowsePathItem, DeleteNodeItem, DeleteReferenceItem, DynNodeManager,
    ExternalReferenceRequest, HistoryNode, HistoryUpdateNode, MethodCall, MonitoredItemRef, MonitoredItemUpdateRef,
    NodeManager, NodeManagerBuilder, QueryRequest, ReadNode, RegisterNodeItem, RequestContext, ServerContext,
    WriteNode,
};
use opcua::server::{diagnostics::NamespaceMetadata, CreateMonitoredItem, SubscriptionCache};
use opcua::sync::RwLock;
use opcua::types::{
    AttributeId, ByteString, DateTime, ExpandedNodeId, LocalizedText, MethodId, MonitoringMode, NodeClass, NodeId,
    NumericRange, ObjectId, ObjectTypeId, QualifiedName, ReadAnnotationDataDetails, ReadAtTimeDetails,
    ReadEventDetails, ReadProcessedDetails, ReadRawModifiedDetails, StatusCode, TimestampsToReturn, Variant,
};
use tracing::{debug, warn};

use opencap_alarms::{AlarmState, HistoryRow, Record};
use opencap_core::config::alarms::split_tag_path;

/// How long a replay waits for a client to take what it was given before it gives up (a client that asked for a refresh and
/// does not publish).
const REFRESH_PATIENCE: Duration = Duration::from_secs(60);

/// What an event is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// An `AlarmConditionType` event.
    Condition,
    RefreshStart,
    RefreshEnd,
}

/// One event of the conditions, with the fields clients select: those of `BaseEventType`, `ConditionType`,
/// `AcknowledgeableConditionType` and `AlarmConditionType` that this server knows. A field it does not know is empty.
#[derive(Debug, Clone)]
pub struct ConditionEvent {
    kind: Kind,
    type_id: NodeId,
    event_id: ByteString,
    time: DateTime,
    receive_time: DateTime,
    message: String,
    severity: u16,
    source_node: NodeId,
    source_name: String,
    condition_id: NodeId,
    condition_name: String,
    input_node: NodeId,
    retain: bool,
    active: bool,
    acked: bool,
    active_time: DateTime,
    acked_time: DateTime,
    comment: String,
    client_user_id: String,
}

impl ConditionEvent {
    /// The condition has not been retained: the client may drop it.
    pub fn retain(&self) -> bool {
        self.retain
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn is_acknowledged(&self) -> bool {
        self.acked
    }

    pub fn condition_name(&self) -> &str {
        &self.condition_name
    }

    pub fn is_refresh_start(&self) -> bool {
        self.kind == Kind::RefreshStart
    }

    pub fn is_refresh_end(&self) -> bool {
        self.kind == Kind::RefreshEnd
    }

    /// The types whose fields an event of this kind has, the type of the event itself first.
    fn is_instance_of(&self, type_definition_id: &NodeId) -> bool {
        let base = type_definition_id == &ObjectTypeId::BaseEventType;
        match self.kind {
            Kind::Condition => {
                base || type_definition_id == &ObjectTypeId::ConditionType
                    || type_definition_id == &ObjectTypeId::AcknowledgeableConditionType
                    || type_definition_id == &ObjectTypeId::AlarmConditionType
            }
            Kind::RefreshStart | Kind::RefreshEnd => {
                base || type_definition_id == &ObjectTypeId::SystemEventType || type_definition_id == &self.type_id
            }
        }
    }

    fn state_text(set: bool, yes: &str, no: &str) -> Variant {
        Variant::from(LocalizedText::new("", if set { yes } else { no }))
    }

    /// The value of the field at `path` (names in namespace 0), as `attribute_id` asks for it.
    fn field(&self, attribute_id: AttributeId, path: &[QualifiedName]) -> Variant {
        if path.is_empty() {
            // the NodeId of the condition (what clients call ConditionId)
            return if attribute_id == AttributeId::NodeId && self.kind == Kind::Condition {
                Variant::from(self.condition_id.clone())
            } else {
                Variant::Empty
            };
        }
        if attribute_id != AttributeId::Value || path.iter().any(|q| q.namespace_index != 0) {
            return Variant::Empty;
        }
        let names: Vec<&str> = path.iter().map(|q| q.name.as_ref()).collect();
        let condition = self.kind == Kind::Condition;
        match names.as_slice() {
            ["EventId"] => Variant::from(self.event_id.clone()),
            ["EventType"] => Variant::from(self.type_id.clone()),
            ["SourceNode"] => Variant::from(self.source_node.clone()),
            ["SourceName"] => Variant::from(self.source_name.clone()),
            ["Time"] => Variant::from(self.time),
            ["ReceiveTime"] => Variant::from(self.receive_time),
            ["Message"] => Variant::from(LocalizedText::new("en", &self.message)),
            ["Severity"] => Variant::from(self.severity),
            ["ConditionName"] if condition => Variant::from(self.condition_name.clone()),
            ["BranchId"] if condition => Variant::from(NodeId::null()),
            ["Retain"] if condition => Variant::from(self.retain),
            ["EnabledState"] if condition => Variant::from(LocalizedText::new("", "Enabled")),
            ["EnabledState", "Id"] if condition => Variant::from(true),
            ["Quality"] if condition => Variant::from(StatusCode::Good),
            ["LastSeverity"] if condition => Variant::from(self.severity),
            ["Comment"] if condition => Variant::from(LocalizedText::new("en", &self.comment)),
            ["ClientUserId"] if condition => Variant::from(self.client_user_id.clone()),
            ["AckedState"] if condition => Self::state_text(self.acked, "Acknowledged", "Unacknowledged"),
            ["AckedState", "Id"] if condition => Variant::from(self.acked),
            ["AckedState", "TransitionTime"] if condition => Variant::from(self.acked_time),
            ["ActiveState"] if condition => Self::state_text(self.active, "Active", "Inactive"),
            ["ActiveState", "Id"] if condition => Variant::from(self.active),
            ["ActiveState", "TransitionTime"] if condition => Variant::from(self.active_time),
            ["InputNode"] if condition => Variant::from(self.input_node.clone()),
            ["SuppressedOrShelved"] if condition => Variant::from(false),
            _ => Variant::Empty,
        }
    }
}

impl EventField for ConditionEvent {
    fn get_value(
        &self,
        attribute_id: AttributeId,
        index_range: &NumericRange,
        remaining_path: &[QualifiedName],
    ) -> Variant {
        self.field(attribute_id, remaining_path).range_of_owned(index_range).unwrap_or(Variant::Empty)
    }
}

impl Event for ConditionEvent {
    fn get_field(
        &self,
        type_definition_id: &NodeId,
        attribute_id: AttributeId,
        index_range: &NumericRange,
        browse_path: &[QualifiedName],
    ) -> Variant {
        if !self.is_instance_of(type_definition_id) {
            return Variant::Empty;
        }
        self.get_value(attribute_id, index_range, browse_path)
    }

    fn time(&self) -> &DateTime {
        &self.time
    }

    fn event_type_id(&self) -> &NodeId {
        &self.type_id
    }
}

/// Where the alarms' tags are in the address space: the folder of each device (the notifier its events leave from) and the
/// variable of each tag (the source of the event).
#[derive(Debug, Default, Clone)]
pub struct Sources {
    /// device id (`Channel/Device`) -> its folder
    pub folders: HashMap<String, NodeId>,
    /// (device id, tag name) -> its variable
    pub tags: HashMap<(String, String), NodeId>,
    /// the namespace of the tag nodes, for the ids of conditions
    pub namespace: u16,
}

/// An event and the node it is emitted from.
#[derive(Debug, Clone)]
pub struct Emit {
    pub event: ConditionEvent,
    pub emitter: NodeId,
}

struct Entry {
    record: Record,
    last: ConditionEvent,
    emitter: NodeId,
}

struct Inner {
    entries: BTreeMap<String, Entry>,
    counter: u64,
    sources: Sources,
}

/// The retained conditions: the table that `ConditionRefresh` replays and that decides what is a change.
pub struct Conditions {
    inner: Mutex<Inner>,
    /// distinguishes the event ids of one run of the server from those of the next
    boot: u64,
}

fn parse_time(text: &str) -> DateTime {
    chrono::DateTime::parse_from_rfc3339(text)
        .map_or_else(|_| DateTime::now(), |t| DateTime::from(t.with_timezone(&chrono::Utc)))
}

fn severity(r: &Record) -> u16 {
    u16::try_from(r.severity.clamp(1, 1000)).unwrap_or(1)
}

/// The condition is of interest to a client: it is active or has not been acknowledged.
fn retained(state: AlarmState) -> bool {
    state != AlarmState::Cleared
}

impl Conditions {
    pub fn new() -> Arc<Conditions> {
        let boot = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0);
        Arc::new(Conditions {
            inner: Mutex::new(Inner { entries: BTreeMap::new(), counter: 0, sources: Sources::default() }),
            boot,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Tell the table where the nodes are (when the address space is built).
    pub fn set_sources(&self, sources: Sources) {
        self.lock().sources = sources;
    }

    /// How many conditions are retained.
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn next_event_id(&self, inner: &mut Inner) -> ByteString {
        inner.counter += 1;
        let mut id = Vec::with_capacity(16);
        id.extend_from_slice(&self.boot.to_be_bytes());
        id.extend_from_slice(&inner.counter.to_be_bytes());
        ByteString::from(id)
    }

    /// The event for a record that is in `state` now; `row_event` and `who` say what has just happened to it, if anything.
    fn build(&self, inner: &mut Inner, r: &Record, retain: bool, what: &str) -> Emit {
        let (device, tag) = split_tag_path(&r.tag).unwrap_or(("", &r.tag));
        let emitter = inner.sources.folders.get(device).cloned().unwrap_or_else(|| ObjectId::Server.into());
        let source =
            inner.sources.tags.get(&(device.to_string(), tag.to_string())).cloned().unwrap_or_else(|| emitter.clone());
        let active = r.state.raised();
        let acked = !r.state.unacknowledged();
        let now = DateTime::now();
        let text = if what.is_empty() { r.message.clone() } else { format!("{} ({what})", r.message) };
        let event = ConditionEvent {
            kind: Kind::Condition,
            type_id: ObjectTypeId::AlarmConditionType.into(),
            event_id: self.next_event_id(inner),
            time: parse_time(&r.last_change),
            receive_time: now,
            message: text,
            severity: severity(r),
            source_node: source.clone(),
            source_name: r.tag.clone(),
            condition_id: NodeId::new(inner.sources.namespace, format!("Alarms.{}", r.key)),
            condition_name: r.key.clone(),
            input_node: source,
            retain,
            active,
            acked,
            active_time: r.active_since.as_deref().or(r.cleared_at.as_deref()).map_or(now, parse_time),
            acked_time: r.ack_at.as_deref().or(r.active_since.as_deref()).map_or(now, parse_time),
            comment: r.comment.clone().unwrap_or_default(),
            client_user_id: r.ack_by.clone().unwrap_or_default(),
        };
        Emit { event, emitter }
    }

    fn describe(r: &Record, who: Option<&str>, removed: Option<&str>) -> String {
        match (removed, r.state) {
            (Some(why), _) => format!("alarm {why}"),
            (None, AlarmState::Active) => String::new(),
            (None, AlarmState::Acknowledged) => {
                format!("acknowledged by {}", who.or(r.ack_by.as_deref()).unwrap_or("?"))
            }
            (None, AlarmState::UnackedCleared) => "cleared, not acknowledged".into(),
            (None, AlarmState::Cleared) => match who.or(r.ack_by.as_deref()) {
                Some(by) if r.ack_at.is_some() && r.cleared_at.is_some() => format!("cleared, acknowledged by {by}"),
                _ => "cleared".into(),
            },
        }
    }

    /// Fill the table from the alarm state without telling anybody (nobody can be listening yet).
    pub fn load(&self, standing: &[Record]) {
        let mut inner = self.lock();
        for r in standing.iter().filter(|r| retained(r.state)) {
            let what = Self::describe(r, None, None);
            let emit = self.build(&mut inner, r, true, &what);
            inner.entries.insert(r.key.clone(), Entry { record: r.clone(), last: emit.event, emitter: emit.emitter });
        }
    }

    /// One row of the alarm service's history: the event it makes, if it changes what the table holds. A row the table
    /// already reflects (the check of [`Conditions::reconcile`] came first) makes none.
    pub fn follow(&self, row: &HistoryRow) -> Option<Emit> {
        let r = &row.record;
        let removed = match row.event {
            opencap_alarms::Event::Removed => Some("removed"),
            opencap_alarms::Event::Disabled => Some("disabled"),
            _ => None,
        };
        let keep = retained(r.state) && removed.is_none();
        let mut inner = self.lock();
        let known = inner.entries.get(&r.key);
        if known.is_some_and(|e| e.record == *r && keep) || (known.is_none() && !keep) {
            return None;
        }
        let what = Self::describe(r, row.who.as_deref(), removed);
        let emit = self.build(&mut inner, r, keep, &what);
        if keep {
            inner.entries.insert(
                r.key.clone(),
                Entry { record: r.clone(), last: emit.event.clone(), emitter: emit.emitter.clone() },
            );
        } else {
            inner.entries.remove(&r.key);
        }
        Some(emit)
    }

    /// Make the table what `standing` says it is (the alarm service's conditions that are not cleared), with an event for
    /// every difference: a condition that appeared or changed, and one that is gone.
    pub fn reconcile(&self, standing: &[Record]) -> Vec<Emit> {
        let mut inner = self.lock();
        let mut out = Vec::new();
        let mut seen: Vec<&str> = Vec::new();
        for r in standing.iter().filter(|r| retained(r.state)) {
            seen.push(&r.key);
            if inner.entries.get(&r.key).is_some_and(|e| e.record == *r) {
                continue;
            }
            let what = Self::describe(r, None, None);
            let emit = self.build(&mut inner, r, true, &what);
            inner.entries.insert(
                r.key.clone(),
                Entry { record: r.clone(), last: emit.event.clone(), emitter: emit.emitter.clone() },
            );
            out.push(emit);
        }
        let gone: Vec<String> = inner.entries.keys().filter(|k| !seen.contains(&k.as_str())).cloned().collect();
        for key in gone {
            let Some(old) = inner.entries.remove(&key) else { continue };
            let record = Record { state: AlarmState::Cleared, ..old.record };
            let what = Self::describe(&record, None, None);
            out.push(self.build(&mut inner, &record, false, &what));
        }
        out
    }

    /// The retained events a monitored item on `notifier` is owed: all of them for the Server object, those of the device
    /// for a device folder, none for another node.
    pub fn retained_for(&self, notifier: &NodeId) -> Vec<ConditionEvent> {
        let inner = self.lock();
        let server = notifier == &NodeId::from(ObjectId::Server);
        inner.entries.values().filter(|e| server || &e.emitter == notifier).map(|e| e.last.clone()).collect()
    }

    fn refresh_event(&self, kind: Kind) -> ConditionEvent {
        let mut inner = self.lock();
        let now = DateTime::now();
        let (type_id, message) = match kind {
            Kind::RefreshEnd => (ObjectTypeId::RefreshEndEventType, "RefreshEndEvent"),
            _ => (ObjectTypeId::RefreshStartEventType, "RefreshStartEvent"),
        };
        ConditionEvent {
            kind,
            type_id: type_id.into(),
            event_id: self.next_event_id(&mut inner),
            time: now,
            receive_time: now,
            message: message.into(),
            severity: 1,
            source_node: ObjectId::Server.into(),
            source_name: "Server".into(),
            condition_id: NodeId::null(),
            condition_name: String::new(),
            input_node: NodeId::null(),
            retain: false,
            active: false,
            acked: false,
            active_time: now,
            acked_time: now,
            comment: String::new(),
            client_user_id: String::new(),
        }
    }
}

/// Emit `events` to the monitored items on their emitters and on the Server object.
pub fn emit(subscriptions: &SubscriptionCache, events: &[Emit]) {
    if events.is_empty() {
        return;
    }
    subscriptions.notify_events(events.iter().map(|e| (&e.event as &dyn Event, &e.emitter)));
}

/// What one event monitored item still has to be given by a refresh.
struct Pending {
    item: u32,
    queue_size: usize,
    todo: VecDeque<ConditionEvent>,
}

/// A `ConditionRefresh` in progress for one subscription: each event monitored item is given the start event, the retained
/// conditions in scope of its node and the end event, a queue's worth at a time and only into an empty queue. A client's
/// queue holds as many events as it asked for (at most `max_queue_size`), and a full queue drops its oldest event without a
/// signal; a refresh that put 300 conditions into a queue of 100 would lose 200 of them. The first batch is given
/// inside the call, the rest by [`Refresh::pump`] as the client takes them.
struct Refresh {
    session_id: u32,
    subscription_id: u32,
    pending: Vec<Pending>,
}

impl Refresh {
    /// Give every item whose queue is empty its next batch. `true` when everything has been given, or the subscription is gone.
    fn pump(&mut self, subscriptions: &SubscriptionCache, type_tree: &RwLock<DefaultTypeTree>) -> bool {
        let Some(session) = subscriptions.get_session_subscriptions(self.session_id) else { return true };
        let mut guard = session.lock();
        let Some(sub) = guard.get_mut(self.subscription_id) else { return true };
        let tree = type_tree.read();
        for p in &mut self.pending {
            if p.todo.is_empty() {
                continue;
            }
            match sub.get(&p.item) {
                None => p.todo.clear(), // the item was deleted
                Some(item) if item.has_notifications() => continue,
                Some(_) => {}
            }
            for _ in 0..p.queue_size.max(1) {
                let Some(event) = p.todo.pop_front() else { break };
                sub.notify_event(&p.item, &event, &*tree);
            }
        }
        self.pending.iter().all(|p| p.todo.is_empty())
    }
}

/// The methods of the condition types this server answers itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    Refresh,
    Refresh2,
    /// `Acknowledge`, `Confirm`, `AddComment`, `Enable`, `Disable`: refused
    Refused,
}

fn method_of(id: &NodeId) -> Option<Method> {
    let Ok(id) = id.as_method_id() else { return None };
    Some(match id {
        MethodId::ConditionType_ConditionRefresh => Method::Refresh,
        MethodId::ConditionType_ConditionRefresh2 => Method::Refresh2,
        MethodId::AcknowledgeableConditionType_Acknowledge
        | MethodId::AcknowledgeableConditionType_Confirm
        | MethodId::ConditionType_AddComment
        | MethodId::ConditionType_Enable
        | MethodId::ConditionType_Disable => Method::Refused,
        _ => return None,
    })
}

/// The core node manager, with the methods of the conditions answered (see the module's comment).
pub struct WithConditions {
    inner: Arc<DynNodeManager>,
    conditions: Arc<Conditions>,
}

/// The builder of [`WithConditions`]; it builds the core node manager itself.
pub struct WithConditionsBuilder {
    pub conditions: Arc<Conditions>,
}

impl NodeManagerBuilder for WithConditionsBuilder {
    fn build(self: Box<Self>, context: ServerContext) -> Arc<DynNodeManager> {
        let inner = Box::new(InMemoryNodeManagerBuilder::new(CoreNodeManagerBuilder)).build(context);
        Arc::new(WithConditions { inner, conditions: self.conditions })
    }
}

impl WithConditions {
    fn call_one(&self, context: &RequestContext, method: Method, call: &mut MethodCall) {
        match method {
            Method::Refused => {
                debug!(method = %call.method_id(), object = %call.object_id(), "opcua_server.condition_method_refused");
                call.set_status(StatusCode::BadUserAccessDenied);
            }
            Method::Refresh | Method::Refresh2 => {
                let status = self.refresh(context, method, call);
                call.set_status(status);
            }
        }
    }

    /// `ConditionRefresh(SubscriptionId)` and `ConditionRefresh2(SubscriptionId, MonitoredItemId)`.
    fn refresh(&self, context: &RequestContext, method: Method, call: &MethodCall) -> StatusCode {
        use opcua::types::{VariantScalarTypeId, VariantTypeId};
        if call.object_id() != &NodeId::from(ObjectTypeId::ConditionType) {
            return StatusCode::BadNodeIdInvalid;
        }
        let arg = |n: usize| match call
            .arguments()
            .get(n)
            .map(|v| v.convert(VariantTypeId::Scalar(VariantScalarTypeId::UInt32)))
        {
            Some(Variant::UInt32(v)) => Some(v),
            _ => None,
        };
        let expected = if method == Method::Refresh2 { 2 } else { 1 };
        if call.arguments().len() < expected {
            return StatusCode::BadArgumentsMissing;
        }
        if call.arguments().len() > expected {
            return StatusCode::BadTooManyArguments;
        }
        let Some(subscription_id) = arg(0) else { return StatusCode::BadInvalidArgument };
        let only_item = if method == Method::Refresh2 {
            match arg(1) {
                Some(id) => Some(id),
                None => return StatusCode::BadInvalidArgument,
            }
        } else {
            None
        };
        let Some(session) = context.subscriptions.get_session_subscriptions(context.session_id) else {
            return StatusCode::BadSubscriptionIdInvalid;
        };
        let mut refresh = {
            let guard = session.lock();
            let Some(sub) = guard.get(subscription_id) else { return StatusCode::BadSubscriptionIdInvalid };
            let mut pending = Vec::new();
            for item in sub.items() {
                let target = item.item_to_monitor();
                if target.attribute_id != AttributeId::EventNotifier || only_item.is_some_and(|o| o != item.id()) {
                    continue;
                }
                let mut todo = VecDeque::new();
                todo.push_back(self.conditions.refresh_event(Kind::RefreshStart));
                todo.extend(self.conditions.retained_for(&target.node_id));
                todo.push_back(self.conditions.refresh_event(Kind::RefreshEnd));
                pending.push(Pending { item: item.id(), queue_size: item.queue_size(), todo });
            }
            if pending.is_empty() {
                return if only_item.is_some() { StatusCode::BadMonitoredItemIdInvalid } else { StatusCode::Good };
            }
            Refresh { session_id: context.session_id, subscription_id, pending }
        };
        if refresh.pump(&context.subscriptions, &context.type_tree) {
            return StatusCode::Good;
        }
        // more than the queues hold: the rest follows as the client takes what it has
        let (subscriptions, type_tree) = (context.subscriptions.clone(), context.type_tree.clone());
        tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + REFRESH_PATIENCE;
            while !refresh.pump(&subscriptions, &type_tree) {
                if tokio::time::Instant::now() >= deadline {
                    warn!(subscription = refresh.subscription_id, "opcua_server.condition_refresh_abandoned");
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        StatusCode::Good
    }
}

#[async_trait]
impl NodeManager for WithConditions {
    fn owns_node(&self, id: &NodeId) -> bool {
        self.inner.owns_node(id)
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn owns_server_events(&self) -> bool {
        self.inner.owns_server_events()
    }

    fn handle_new_node(&self, parent_id: &ExpandedNodeId) -> bool {
        self.inner.handle_new_node(parent_id)
    }

    fn namespaces_for_user(&self, context: &RequestContext) -> Vec<NamespaceMetadata> {
        self.inner.namespaces_for_user(context)
    }

    async fn init(&self, type_tree: &mut DefaultTypeTree, context: ServerContext) {
        self.inner.init(type_tree, context).await;
        // The stack checks the select clauses of an event filter against the type tree and drops one it cannot place.
        // The ConditionId, which Part 9 asks a client to select as the NodeId attribute of the condition type with an
        // empty browse path, is no property of any type, so the stack refused it and the event fields of the client
        // shifted by one. It is made known here, as an object property with an id of its own that names no node.
        for ty in
            [ObjectTypeId::ConditionType, ObjectTypeId::AcknowledgeableConditionType, ObjectTypeId::AlarmConditionType]
        {
            let ty: NodeId = ty.into();
            let id = NodeId::new(0, format!("opencap.ConditionId.{ty}"));
            type_tree.add_type_property(&id, &ty, &[], NodeClass::Object);
        }
    }

    async fn resolve_external_references(&self, context: &RequestContext, items: &mut [&mut ExternalReferenceRequest]) {
        self.inner.resolve_external_references(context, items).await
    }

    async fn read(
        &self,
        context: &RequestContext,
        max_age: f64,
        timestamps_to_return: TimestampsToReturn,
        nodes_to_read: &mut [&mut ReadNode],
    ) -> Result<(), StatusCode> {
        self.inner.read(context, max_age, timestamps_to_return, nodes_to_read).await
    }

    async fn history_read_raw_modified(
        &self,
        context: &RequestContext,
        details: &ReadRawModifiedDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        self.inner.history_read_raw_modified(context, details, nodes, timestamps_to_return).await
    }

    async fn history_read_processed(
        &self,
        context: &RequestContext,
        details: &ReadProcessedDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        self.inner.history_read_processed(context, details, nodes, timestamps_to_return).await
    }

    async fn history_read_at_time(
        &self,
        context: &RequestContext,
        details: &ReadAtTimeDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        self.inner.history_read_at_time(context, details, nodes, timestamps_to_return).await
    }

    async fn history_read_events(
        &self,
        context: &RequestContext,
        details: &ReadEventDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        self.inner.history_read_events(context, details, nodes, timestamps_to_return).await
    }

    async fn history_read_annotations(
        &self,
        context: &RequestContext,
        details: &ReadAnnotationDataDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        self.inner.history_read_annotations(context, details, nodes, timestamps_to_return).await
    }

    async fn write(&self, context: &RequestContext, nodes_to_write: &mut [&mut WriteNode]) -> Result<(), StatusCode> {
        self.inner.write(context, nodes_to_write).await
    }

    async fn history_update(
        &self,
        context: &RequestContext,
        nodes: &mut [&mut HistoryUpdateNode],
    ) -> Result<(), StatusCode> {
        self.inner.history_update(context, nodes).await
    }

    async fn browse(&self, context: &RequestContext, nodes_to_browse: &mut [BrowseNode]) -> Result<(), StatusCode> {
        self.inner.browse(context, nodes_to_browse).await
    }

    async fn translate_browse_paths_to_node_ids(
        &self,
        context: &RequestContext,
        nodes: &mut [&mut BrowsePathItem],
    ) -> Result<(), StatusCode> {
        self.inner.translate_browse_paths_to_node_ids(context, nodes).await
    }

    async fn register_nodes(
        &self,
        context: &RequestContext,
        nodes: &mut [&mut RegisterNodeItem],
    ) -> Result<(), StatusCode> {
        self.inner.register_nodes(context, nodes).await
    }

    async fn unregister_nodes(&self, context: &RequestContext, nodes: &[&NodeId]) -> Result<(), StatusCode> {
        self.inner.unregister_nodes(context, nodes).await
    }

    async fn create_monitored_items(
        &self,
        context: &RequestContext,
        items: &mut [&mut CreateMonitoredItem],
    ) -> Result<(), StatusCode> {
        self.inner.create_monitored_items(context, items).await
    }

    async fn modify_monitored_items(&self, context: &RequestContext, items: &[&MonitoredItemUpdateRef]) {
        self.inner.modify_monitored_items(context, items).await
    }

    async fn set_monitoring_mode(&self, context: &RequestContext, mode: MonitoringMode, items: &[&MonitoredItemRef]) {
        self.inner.set_monitoring_mode(context, mode, items).await
    }

    async fn delete_monitored_items(&self, context: &RequestContext, items: &[&MonitoredItemRef]) {
        self.inner.delete_monitored_items(context, items).await
    }

    async fn query(&self, context: &RequestContext, request: &mut QueryRequest) -> Result<(), StatusCode> {
        self.inner.query(context, request).await
    }

    async fn call(&self, context: &RequestContext, methods_to_call: &mut [&mut MethodCall]) -> Result<(), StatusCode> {
        let mut rest: Vec<&mut MethodCall> = Vec::new();
        for call in methods_to_call.iter_mut() {
            match method_of(call.method_id()) {
                Some(method) => self.call_one(context, method, call),
                None => rest.push(&mut **call),
            }
        }
        if rest.is_empty() {
            return Ok(());
        }
        self.inner.call(context, &mut rest).await
    }

    async fn add_nodes(
        &self,
        context: &RequestContext,
        nodes_to_add: &mut [&mut AddNodeItem],
    ) -> Result<(), StatusCode> {
        self.inner.add_nodes(context, nodes_to_add).await
    }

    async fn add_references(
        &self,
        context: &RequestContext,
        references_to_add: &mut [&mut AddReferenceItem],
    ) -> Result<(), StatusCode> {
        self.inner.add_references(context, references_to_add).await
    }

    async fn delete_nodes(
        &self,
        context: &RequestContext,
        nodes_to_delete: &mut [&mut DeleteNodeItem],
    ) -> Result<(), StatusCode> {
        self.inner.delete_nodes(context, nodes_to_delete).await
    }

    async fn delete_node_references(&self, context: &RequestContext, to_delete: &[&DeleteNodeItem]) {
        self.inner.delete_node_references(context, to_delete).await
    }

    async fn delete_references(
        &self,
        context: &RequestContext,
        references_to_delete: &mut [&mut DeleteReferenceItem],
    ) -> Result<(), StatusCode> {
        self.inner.delete_references(context, references_to_delete).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opencap_alarms::Event as AlarmEvent;
    use opencap_core::config::alarms::ConditionKind;

    fn record(state: AlarmState, key: &str) -> Record {
        Record {
            key: key.into(),
            alarm: key.split(':').next().unwrap().into(),
            condition: ConditionKind::Hi,
            tag: "Plant/PLC1/LEVEL".into(),
            state,
            severity: 600,
            message: "LEVEL HI limit 80".into(),
            value: serde_json::json!(85.5),
            quality: "good".into(),
            occurrence: 1,
            active_since: Some("2026-12-03T10:00:02.000Z".into()),
            cleared_at: None,
            ack_by: None,
            ack_at: None,
            comment: None,
            last_change: "2026-12-03T10:00:02.000Z".into(),
        }
    }

    fn row(event: AlarmEvent, record: Record) -> HistoryRow {
        HistoryRow { seq: 1, event, who: None, record }
    }

    fn sources() -> Sources {
        let mut s = Sources { namespace: 2, ..Sources::default() };
        s.folders.insert("Plant/PLC1".into(), NodeId::new(2, "Plant.PLC1"));
        s.tags.insert(("Plant/PLC1".into(), "LEVEL".into()), NodeId::new(2, "Plant.PLC1.LEVEL"));
        s
    }

    fn q(name: &str) -> QualifiedName {
        QualifiedName::new(0, name)
    }

    #[test]
    fn a_condition_event_answers_the_fields_clients_select() {
        let c = Conditions::new();
        c.set_sources(sources());
        let e = c.follow(&row(AlarmEvent::Activated, record(AlarmState::Active, "level:hi"))).unwrap();
        assert_eq!(e.emitter, NodeId::new(2, "Plant.PLC1"));
        let ev = &e.event;
        let get = |ty: ObjectTypeId, path: &[&str]| {
            let path: Vec<QualifiedName> = path.iter().map(|n| q(n)).collect();
            ev.get_field(&ty.into(), AttributeId::Value, &NumericRange::None, &path)
        };
        assert_eq!(get(ObjectTypeId::BaseEventType, &["Severity"]), Variant::from(600u16));
        assert_eq!(get(ObjectTypeId::BaseEventType, &["SourceName"]), Variant::from("Plant/PLC1/LEVEL".to_string()));
        assert_eq!(
            get(ObjectTypeId::BaseEventType, &["SourceNode"]),
            Variant::from(NodeId::new(2, "Plant.PLC1.LEVEL"))
        );
        assert_eq!(get(ObjectTypeId::ConditionType, &["Retain"]), Variant::from(true));
        assert_eq!(get(ObjectTypeId::ConditionType, &["ConditionName"]), Variant::from("level:hi".to_string()));
        assert_eq!(get(ObjectTypeId::AlarmConditionType, &["ActiveState", "Id"]), Variant::from(true));
        assert_eq!(get(ObjectTypeId::AcknowledgeableConditionType, &["AckedState", "Id"]), Variant::from(false));
        assert_eq!(
            get(ObjectTypeId::AlarmConditionType, &["ActiveState"]),
            Variant::from(LocalizedText::new("", "Active"))
        );
        assert_eq!(
            get(ObjectTypeId::BaseEventType, &["Message"]),
            Variant::from(LocalizedText::new("en", "LEVEL HI limit 80"))
        );
        // the NodeId of the condition, and what the event is not
        assert_eq!(
            ev.get_field(&ObjectTypeId::ConditionType.into(), AttributeId::NodeId, &NumericRange::None, &[]),
            Variant::from(NodeId::new(2, "Alarms.level:hi"))
        );
        assert_eq!(get(ObjectTypeId::AuditEventType, &["Severity"]), Variant::Empty, "not an audit event");
        assert_eq!(get(ObjectTypeId::ConditionType, &["ShelvingState"]), Variant::Empty, "not served");
        assert_eq!(ev.event_type_id(), &NodeId::from(ObjectTypeId::AlarmConditionType));
    }

    #[test]
    fn the_table_follows_the_alarm_rows_and_a_row_it_already_reflects_makes_no_event() {
        let c = Conditions::new();
        c.set_sources(sources());
        let active = record(AlarmState::Active, "level:hi");
        let e = c.follow(&row(AlarmEvent::Activated, active.clone())).expect("raised");
        assert!(e.event.retain && e.event.active && !e.event.acked);
        assert_eq!(c.len(), 1);
        assert!(c.follow(&row(AlarmEvent::Activated, active.clone())).is_none(), "the same row twice");

        let acked = Record { state: AlarmState::Acknowledged, ack_by: Some("operator1".into()), ..active.clone() };
        let e = c
            .follow(&HistoryRow { who: Some("operator1".into()), ..row(AlarmEvent::Acknowledged, acked.clone()) })
            .unwrap();
        assert!(e.event.retain && e.event.active && e.event.acked);
        assert_eq!(e.event.message, "LEVEL HI limit 80 (acknowledged by operator1)");

        let cleared =
            Record { state: AlarmState::Cleared, cleared_at: Some("2026-12-03T10:00:05.000Z".into()), ..acked };
        let e = c.follow(&row(AlarmEvent::Cleared, cleared.clone())).unwrap();
        assert!(!e.event.retain && !e.event.active && e.event.acked, "acknowledged and gone: the client may drop it");
        assert!(c.is_empty());
        assert!(c.follow(&row(AlarmEvent::Cleared, cleared)).is_none(), "nothing to clear");

        // cleared before it was acknowledged: still retained, not active
        let first = record(AlarmState::Active, "level:hi");
        c.follow(&row(AlarmEvent::Activated, first.clone())).unwrap();
        let unacked = Record { state: AlarmState::UnackedCleared, ..first };
        let e = c.follow(&row(AlarmEvent::Cleared, unacked)).unwrap();
        assert!(e.event.retain && !e.event.active && !e.event.acked);
        assert_eq!(c.retained_for(&NodeId::new(2, "Plant.PLC1")).len(), 1);

        // a definition removed
        let gone = Record { state: AlarmState::Cleared, ..record(AlarmState::Active, "level:hi") };
        let e = c.follow(&row(AlarmEvent::Removed, gone)).unwrap();
        assert!(!e.event.retain);
        assert_eq!(e.event.message, "LEVEL HI limit 80 (alarm removed)");
        assert!(c.is_empty());
    }

    #[test]
    fn reconciling_with_the_standing_alarms_catches_what_the_stream_missed() {
        let c = Conditions::new();
        c.set_sources(sources());
        c.load(&[record(AlarmState::Active, "a:hi"), record(AlarmState::UnackedCleared, "b:hi")]);
        assert_eq!(c.len(), 2);
        // the same state: nothing to say
        assert!(c
            .reconcile(&[record(AlarmState::Active, "a:hi"), record(AlarmState::UnackedCleared, "b:hi")])
            .is_empty());
        // a was acknowledged, b is gone, c appeared
        let a =
            Record { state: AlarmState::Acknowledged, ack_by: Some("x".into()), ..record(AlarmState::Active, "a:hi") };
        let out = c.reconcile(&[a, record(AlarmState::Active, "c:hi")]);
        let by: Vec<(&str, bool)> = out.iter().map(|e| (e.event.condition_name(), e.event.retain())).collect();
        assert_eq!(by, [("a:hi", true), ("c:hi", true), ("b:hi", false)]);
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn a_refresh_event_has_the_base_fields_and_a_device_folder_gets_only_its_own_conditions() {
        let c = Conditions::new();
        let mut s = sources();
        s.folders.insert("Plant/PLC2".into(), NodeId::new(2, "Plant.PLC2"));
        c.set_sources(s);
        c.follow(&row(AlarmEvent::Activated, record(AlarmState::Active, "level:hi")));
        let other = Record { tag: "Plant/PLC2/TEMP".into(), ..record(AlarmState::Active, "temp:hi") };
        c.follow(&row(AlarmEvent::Activated, other));
        assert_eq!(c.retained_for(&ObjectId::Server.into()).len(), 2);
        assert_eq!(c.retained_for(&NodeId::new(2, "Plant.PLC2")).len(), 1);
        assert_eq!(c.retained_for(&NodeId::new(2, "Plant.Nowhere")).len(), 0);
        let start = c.refresh_event(Kind::RefreshStart);
        assert!(start.is_refresh_start());
        assert_eq!(start.event_type_id(), &NodeId::from(ObjectTypeId::RefreshStartEventType));
        assert_eq!(
            start.get_field(
                &ObjectTypeId::BaseEventType.into(),
                AttributeId::Value,
                &NumericRange::None,
                &[q("SourceNode")]
            ),
            Variant::from(NodeId::from(ObjectId::Server))
        );
        assert_eq!(
            start.get_field(
                &ObjectTypeId::ConditionType.into(),
                AttributeId::Value,
                &NumericRange::None,
                &[q("Retain")]
            ),
            Variant::Empty
        );
    }

    #[test]
    fn event_ids_are_never_repeated() {
        let c = Conditions::new();
        let a = c.refresh_event(Kind::RefreshStart).event_id.clone();
        let b = c.refresh_event(Kind::RefreshEnd).event_id.clone();
        assert_ne!(a, b);
        assert_eq!(a.value.as_ref().map(Vec::len), Some(16));
    }

    #[test]
    fn the_condition_methods_are_known_by_id() {
        assert_eq!(method_of(&MethodId::ConditionType_ConditionRefresh.into()), Some(Method::Refresh));
        assert_eq!(method_of(&MethodId::ConditionType_ConditionRefresh2.into()), Some(Method::Refresh2));
        assert_eq!(method_of(&MethodId::AcknowledgeableConditionType_Acknowledge.into()), Some(Method::Refused));
        assert_eq!(method_of(&MethodId::ConditionType_AddComment.into()), Some(Method::Refused));
        assert_eq!(method_of(&MethodId::Server_GetMonitoredItems.into()), None);
        assert_eq!(method_of(&NodeId::new(2, "Plant.PLC1")), None);
    }
}
