//! How often the clients of this server want the tags of the devices with `scan_mode: client` (#111, D-769).
//!
//! The node manager says here what happens to a monitored item; this passes the tag and the interval on to
//! [`opentag_core::client_rates`], where the engine looks. That is all this server can do about it: it asks for a rate, and
//! what the device is really asked is decided in the engine.
//!
//! - The interval is the revised sampling interval. An item that samples with its subscription (-1) counts with the publishing
//!   interval the subscription has when the item is made or changed.
//! - An item that is disabled asks for nothing until it is switched on again.
//! - The requests go with the item, which goes with its subscription, its session or (see `lost.rs`) its lost connection,
//!   and all of them go when the server stops ([`ItemRates::close`]).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use opcua::server::MonitoredItemHandle;
use opcua::types::{MonitoringMode, NodeId};

use opentag_core::client_rates::{ClientRates, RateHolder};
use opentag_core::sync::lock;

/// Device id and tag name.
pub(crate) type Watched = (Arc<str>, Arc<str>);

struct Item {
    tag: Watched,
    ms: f64,
    enabled: bool,
}

pub struct ItemRates {
    /// The variables of the tags that follow their clients; every other node is not looked at.
    nodes: OnceLock<HashMap<NodeId, Watched>>,
    items: Mutex<HashMap<MonitoredItemHandle, Item>>,
    /// `None` once the server has stopped.
    holder: Mutex<Option<RateHolder>>,
}

fn number(handle: MonitoredItemHandle) -> u64 {
    u64::from(handle.subscription_id) << 32 | u64::from(handle.monitored_item_id)
}

impl ItemRates {
    pub(crate) fn new(registry: &Arc<ClientRates>) -> Arc<Self> {
        Arc::new(Self { nodes: OnceLock::new(), items: Mutex::default(), holder: Mutex::new(Some(registry.holder())) })
    }

    /// The address space is built: these variables follow their clients.
    pub(crate) fn bind(&self, nodes: HashMap<NodeId, Watched>) {
        let _ = self.nodes.set(nodes);
    }

    fn ask(&self, handle: MonitoredItemHandle, item: &Item) {
        let holder = lock(&self.holder);
        let Some(holder) = holder.as_ref() else { return };
        if item.enabled {
            holder.set(number(handle), &item.tag.0, &item.tag.1, item.ms);
        } else {
            holder.remove(number(handle));
        }
    }

    pub(crate) fn created(&self, handle: MonitoredItemHandle, node: &NodeId, ms: f64, mode: MonitoringMode) {
        let Some(tag) = self.nodes.get().and_then(|n| n.get(node)) else { return };
        let item = Item { tag: tag.clone(), ms, enabled: mode != MonitoringMode::Disabled };
        let mut items = lock(&self.items);
        self.ask(handle, &item);
        items.insert(handle, item);
    }

    pub(crate) fn changed(&self, handle: MonitoredItemHandle, ms: f64) {
        if let Some(item) = lock(&self.items).get_mut(&handle) {
            item.ms = ms;
            self.ask(handle, item);
        }
    }

    pub(crate) fn mode(&self, handle: MonitoredItemHandle, mode: MonitoringMode) {
        if let Some(item) = lock(&self.items).get_mut(&handle) {
            item.enabled = mode != MonitoringMode::Disabled;
            self.ask(handle, item);
        }
    }

    pub(crate) fn removed(&self, handle: MonitoredItemHandle) {
        if lock(&self.items).remove(&handle).is_some() {
            if let Some(holder) = lock(&self.holder).as_ref() {
                holder.remove(number(handle));
            }
        }
    }

    /// The server has stopped, and every session with it.
    pub(crate) fn close(&self) {
        let holder = lock(&self.holder).take();
        drop(holder);
        lock(&self.items).clear();
    }
}
