//! Dynamic tags in the OPC UA server (TAG-13, D-650, #118).
//!
//! A client that reads or monitors `ns=2;s=Channel.Device.<address>[@type]`, a NodeId that is not in the address space, of a
//! device whose `dynamic_tags.enabled` is on, gets a value: [`IndexedTags`](crate::translate::IndexedTags) asks
//! [`DynamicNodes::ensure`] before it hands the request to the stack's node manager. `ensure` asks the engine to hold the
//! address ([`opencap_core::dynamic::DynamicTags::acquire`]: the driver's planner is the validator, the device's cap is the
//! bound) and puts a variable in the address space; the stack then finds the node and serves it as it serves any other.
//!
//! - **Not browsable.** The variable has no reference to a folder: `Browse` does not list it and `TranslateBrowsePaths` never
//!   finds it. Nothing but a Read or CreateMonitoredItems makes one.
//! - **Read only.** `AccessLevel = CurrentRead` for everybody, as every variable of this server; a Write is `BadNotWritable`.
//! - **The first Read waits** for the first value, up to the device's request budget (at most [`MAX_WAIT`]); a monitored item
//!   starts at `BadWaitingForInitialData` and gets the value as a data change. Nothing waits for a device that is demoted or
//!   for a node that is fenced (the gate the runtime gives).
//! - **Dropped when idle.** A tag with no monitored item left and no use for `idle_s` is deleted with its node every second
//!   ([`DynamicNodes::sweep`]). Two spellings of one address and type (`...400001` and `...400001@Word`) are two nodes of one
//!   engine tag.
//! - **Refusals** (`ensure`): feature off, unknown device or unparseable NodeId: not ours (`BadNodeIdUnknown`, as before);
//!   the driver's planner refuses the address or has no default type: `BadNodeIdInvalid`; the device is at its cap:
//!   `BadResourceUnavailable`; an anonymous session when `dynamic_tags_anonymous` is off: `BadUserAccessDenied`.
//!
//! Lock order: [`DynamicNodes`]' own lock, then the registry's, then the address space's. No lock is held across an await.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use opcua::server::address_space::{AccessLevel, NodeType, VariableBuilder};
use opcua::server::authenticator::UserToken;
use opcua::server::{MonitoredItemHandle, SubscriptionCache};
use opcua::types::{DataTypeId, NodeId, QualifiedName, StatusCode};
use tracing::{info, warn};

use opencap_core::config::{DType, Device, Tag};
use opencap_core::dynamic::{slot_name, split_spec, DynamicTags, Refusal, SpecError, SLOT_PREFIX};
use opencap_core::store::TagStoreReader;
use opencap_core::value::{Quality, TagValue};

use crate::manager::TagNodeManager;
use crate::status::OpcUaStatus;
use crate::values::{data_type_id, default_array, default_variant, shaped_value};

/// The longest a Read waits for the first value of a new dynamic tag.
pub const MAX_WAIT: Duration = Duration::from_secs(5);
/// How often the wait looks at the store.
const POLL: Duration = Duration::from_millis(20);
/// A refusal is logged once per device per this long (the counters count every one).
const LOG_EVERY: Duration = Duration::from_secs(10);

/// Is the device allowed to be asked for a value now? `false` for a device that is demoted or a node that is fenced: nothing
/// would be read, so a Read does not wait.
pub type Gate = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// What the node manager is given.
#[derive(Clone)]
pub struct DynamicConfig {
    pub registry: Arc<DynamicTags>,
    /// The published devices; only those with the feature on matter.
    pub devices: Arc<Vec<Device>>,
    /// `opcua_server.dynamic_tags_anonymous`
    pub anonymous: bool,
    pub gate: Option<Gate>,
    pub status: OpcUaStatus,
}

/// How a NodeId is judged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Judged {
    /// Not a dynamic tag: the stack answers as it always did.
    NotDynamic,
    /// A dynamic node, existing or just made.
    Node(Held),
    /// A dynamic address that is refused, with the status to answer.
    Refused(StatusCode),
}

/// The engine tag behind a dynamic node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub node: NodeId,
    pub device: String,
    pub key: String,
}

struct Prefix {
    /// `Channel.Device.`
    prefix: String,
    device: String,
    /// How long a Read waits for the first value of a tag of this device
    wait: Duration,
}

struct NodeEntry {
    device: String,
    key: String,
    data_type: DataTypeId,
    dims: Option<Vec<u32>>,
    /// A value of the store was put in the node (the node starts at "waiting for initial data").
    delivered: bool,
}

#[derive(Default)]
struct Inner {
    nodes: HashMap<NodeId, NodeEntry>,
    /// device -> key -> the nodes that show the tag
    by_key: HashMap<String, HashMap<String, Vec<NodeId>>>,
    /// monitored item -> its node
    items: HashMap<MonitoredItemHandle, NodeId>,
}

/// The dynamic nodes of one OPC UA server.
pub struct DynamicNodes {
    cfg: DynamicConfig,
    /// devices with the feature on, the longest `Channel.Device.` first
    prefixes: Vec<Prefix>,
    ns: OnceLock<u16>,
    store: OnceLock<TagStoreReader>,
    inner: Mutex<Inner>,
    logged: Mutex<HashMap<String, Instant>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A value of the store that says something (a reading, or why there is none), not the placeholder of a tag nobody read yet.
pub fn answered(tv: &TagValue) -> bool {
    tv.value.is_some() || tv.quality != Quality::Stale
}

impl DynamicNodes {
    pub fn new(cfg: DynamicConfig) -> Arc<Self> {
        let mut prefixes: Vec<Prefix> = cfg
            .devices
            .iter()
            .filter(|d| d.dynamic_enabled())
            .map(|d| Prefix {
                prefix: format!("{}.{}.", d.channel, d.name),
                device: d.id.clone(),
                // what a read of the device may take at most: every attempt of the request plus a second
                wait: Duration::from_millis(u64::try_from(d.timeout_ms.max(0)).unwrap_or(0))
                    .saturating_mul(u32::try_from(d.retries.max(0) + 1).unwrap_or(1))
                    .saturating_add(Duration::from_secs(1))
                    .min(MAX_WAIT),
            })
            .collect();
        // the longest prefix wins (a name cannot hold '.', so there is at most one match; this is the rule if it ever does)
        prefixes.sort_by_key(|p| std::cmp::Reverse(p.prefix.len()));
        Arc::new(Self {
            cfg,
            prefixes,
            ns: OnceLock::new(),
            store: OnceLock::new(),
            inner: Mutex::new(Inner::default()),
            logged: Mutex::new(HashMap::new()),
        })
    }

    /// Give the namespace index of the tags and the store the values are read from (the server does it before it runs).
    pub fn bind(&self, ns: u16, store: TagStoreReader) {
        let _ = self.ns.set(ns);
        let _ = self.store.set(store);
    }

    /// Dynamic nodes in the address space now.
    pub fn node_count(&self) -> usize {
        lock(&self.inner).nodes.len()
    }

    /// The device and the text after `Channel.Device.` of a NodeId of the tag namespace, for a device that has the feature on.
    fn locate<'a>(&'a self, id: &'a NodeId) -> Option<(&'a Prefix, &'a str)> {
        if Some(&id.namespace) != self.ns.get() {
            return None;
        }
        let opcua::types::Identifier::String(s) = &id.identifier else { return None };
        let s = s.as_ref();
        self.prefixes.iter().find_map(|p| s.strip_prefix(p.prefix.as_str()).map(|rest| (p, rest)))
    }

    /// Could this NodeId be a dynamic tag (the feature is on for its device and the text parses)? No tag is made.
    pub fn looks_dynamic(&self, id: &NodeId) -> bool {
        self.locate(id).is_some_and(|(_, rest)| split_spec(rest).is_ok())
    }

    fn log_refusal(&self, device: &str, address: &str, reason: &str, user: &UserToken, session: u32) {
        let now = Instant::now();
        let mut logged = lock(&self.logged);
        if logged.get(device).is_some_and(|at| now.duration_since(*at) < LOG_EVERY) {
            return;
        }
        logged.insert(device.to_string(), now);
        warn!(device, address, reason, user = %user.0, session, "opcua_server.dynamic_tag_refused");
    }

    /// Judge a NodeId of a request and, for a dynamic tag of a device that has the feature on, make sure its node exists.
    /// `nm` is the tag node manager the node goes into.
    pub fn ensure(&self, nm: &TagNodeManager, user: &UserToken, session: u32, id: &NodeId) -> Judged {
        let Some((prefix, rest)) = self.locate(id) else { return Judged::NotDynamic };
        let mut inner = lock(&self.inner);
        if let Some(entry) = inner.nodes.get(id) {
            let held = Held { node: id.clone(), device: entry.device.clone(), key: entry.key.clone() };
            if user.is_anonymous() && !self.cfg.anonymous {
                self.cfg.status.dynamic_refused("anonymous");
                self.log_refusal(&held.device, &held.key, "anonymous", user, session);
                return Judged::Refused(StatusCode::BadUserAccessDenied);
            }
            self.cfg.registry.touch(&held.device, &held.key);
            return Judged::Node(held);
        }
        // a configured tag, folder or property is the answer for its NodeId, whatever the text looks like
        if nm.address_space().read().node_exists(id) {
            return Judged::NotDynamic;
        }
        let spec = match split_spec(rest) {
            Ok(spec) => spec,
            Err(SpecError::Malformed(_) | SpecError::Reserved) => return Judged::NotDynamic,
        };
        if !self.cfg.registry.is_enabled(&prefix.device) {
            return Judged::NotDynamic;
        }
        if user.is_anonymous() && !self.cfg.anonymous {
            self.cfg.status.dynamic_refused("anonymous");
            self.log_refusal(&prefix.device, &spec.address, "anonymous", user, session);
            return Judged::Refused(StatusCode::BadUserAccessDenied);
        }
        let got = match self.cfg.registry.acquire(&prefix.device, &spec.address, spec.dtype) {
            Ok(got) => got,
            Err(Refusal::Off) => return Judged::NotDynamic,
            Err(refusal) => {
                self.cfg.status.dynamic_refused(refusal.reason());
                self.log_refusal(&prefix.device, &spec.address, refusal.reason(), user, session);
                if let Refusal::Cap { max } = &refusal {
                    // one entry in the event log when the cap is first reached, not one per refused client
                    self.log_cap(&prefix.device, *max);
                }
                return Judged::Refused(match refusal {
                    Refusal::Cap { .. } => StatusCode::BadResourceUnavailable,
                    _ => StatusCode::BadNodeIdInvalid,
                });
            }
        };
        let data_type = data_type_id(&Tag::new("", "", got.dtype));
        let name = rest.to_string();
        let ns = id.namespace;
        let mut space = nm.address_space().write();
        let mut b = VariableBuilder::new(id, QualifiedName::new(ns, name.as_str()), name.as_str())
            .data_type(data_type)
            .value(default_variant(data_type))
            .access_level(AccessLevel::CURRENT_READ)
            .user_access_level(AccessLevel::CURRENT_READ)
            .historizing(false)
            .minimum_sampling_interval(0.0)
            .description(format!("dynamic tag {} of {}", got.key, got.device_id));
        if let Some(dims) = &got.dims {
            b = b.value_rank(dims.len() as i32).array_dimensions(dims).value(default_array(data_type, dims));
        }
        // no `organized_by`, no `component_of`: nothing refers to the node, so no browse reaches it
        b.insert(&mut *space);
        if let Some(NodeType::Variable(v)) = space.find_mut(id) {
            v.set_data_value(shaped_value(data_type, got.dims.as_deref(), &TagValue::bad(Quality::Stale, None)));
        }
        drop(space);
        inner.nodes.insert(
            id.clone(),
            NodeEntry {
                device: got.device_id.clone(),
                key: got.key.clone(),
                data_type,
                dims: got.dims.clone(),
                delivered: false,
            },
        );
        inner.by_key.entry(got.device_id.clone()).or_default().entry(got.key.clone()).or_default().push(id.clone());
        self.cfg.status.set_dynamic_tags(self.cfg.registry.count());
        if got.created {
            info!(device = %got.device_id, address = %got.address, dtype = got.dtype.as_str(), user = %user.0, session,
                  "opcua_server.dynamic_tag_added");
        }
        Judged::Node(Held { node: id.clone(), device: got.device_id, key: got.key })
    }

    fn log_cap(&self, device: &str, max: usize) {
        let now = Instant::now();
        let mut logged = lock(&self.logged);
        let key = format!("cap:{device}");
        if logged.get(&key).is_some_and(|at| now.duration_since(*at) < Duration::from_secs(600)) {
            return;
        }
        logged.insert(key, now);
        warn!(device, max, "opcua_server.dynamic_tag_cap_reached");
    }

    /// Is a Write to this NodeId a write to a dynamic tag (an existing node, or an address of a device with the feature on)?
    /// It is refused `BadNotWritable` whichever: a write never makes a tag.
    pub fn is_write_target(&self, nm: &TagNodeManager, id: &NodeId) -> bool {
        if lock(&self.inner).nodes.contains_key(id) {
            return true;
        }
        self.looks_dynamic(id) && !nm.address_space().read().node_exists(id)
    }

    /// The device's value of the tag, if the store has one that says something.
    fn value_of(&self, held: &Held) -> Option<TagValue> {
        self.store.get()?.get(&slot_name(&held.device), &held.key).filter(answered)
    }

    /// Wait for the first value of the tag, up to the device's request budget (and not at all for a device the gate closes).
    /// `true`: there is one.
    pub async fn wait_first(&self, held: &Held) -> bool {
        if self.value_of(held).is_some() {
            return true;
        }
        let Some(prefix) = self.prefixes.iter().find(|p| p.device == held.device) else { return false };
        if self.cfg.gate.as_ref().is_some_and(|gate| !gate(&held.device)) {
            return false;
        }
        let deadline = Instant::now() + prefix.wait;
        loop {
            tokio::time::sleep(POLL).await;
            if self.value_of(held).is_some() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
        }
    }

    /// Put the store's value of the tag in its nodes now (a Read that waited, or an item created on a tag that has one), and
    /// tell the monitored items. `true` when there was a value.
    pub fn deliver(&self, nm: &TagNodeManager, subs: &SubscriptionCache, held: &Held) -> bool {
        let Some(tv) = self.value_of(held) else { return false };
        let batch = {
            let mut inner = lock(&self.inner);
            let Some(nodes) = inner.by_key.get(&held.device).and_then(|k| k.get(&held.key)).cloned() else {
                return false;
            };
            let mut batch = Vec::with_capacity(nodes.len());
            for node in nodes {
                if let Some(e) = inner.nodes.get_mut(&node) {
                    e.delivered = true;
                    batch.push((node, shaped_value(e.data_type, e.dims.as_deref(), &tv)));
                }
            }
            batch
        };
        crate::manager::set_values(nm, subs, batch);
        true
    }

    /// Monitored items were accepted on dynamic nodes: they hold the tags.
    pub fn items_added(&self, items: &[(MonitoredItemHandle, NodeId)]) {
        let mut inner = lock(&self.inner);
        for (handle, node) in items {
            let Some(e) = inner.nodes.get(node) else { continue };
            self.cfg.registry.add_items(&e.device, &e.key, 1);
            inner.items.insert(*handle, node.clone());
        }
    }

    /// Monitored items were deleted (a client's request, or its session closing).
    pub fn items_removed(&self, handles: impl IntoIterator<Item = MonitoredItemHandle>) {
        let mut inner = lock(&self.inner);
        for handle in handles {
            let Some(node) = inner.items.remove(&handle) else { continue };
            if let Some(e) = inner.nodes.get(&node) {
                self.cfg.registry.add_items(&e.device, &e.key, -1);
            }
        }
    }

    /// The values of a change batch of the dynamic slot of `device` as they go to the nodes that show them.
    pub fn nodes_of<'a>(
        &self,
        device: &str,
        changes: impl Iterator<Item = (&'a str, &'a TagValue)>,
        out: &mut HashMap<NodeId, (DataTypeId, Option<Vec<u32>>, TagValue)>,
    ) {
        let inner = lock(&self.inner);
        let Some(keys) = inner.by_key.get(device) else { return };
        for (key, tv) in changes {
            for node in keys.get(key).into_iter().flatten() {
                if let Some(e) = inner.nodes.get(node) {
                    out.insert(node.clone(), (e.data_type, e.dims.clone(), tv.clone()));
                }
            }
        }
    }

    /// Every dynamic node's value from the store (the change bus lagged), and the nodes that have had none yet and have one
    /// now (a value that arrived before its node was there is not on the bus any more).
    pub fn reload(&self, all: bool, out: &mut HashMap<NodeId, (DataTypeId, Option<Vec<u32>>, TagValue)>) {
        let Some(store) = self.store.get() else { return };
        let mut inner = lock(&self.inner);
        let Inner { nodes, .. } = &mut *inner;
        for (node, e) in nodes.iter_mut().filter(|(_, e)| all || !e.delivered) {
            if let Some(tv) = store.get(&slot_name(&e.device), &e.key).filter(answered) {
                e.delivered = true;
                out.insert(node.clone(), (e.data_type, e.dims.clone(), tv));
            }
        }
    }

    /// Drop the tags nobody holds: no monitored item and no use for the device's `idle_s`. Their nodes go from the address
    /// space and the engine stops reading them. Returns how many.
    pub fn sweep(&self, nm: &TagNodeManager) -> usize {
        let mut inner = lock(&self.inner);
        let idle = self.cfg.registry.sweep(Instant::now());
        for (device, key) in &idle {
            let nodes = inner.by_key.get_mut(device).and_then(|k| k.remove(key)).unwrap_or_default();
            {
                let mut space = nm.address_space().write();
                for node in &nodes {
                    space.delete(node, true);
                }
            }
            for node in nodes {
                inner.nodes.remove(&node);
                inner.items.retain(|_, n| *n != node);
            }
            self.cfg.registry.release(device, key);
            info!(device = %device, key = %key, reason = "idle", "opcua_server.dynamic_tag_removed");
        }
        inner.by_key.retain(|_, keys| !keys.is_empty());
        if !idle.is_empty() {
            self.cfg.status.set_dynamic_tags(self.cfg.registry.count());
        }
        idle.len()
    }

    /// The server stops (or starts): every dynamic node and tag goes; the sessions that held them are gone too.
    pub fn clear(&self) {
        let mut inner = lock(&self.inner);
        *inner = Inner::default();
        self.cfg.registry.clear();
        self.cfg.status.set_dynamic_tags(0);
    }

    /// The engine tag of the dtype `d` (for tests and the status).
    pub fn data_type_of(d: DType) -> DataTypeId {
        data_type_id(&Tag::new("", "", d))
    }

    /// The store slot name prefix: a change batch whose device name starts with it is a dynamic slot's.
    pub fn slot_device(device_name: &str) -> Option<&str> {
        device_name.strip_prefix(SLOT_PREFIX)
    }
}
