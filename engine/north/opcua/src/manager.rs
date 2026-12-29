//! The node manager of the tag address space: an in-memory address space whose variables have the values of the tag store,
//! with a server-wide cap on monitored items (`BadTooManyMonitoredItems` per item) and the counters the status
//! page and `/metrics` show. The stack's own simple node manager has neither: its only cap is per subscription,
//! and it keeps a sampler thread for read callbacks this server never registers (D-396).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use opcua::server::address_space::{AddressSpace, NodeType};
use opcua::server::diagnostics::NamespaceMetadata;
use opcua::server::node_manager::memory::{InMemoryNodeManager, InMemoryNodeManagerBuilder, InMemoryNodeManagerImpl};
use opcua::server::node_manager::{
    MonitoredItemRef, MonitoredItemUpdateRef, NodeManagerBuilder, ParsedReadValueId, RequestContext, ServerContext,
    WriteNode,
};
use opcua::server::{CreateMonitoredItem, MonitoredItemHandle, SubscriptionCache};
use opcua::sync::RwLock;
use opcua::types::{
    AttributeId, DataEncoding, DataValue, MonitoringMode, NodeId, NumericRange, StatusCode, TimestampsToReturn,
};

use crate::client_rates::ItemRates;
use crate::clientwrite::{Asked, ClientWrites};
use crate::lost::Subscriptions;
use crate::status::OpcUaStatus;
use crate::translate::IndexedTagsBuilder;
use opentag_core::sync::lock;
use opentag_core::time::Timestamp;

/// Puts `values` in the address space and tells the monitored items. The stack's own `set_values` samples a value for
/// each item with the item's IndexRange, and the item then applies the range again, so a slice of an array was sliced
/// twice (`1:2` reported the third element alone). Here an item is given the whole value and slices it once (D-471).
///
/// An item with a sampling interval above 0 may park the value (D-490): the stack looks at it once, too early, and not
/// again until the node changes. So every such item that was given a value is also armed for a second look one
/// interval later ([`resample_held`]).
pub fn set_values(nm: &TagNodeManager, subscriptions: &SubscriptionCache, values: Vec<(NodeId, DataValue)>) {
    let mut space = nm.address_space().write();
    let mut changed = Vec::with_capacity(values.len());
    for (id, value) in values {
        if let Some(NodeType::Variable(v)) = space.find_mut(&id) {
            v.set_data_value(value);
            changed.push(id);
        }
    }
    let imp = nm.inner();
    // the items that were handed a value and may hold it back, with how far ahead of this clock the value's own
    // timestamp is (the stack counts the interval from the value's source timestamp)
    let mut maybe_held: Vec<(MonitoredItemHandle, Duration)> = Vec::new();
    {
        let items = lock(&imp.items);
        let mut notifier = subscriptions.data_notifier();
        for id in &changed {
            let Some(mut batch) = notifier.notify_for(id, AttributeId::Value) else { continue };
            for (handle, entry) in batch.entries() {
                let Some(value) = whole_value(&space, id, &entry.data_encoding) else { continue };
                if items.get(handle).is_some_and(|i| !i.interval.is_zero()) {
                    maybe_held.push((*handle, lead(&value)));
                }
                batch.data_value_to_item(value, handle);
            }
        }
        // the notifier hands the values to the subscriptions when it goes out of scope
    }
    imp.arm(&maybe_held);
}

fn whole_value(space: &AddressSpace, id: &NodeId, encoding: &DataEncoding) -> Option<DataValue> {
    space.find(id)?.as_node().get_attribute(TimestampsToReturn::Both, AttributeId::Value, &NumericRange::None, encoding)
}

/// How far the value's source timestamp is ahead of this machine's clock.
fn lead(value: &DataValue) -> Duration {
    value
        .source_timestamp
        .and_then(|t| Duration::try_from(Timestamp::from_filetime(t.ticks()) - Timestamp::now()).ok())
        .unwrap_or(Duration::ZERO)
}

/// Gives every item whose interval has run out since it was last given a value a second look: the node's current
/// value is handed to it again. An item that parked a value releases it now (the stack's check of the sampling
/// interval is then met); an item that parked nothing sees an unchanged value and does nothing.
pub fn resample_held(nm: &TagNodeManager, subscriptions: &SubscriptionCache) {
    let due = nm.inner().take_due(Instant::now());
    if due.is_empty() {
        return;
    }
    let mut by_node: HashMap<&NodeId, HashSet<MonitoredItemHandle>> = HashMap::new();
    for (handle, node) in &due {
        by_node.entry(node).or_default().insert(*handle);
    }
    let space = nm.address_space().read();
    let mut notifier = subscriptions.data_notifier();
    for (node, handles) in by_node {
        let Some(mut batch) = notifier.notify_for(node, AttributeId::Value) else { continue };
        for (handle, entry) in batch.entries() {
            if !handles.contains(handle) {
                continue;
            }
            if let Some(value) = whole_value(&space, node, &entry.data_encoding) {
                batch.data_value_to_item(value, handle);
            }
        }
    }
}

/// When the next monitored item is due for its second look.
pub fn next_look(nm: &TagNodeManager) -> Option<Instant> {
    nm.inner().next_due()
}

/// The tag node manager of the stack, which [`crate::translate::IndexedTags`] wraps (`handle.node_managers()
/// .get_of_type::<IndexedTags>()` finds the wrapper, `.tags()` this).
pub type TagNodeManager = InMemoryNodeManager<TagNodes>;

pub struct TagNodes {
    namespace: NamespaceMetadata,
    name: String,
    status: OpcUaStatus,
    max_items: usize,
    /// The value items this manager accepted (the cap counts them; an item of another attribute is not capped).
    items: Mutex<HashMap<MonitoredItemHandle, Item>>,
    /// The items that were given a value and are to be given it again once their interval has run out (D-490).
    looks: Mutex<Looks>,
    /// Where the intervals of the items go when a device follows its clients (#111).
    rates: Option<Arc<ItemRates>>,
    /// What clients write (`None`: nothing).
    writes: Option<Arc<ClientWrites>>,
    /// The subscriptions of the items, to notice one that ended without a word.
    subs: Subscriptions,
}

/// What the manager keeps of an accepted item.
struct Item {
    node: NodeId,
    /// The revised sampling interval; zero for 0 and for "the publishing interval", which park nothing.
    interval: Duration,
}

fn interval_of(ms: f64) -> Duration {
    if ms > 0.0 && ms.is_finite() {
        Duration::from_secs_f64(ms / 1000.0)
    } else {
        Duration::ZERO
    }
}

/// The second looks, ordered by when they are due; an item has at most one (a new change moves it).
#[derive(Default)]
struct Looks {
    seq: u64,
    by_due: BTreeMap<(Instant, u64), MonitoredItemHandle>,
    armed: HashMap<MonitoredItemHandle, (Instant, u64)>,
}

impl Looks {
    fn disarm(&mut self, handle: &MonitoredItemHandle) {
        if let Some(key) = self.armed.remove(handle) {
            self.by_due.remove(&key);
        }
    }
}

impl TagNodes {
    /// Arms the second look of each item: its interval from now, and from the value's own timestamp if that is ahead.
    fn arm(&self, handles: &[(MonitoredItemHandle, Duration)]) {
        if handles.is_empty() {
            return;
        }
        let now = Instant::now();
        let items = lock(&self.items);
        let mut looks = lock(&self.looks);
        for (handle, lead) in handles {
            let Some(item) = items.get(handle) else { continue };
            looks.disarm(handle);
            looks.seq += 1;
            let key = (now + item.interval + *lead, looks.seq);
            looks.by_due.insert(key, *handle);
            looks.armed.insert(*handle, key);
        }
    }

    fn forget(&self, handles: impl Iterator<Item = MonitoredItemHandle>) {
        let mut held = lock(&self.items);
        let mut looks = lock(&self.looks);
        for handle in handles {
            if let Some(rates) = &self.rates {
                rates.removed(handle);
            }
            held.remove(&handle);
            looks.disarm(&handle);
        }
        self.status.set_items(held.len());
    }

    /// Forgets the items of the subscriptions that ended without the stack saying so, and returns them; `sessions` as in
    /// [`crate::lost`].
    pub(crate) fn forget_lost(&self, cache: &SubscriptionCache, sessions: u32) -> Vec<MonitoredItemHandle> {
        let gone = self.subs.gone(cache, sessions);
        if gone.is_empty() {
            return Vec::new();
        }
        let lost: Vec<_> = lock(&self.items).keys().filter(|h| gone.contains(&h.subscription_id)).copied().collect();
        self.forget(lost.iter().copied());
        lost
    }

    /// The items whose second look is due at `now`, with their node; they are no longer armed.
    fn take_due(&self, now: Instant) -> Vec<(MonitoredItemHandle, NodeId)> {
        let items = lock(&self.items);
        let mut looks = lock(&self.looks);
        let mut due = Vec::new();
        while let Some(entry) = looks.by_due.first_entry() {
            if entry.key().0 > now {
                break;
            }
            let handle = entry.remove();
            looks.armed.remove(&handle);
            if let Some(item) = items.get(&handle) {
                due.push((handle, item.node.clone()));
            }
        }
        due
    }

    fn next_due(&self) -> Option<Instant> {
        let looks = lock(&self.looks);
        looks.by_due.keys().next().map(|(at, _)| *at)
    }
}

struct Builder {
    namespace: NamespaceMetadata,
    name: String,
    status: OpcUaStatus,
    max_items: usize,
    rates: Option<Arc<ItemRates>>,
    writes: Option<Arc<ClientWrites>>,
}

impl opcua::server::node_manager::memory::InMemoryNodeManagerImplBuilder for Builder {
    type Impl = TagNodes;

    fn build(mut self, context: ServerContext, address_space: &mut AddressSpace) -> TagNodes {
        {
            let mut tree = context.type_tree.write();
            self.namespace.namespace_index = tree.namespaces_mut().add_namespace(&self.namespace.namespace_uri);
        }
        address_space.add_namespace(&self.namespace.namespace_uri, self.namespace.namespace_index);
        TagNodes {
            namespace: self.namespace,
            name: self.name,
            status: self.status,
            max_items: self.max_items,
            items: Mutex::new(HashMap::new()),
            looks: Mutex::default(),
            rates: self.rates,
            writes: self.writes,
            subs: Subscriptions::default(),
        }
    }
}

/// The sampling interval of an item in milliseconds: its own, or the publishing interval of its subscription when it samples
/// with that (-1).
fn sampling_ms(context: &RequestContext, handle: MonitoredItemHandle, revised: f64) -> f64 {
    if revised >= 0.0 {
        return revised;
    }
    let session = context.subscriptions.get_session_subscriptions(context.session_id);
    // a subscription nobody knows any more: the slowest there is, so it makes nothing faster
    session
        .and_then(|s| s.lock().get(handle.subscription_id).map(|sub| sub.publishing_interval().as_secs_f64() * 1000.0))
        .unwrap_or(f64::INFINITY)
}

/// The builder for the server: `max_items` is the server-wide cap over every session; `path_index` answers
/// TranslateBrowsePathsToNodeIds from an index of the children of a big folder instead of the stack's walk over all of
/// them (D-600, [`crate::translate`]).
pub(crate) fn tag_node_manager(
    namespace: NamespaceMetadata,
    status: OpcUaStatus,
    max_items: usize,
    path_index: bool,
    dynamic: Option<crate::dynamic::DynamicConfig>,
    rates: Option<Arc<ItemRates>>,
    writes: Option<Arc<ClientWrites>>,
) -> impl NodeManagerBuilder {
    IndexedTagsBuilder {
        inner: Box::new(InMemoryNodeManagerBuilder::new(Builder {
            namespace,
            name: "opentag".into(),
            status,
            max_items,
            rates,
            writes,
        })),
        indexed: path_index,
        dynamic,
    }
}

#[async_trait]
impl InMemoryNodeManagerImpl for TagNodes {
    async fn init(&self, _address_space: &mut AddressSpace, _context: ServerContext) {}

    fn name(&self) -> &str {
        &self.name
    }

    fn namespaces(&self) -> Vec<NamespaceMetadata> {
        vec![self.namespace.clone()]
    }

    async fn create_value_monitored_items(
        &self,
        context: &RequestContext,
        address_space: &RwLock<AddressSpace>,
        items: &mut [&mut &mut CreateMonitoredItem],
    ) {
        // the whole value: the stack applies the item's IndexRange to the initial value itself, so a value read with
        // the range would be sliced twice (D-471; 1:2 of an array gave its third element alone)
        let whole: Vec<ParsedReadValueId> = items
            .iter()
            .map(|r| ParsedReadValueId { index_range: NumericRange::None, ..r.item_to_monitor().clone() })
            .collect();
        let to_read: Vec<&ParsedReadValueId> = whole.iter().collect();
        let values = self.read_values(context, address_space, &to_read, 0.0, TimestampsToReturn::Both).await;
        for (value, item) in values.into_iter().zip(items.iter_mut()) {
            if value.status() == StatusCode::BadAttributeIdInvalid {
                item.set_status(StatusCode::BadAttributeIdInvalid);
                continue;
            }
            if value.status() == StatusCode::BadNodeIdUnknown {
                // the stack's default would make this item Good and never report a value
                item.set_status(StatusCode::BadNodeIdUnknown);
                continue;
            }
            {
                let mut held = lock(&self.items);
                if held.len() >= self.max_items {
                    drop(held);
                    self.status.item_refused();
                    item.set_status(StatusCode::BadTooManyMonitoredItems);
                    continue;
                }
                self.subs.seen(item.handle().subscription_id, context.session_id);
                held.insert(
                    item.handle(),
                    Item {
                        node: item.item_to_monitor().node_id.clone(),
                        interval: interval_of(item.sampling_interval()),
                    },
                );
                self.status.set_items(held.len());
            }
            if let Some(rates) = &self.rates {
                let ms = sampling_ms(context, item.handle(), item.sampling_interval());
                rates.created(item.handle(), &item.item_to_monitor().node_id, ms, item.monitoring_mode());
            }
            item.set_initial_value(value);
            item.set_status(StatusCode::Good);
        }
    }

    async fn modify_monitored_items(&self, context: &RequestContext, items: &[&MonitoredItemUpdateRef]) {
        if let Some(it) = items.first() {
            self.subs.seen(it.handle().subscription_id, context.session_id);
        }
        if let Some(rates) = &self.rates {
            for it in items {
                rates.changed(it.handle(), sampling_ms(context, it.handle(), it.update().revised_sampling_interval));
            }
        }
        let mut held = lock(&self.items);
        for it in items {
            if let Some(item) = held.get_mut(&it.handle()) {
                item.interval = interval_of(it.update().revised_sampling_interval);
            }
        }
    }

    async fn set_monitoring_mode(&self, _context: &RequestContext, mode: MonitoringMode, items: &[&MonitoredItemRef]) {
        for it in items {
            if let Some(rates) = &self.rates {
                rates.mode(it.handle(), mode);
            }
        }
    }

    async fn delete_monitored_items(&self, _context: &RequestContext, items: &[&MonitoredItemRef]) {
        self.forget(items.iter().map(|it| it.handle()));
    }

    /// The address space is written by nobody: a variable has the value of the tag store. The value of a variable goes to
    /// [`ClientWrites`] where there is one, and is `BadNotWritable` where there is none (ADR-0008, RFC 0002 section 9). A node that is not
    /// a variable, or does not exist, gets its own status.
    async fn write(
        &self,
        context: &RequestContext,
        address_space: &RwLock<AddressSpace>,
        nodes_to_write: &mut [&mut WriteNode],
    ) -> Result<(), StatusCode> {
        let mut asked = Vec::new();
        {
            let mut space = address_space.write();
            let tree = context.type_tree.read();
            for (i, write) in nodes_to_write.iter_mut().enumerate() {
                let sent = write.value();
                let is_value = sent.attribute_id == AttributeId::Value
                    && matches!(space.find(&sent.node_id), Some(NodeType::Variable(_)));
                if is_value && self.writes.is_some() {
                    let in_part = sent.index_range.has_range();
                    asked.push((i, Asked { node: sent.node_id.clone(), value: sent.value.clone(), in_part }));
                    continue;
                }
                // The stack checks the user's access level first and answers BadUserAccessDenied; here the node's own
                // AccessLevel lacks CurrentWrite for everybody, which Part 4 5.10.4 answers with BadNotWritable.
                let status = match space.validate_node_write(context, sent, &*tree) {
                    Err(StatusCode::BadUserAccessDenied) | Ok(_) => StatusCode::BadNotWritable,
                    Err(e) => e,
                };
                write.set_status(status);
            }
        }
        // the locks are free again: a write waits for the PLC
        let Some(writes) = self.writes.as_ref().filter(|_| !asked.is_empty()) else { return Ok(()) };
        let (at, items): (Vec<usize>, Vec<Asked>) = asked.into_iter().unzip();
        for (i, status) in at.into_iter().zip(writes.write(context, items).await) {
            nodes_to_write[i].set_status(status);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nodes() -> TagNodes {
        TagNodes {
            namespace: NamespaceMetadata::default(),
            name: "t".into(),
            status: OpcUaStatus::default(),
            max_items: usize::MAX,
            items: Mutex::default(),
            looks: Mutex::default(),
            rates: None,
            writes: None,
            subs: Subscriptions::default(),
        }
    }

    fn handle(n: u32) -> MonitoredItemHandle {
        MonitoredItemHandle { subscription_id: 1, monitored_item_id: n }
    }

    fn add(nm: &TagNodes, n: u32, ms: f64) {
        nm.items
            .lock()
            .unwrap()
            .insert(handle(n), Item { node: NodeId::new(2, format!("N{n}")), interval: interval_of(ms) });
    }

    #[test]
    fn intervals_that_park_nothing_are_zero() {
        assert_eq!(interval_of(0.0), Duration::ZERO);
        assert_eq!(interval_of(-1.0), Duration::ZERO);
        assert_eq!(interval_of(f64::NAN), Duration::ZERO);
        assert_eq!(interval_of(500.0), Duration::from_millis(500));
    }

    #[test]
    fn a_look_is_due_one_interval_after_the_last_value_and_only_once() {
        let nm = nodes();
        add(&nm, 1, 500.0);
        let t0 = Instant::now();
        nm.arm(&[(handle(1), Duration::ZERO)]);
        let due = nm.next_due().unwrap();
        assert!(due >= t0 + Duration::from_millis(500));
        assert!(nm.take_due(t0 + Duration::from_millis(100)).is_empty());
        let got = nm.take_due(due);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, handle(1));
        assert!(nm.take_due(due + Duration::from_secs(10)).is_empty(), "the look is taken once");
        assert!(nm.next_due().is_none());
    }

    #[test]
    fn a_new_value_moves_the_look_and_does_not_add_one() {
        let nm = nodes();
        add(&nm, 1, 500.0);
        nm.arm(&[(handle(1), Duration::ZERO)]);
        let first = nm.next_due().unwrap();
        std::thread::sleep(Duration::from_millis(5));
        nm.arm(&[(handle(1), Duration::ZERO)]);
        assert!(nm.next_due().unwrap() > first);
        assert_eq!(nm.looks.lock().unwrap().by_due.len(), 1);
    }

    #[test]
    fn a_value_stamped_ahead_of_the_clock_is_looked_at_after_its_stamp() {
        let nm = nodes();
        add(&nm, 1, 500.0);
        let t0 = Instant::now();
        nm.arm(&[(handle(1), Duration::from_secs(2))]);
        assert!(nm.next_due().unwrap() >= t0 + Duration::from_millis(2500));
    }

    #[test]
    fn an_item_that_is_gone_gets_no_look() {
        let nm = nodes();
        add(&nm, 2, 100.0);
        // item 3 was never accepted by this manager
        nm.arm(&[(handle(3), Duration::ZERO), (handle(2), Duration::ZERO)]);
        let due = nm.take_due(Instant::now() + Duration::from_secs(1));
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].0, handle(2));
        nm.arm(&[(handle(2), Duration::ZERO)]);
        nm.items.lock().unwrap().remove(&handle(2));
        nm.looks.lock().unwrap().disarm(&handle(2));
        assert!(nm.next_due().is_none());
    }

    /// The cost of arming a second look for every item of a full update: `cargo test --release -p
    /// opentag-north-opcua --lib arming_cost -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn arming_cost_for_250k_items() {
        let nm = nodes();
        let n = 250_000u32;
        for i in 0..n {
            add(&nm, i, 1000.0);
        }
        let all: Vec<_> = (0..n).map(|i| (handle(i), Duration::ZERO)).collect();
        let t = Instant::now();
        nm.arm(&all);
        let first = t.elapsed();
        let t = Instant::now();
        nm.arm(&all);
        let again = t.elapsed();
        let t = Instant::now();
        let due = nm.take_due(Instant::now() + Duration::from_secs(5));
        println!(
            "arm 250k items: {first:?}, move them: {again:?}, take them due: {:?} ({} items)",
            t.elapsed(),
            due.len()
        );
    }
}
