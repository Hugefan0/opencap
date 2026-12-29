//! How often the clients want a tag: what the scan mode `client` follows (#111, D-769).
//!
//! The north side (the OPC UA server) says, item by item, which tag a client watches and at which interval, through a
//! [`RateHolder`]. The channel worker of a device with `scan_mode: client` (`worker/client.rs`) asks for the fastest interval of
//! each tag and scans accordingly. Neither knows the other: this module holds numbers, no driver and no worker, and nothing in
//! it can reach a PLC.
//!
//! - A request lives as long as its item. The item is taken back with [`RateHolder::remove`], and a holder that is dropped (the
//!   server stopped) takes all of its requests with it: a request that nobody holds would keep a PLC busy for ever.
//! - The version of a device moves only when the fastest interval of one of its tags moves, not with every item: a second
//!   client at the same interval costs the worker nothing.
//! - What an interval may be is the worker's to say (`min_scan_ms`); here it is a number of milliseconds as asked.
//! - Memory only, and only for what is watched now.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use crate::sync::lock;

/// The longest interval kept, a day: a client can ask for any number.
pub const MAX_INTERVAL_MS: u32 = 86_400_000;

#[derive(Default)]
struct DeviceRates {
    /// The intervals asked for each tag, one for each item. Never an empty list.
    tags: HashMap<Arc<str>, Vec<u32>>,
    version: u64,
    /// The version the worker has: it is woken once for whatever comes after it.
    taken: u64,
    /// The worker that follows the device now.
    follower: Option<Arc<Notify>>,
}

impl DeviceRates {
    fn moved(&mut self) {
        let told = self.version != self.taken;
        self.version += 1;
        if let (false, Some(worker)) = (told, &self.follower) {
            worker.notify_one();
        }
    }

    fn add(&mut self, tag: &Arc<str>, ms: u32) {
        let asked = self.tags.entry(tag.clone()).or_default();
        let before = asked.iter().min().copied();
        asked.push(ms);
        if before.is_none_or(|b| ms < b) {
            self.moved();
        }
    }

    fn take(&mut self, tag: &str, ms: u32) {
        let Some(asked) = self.tags.get_mut(tag) else { return };
        let Some(at) = asked.iter().position(|a| *a == ms) else { return };
        asked.swap_remove(at);
        let now = asked.iter().min().copied();
        if now.is_none() {
            self.tags.remove(tag);
        }
        if now.is_none_or(|n| n > ms) {
            self.moved();
        }
    }
}

/// The registry: one for the node, shared by the north side and the channel workers.
#[derive(Default)]
pub struct ClientRates {
    devices: Mutex<HashMap<Arc<str>, DeviceRates>>,
}

impl ClientRates {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// A handle for one server: its requests are gone when it is dropped.
    pub fn holder(self: &Arc<Self>) -> RateHolder {
        RateHolder { registry: self.clone(), items: Mutex::default() }
    }

    /// The worker of `device` starts to follow it: it is woken when the version moves past what it has [taken](Self::take).
    /// The last one that asked is the one that is woken (a channel that is started again).
    pub fn follow(&self, device: &str) -> Arc<Notify> {
        let mut g = lock(&self.devices);
        let rates = g.entry(device.into()).or_default();
        let notify = Arc::new(Notify::new());
        rates.follower = Some(notify.clone());
        rates.taken = rates.version;
        notify
    }

    /// Moves with every change of the fastest interval of a tag of the device.
    pub fn version(&self, device: &str) -> u64 {
        lock(&self.devices).get(device).map_or(0, |d| d.version)
    }

    /// [`version`](Self::version), by the worker that reads the intervals next: it is woken again for what comes later.
    pub fn take(&self, device: &str) -> u64 {
        lock(&self.devices).get_mut(device).map_or(0, |d| {
            d.taken = d.version;
            d.version
        })
    }

    /// The fastest interval asked for each of `tags` (one block of the device: the lock is held for one block, not for a device
    /// of 200,000 tags). `None`: nobody watches it.
    pub fn fastest(&self, device: &str, tags: &[String]) -> Vec<Option<u32>> {
        let g = lock(&self.devices);
        match g.get(device).filter(|d| !d.tags.is_empty()) {
            None => vec![None; tags.len()],
            Some(d) => tags.iter().map(|t| d.tags.get(t.as_str())?.iter().min().copied()).collect(),
        }
    }

    /// Is any tag of the device watched?
    pub fn any(&self, device: &str) -> bool {
        lock(&self.devices).get(device).is_some_and(|d| !d.tags.is_empty())
    }

    /// Tags watched now, over every device.
    pub fn count(&self) -> usize {
        lock(&self.devices).values().map(|d| d.tags.len()).sum()
    }
}

struct Held {
    device: Arc<str>,
    tag: Arc<str>,
    ms: u32,
}

/// The requests of one server, by the number the server gives an item.
pub struct RateHolder {
    registry: Arc<ClientRates>,
    items: Mutex<HashMap<u64, Held>>,
}

impl RateHolder {
    /// The item `item` watches a tag every `ms` milliseconds; replaces what the item asked for before.
    pub fn set(&self, item: u64, device: &Arc<str>, tag: &Arc<str>, ms: f64) {
        // `as` keeps a NaN or a negative number at 0, and the worker's floor makes a rate of it
        let ms = (ms as u32).min(MAX_INTERVAL_MS);
        let mut items = lock(&self.items);
        let old = items.insert(item, Held { device: device.clone(), tag: tag.clone(), ms });
        if old.as_ref().is_some_and(|o| o.ms == ms && o.device == *device && o.tag == *tag) {
            return;
        }
        let mut g = lock(&self.registry.devices);
        // the new one first: a rate that only gets faster is one change, and no tag is without a client in between
        g.entry(device.clone()).or_default().add(tag, ms);
        if let Some(old) = old {
            if let Some(d) = g.get_mut(&old.device) {
                d.take(&old.tag, old.ms);
            }
        }
    }

    /// The item is gone, or watches nothing for now.
    pub fn remove(&self, item: u64) {
        let Some(old) = lock(&self.items).remove(&item) else { return };
        if let Some(d) = lock(&self.registry.devices).get_mut(&old.device) {
            d.take(&old.tag, old.ms);
        }
    }
}

impl Drop for RateHolder {
    fn drop(&mut self) {
        let items = std::mem::take(&mut *lock(&self.items));
        for old in items.into_values() {
            // the lock for one at a time: a server with 200,000 items does not hold up the workers
            if let Some(d) = lock(&self.registry.devices).get_mut(&old.device) {
                d.take(&old.tag, old.ms);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    fn s(text: &str) -> Arc<str> {
        text.into()
    }

    fn one(r: &ClientRates, tag: &str) -> Option<u32> {
        r.fastest("C/D", &[tag.to_string()])[0]
    }

    #[test]
    fn the_fastest_client_of_a_tag_counts_until_it_leaves() {
        let r = ClientRates::new();
        let (a, b) = (r.holder(), r.holder());
        a.set(1, &s("C/D"), &s("T"), 5000.0);
        b.set(1, &s("C/D"), &s("T"), 250.0);
        assert_eq!(one(&r, "T"), Some(250));
        assert_eq!(one(&r, "U"), None);
        b.set(1, &s("C/D"), &s("T"), 9000.0);
        assert_eq!(one(&r, "T"), Some(5000));
        a.remove(1);
        a.remove(1);
        assert_eq!(one(&r, "T"), Some(9000));
        b.remove(1);
        assert_eq!((one(&r, "T"), r.count(), r.any("C/D")), (None, 0, false));
    }

    #[test]
    fn a_holder_takes_its_requests_with_it() {
        let r = ClientRates::new();
        let (a, b) = (r.holder(), r.holder());
        for i in 0..10 {
            a.set(i, &s("C/D"), &s(&format!("T{i}")), 100.0);
        }
        b.set(1, &s("C/D"), &s("T1"), 700.0);
        drop(a);
        assert_eq!((r.count(), one(&r, "T1")), (1, Some(700)));
    }

    #[test]
    fn only_a_change_of_the_fastest_rate_is_a_change() {
        let r = ClientRates::new();
        let h = r.holder();
        h.set(1, &s("C/D"), &s("T"), 500.0);
        let v = r.version("C/D");
        h.set(1, &s("C/D"), &s("T"), 500.0);
        h.set(2, &s("C/D"), &s("T"), 500.0);
        h.set(3, &s("C/D"), &s("T"), 800.0);
        h.remove(3);
        h.remove(2);
        assert_eq!(r.version("C/D"), v);
        h.remove(1);
        assert!(r.version("C/D") > v);
    }

    #[test]
    fn a_number_that_makes_no_sense_is_brought_into_range() {
        let r = ClientRates::new();
        let h = r.holder();
        for (ask, kept) in [(f64::NAN, 0), (-1.0, 0), (f64::INFINITY, MAX_INTERVAL_MS), (99.9, 99)] {
            h.set(1, &s("C/D"), &s("T"), ask);
            assert_eq!(one(&r, "T"), Some(kept), "{ask}");
        }
    }

    #[test]
    fn a_worker_is_woken_once_for_all_that_comes_before_it_looks() {
        let r = ClientRates::new();
        let h = r.holder();
        h.set(0, &s("C/D"), &s("T0"), 500.0);
        let notify = r.follow("C/D");
        assert!(notify.notified().now_or_never().is_none(), "what was there before it reads anyway");
        for i in 1..100 {
            h.set(i, &s("C/D"), &s(&format!("T{i}")), 500.0);
        }
        assert!(notify.notified().now_or_never().is_some());
        h.remove(5);
        assert!(notify.notified().now_or_never().is_none());
        let v = r.take("C/D");
        assert_eq!(v, r.version("C/D"));
        h.remove(6);
        assert!(notify.notified().now_or_never().is_some());
    }
}
