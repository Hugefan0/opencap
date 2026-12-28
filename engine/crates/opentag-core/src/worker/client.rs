//! The scan mode `client` in the poll loop (#111, D-769): blocks move between schedule slots as the clients ask.
//!
//! The device is planned once, as for any scan mode. The rate group of the device's own rate holds every tag that follows the
//! clients, so only its blocks move, whole, and nothing is ever planned again:
//!
//! - **The rate of a block** is the fastest of what its tags need: what the clients ask for, at least `min_scan_ms`, and the
//!   device's rate for a tag nobody watches and for one with a rate of its own.
//! - **Slots**: one for each rate in use, after the rate groups and the slot of the dynamic tags. A slot's blocks are an entry of
//!   `RunnerState::groups` like those of a rate group. More than [`MAX_RATES`] different rates are rounded down to steps of two.
//! - **Not at every flap**: the blocks are sorted at most once a second, off the async threads, and a block is slowed down
//!   only after its slower rate has stood for [`SLOW_DOWN_AFTER_S`]. It is sped up at once.
//! - **Never faster than `min_scan_ms`**, also at a move: a moved block is left out of a cycle that comes too soon after its last
//!   read ([`ClientRun::ready`]).
//! - **Stale** is three times the rate of the block. A block that moved keeps the longer limit of the two until it is read
//!   in its new slot.
//!
//! Blocks a device reports by itself (subscribed) stay as they are: their rate is part of the subscription.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::Notify;
use tracing::debug;

use super::{Runner, Shared, STALE_FACTOR};
use crate::client_rates::ClientRates;
use crate::config::{Device, ScanMode};
use crate::driver::BlockRef;
use crate::scheduler::DeviceSchedule;
use crate::store::TagIndex;
use crate::sync::lock;
use crate::value::mono;

/// A subscription brings its items one after the other: wait this long for the rest of them.
const COLLECT_S: f64 = 0.1;
/// The shortest time between two sorts of the blocks.
const SORT_EVERY_S: f64 = 1.0;
/// How long a slower rate stands before a block is slowed down.
pub const SLOW_DOWN_AFTER_S: f64 = 5.0;
/// No rate is faster than this, whatever `min_scan_ms` says.
const FLOOR_MS: i64 = 10;
/// More different rates than this are rounded.
const MAX_RATES: usize = 16;

/// The fastest a client can make the engine read the device.
pub fn floor_ms(device: &Device) -> i64 {
    device.min_scan_ms.max(FLOOR_MS)
}

type BlockId = usize;

fn id(block: &BlockRef) -> BlockId {
    Arc::as_ptr(block).cast::<()>() as usize
}

pub(super) struct ClientRun {
    reg: Arc<ClientRates>,
    /// Woken by the registry when a rate moves.
    pub(super) notify: Arc<Notify>,
    /// The rate group of the device's own rate, and that rate.
    base: usize,
    base_ms: i64,
    floor_ms: i64,
    /// The index of the first slot of this module.
    first: usize,
    state: StdMutex<State>,
}

#[derive(Default)]
struct State {
    /// The version of the registry the blocks are sorted by; `None` before the first sort.
    seen: Option<u64>,
    /// When the version was first seen to have moved, and when the blocks were last sorted.
    moved_at: Option<f64>,
    sorted_at: Option<f64>,
    /// A block waits for this moment to be slowed down.
    recheck: Option<f64>,
    /// The rate of the slot `first + i`. It is taken for another rate once the slot is empty.
    rates: Vec<i64>,
    /// Since when a block could be slower.
    slower: HashMap<BlockId, f64>,
    /// When a slot was last read.
    read: HashMap<usize, f64>,
    /// The blocks that moved and were not read since: when they were last read.
    moved: HashMap<BlockId, Option<f64>>,
}

/// What a sort of the blocks found: the blocks of the base slot and of every other one, `None` when nothing moves.
struct Sorted {
    lists: Option<Vec<Vec<BlockRef>>>,
    rates: Vec<i64>,
    /// The blocks that move, with the slot they were in.
    moves: Vec<(BlockId, usize)>,
    /// The stale limits of their tags (as a rate) until they are read in the new slot.
    ages: Vec<(TagIndex, i64)>,
    recheck: Option<f64>,
}

impl ClientRun {
    pub(super) fn new(reg: &Arc<ClientRates>, device: &Device, rates_ms: &[i64]) -> Option<Self> {
        if device.scan_mode != ScanMode::Client || device.client_tags() == 0 {
            return None;
        }
        let floor_ms = floor_ms(device);
        let base_ms = device.scan_ms.max(device.min_scan_ms);
        Some(Self {
            reg: reg.clone(),
            notify: reg.follow(&device.id),
            base: rates_ms.iter().position(|r| *r == base_ms)?,
            base_ms,
            floor_ms,
            first: rates_ms.len() + 1,
            state: StdMutex::default(),
        })
    }

    fn slots(&self, extra: usize) -> impl Iterator<Item = usize> {
        std::iter::once(self.base).chain(self.first..self.first + extra)
    }

    /// Seconds until the blocks are to be sorted; `None`: nothing changed.
    pub(super) fn due_in(&self, device: &str, now: f64) -> Option<f64> {
        let version = self.reg.version(device);
        let mut st = lock(&self.state);
        let Some(seen) = st.seen else { return Some(0.0) };
        let changed = (seen != version).then(|| *st.moved_at.get_or_insert(now) + COLLECT_S);
        let due = match (changed, st.recheck) {
            (Some(a), Some(b)) => a.min(b),
            (a, b) => a.or(b)?,
        };
        Some(due.max(st.sorted_at.map_or(due, |at| at + SORT_EVERY_S)) - now)
    }

    /// `blocks` without those that were read less than the fastest rate ago (in the slot they came from).
    pub(super) fn ready(&self, blocks: Vec<BlockRef>, now: f64) -> Vec<BlockRef> {
        let st = lock(&self.state);
        if st.moved.is_empty() {
            return blocks;
        }
        let floor_s = self.floor_ms as f64 / 1000.0;
        let too_soon = |b: &BlockRef| st.moved.get(&id(b)).is_some_and(|at| at.is_some_and(|at| now < at + floor_s));
        blocks.into_iter().filter(|b| !too_soon(b)).collect()
    }

    /// The rate every block should have, in the order of `blocks`.
    fn wanted(&self, runner: &Runner, w: &Shared, blocks: &[Vec<BlockRef>]) -> Vec<i64> {
        let count = blocks.iter().map(Vec::len).sum();
        if !self.reg.any(&runner.id) {
            return vec![self.base_ms; count];
        }
        let mut out = Vec::with_capacity(count);
        for block in blocks.iter().flatten() {
            let asked = self.reg.fastest(&runner.id, block.tags());
            let need = block.tags().iter().zip(asked).map(|(name, ask)| match ask {
                Some(ms) if runner.tag(w, name).is_some_and(|t| runner.device.follows_clients(t)) => {
                    i64::from(ms).max(self.floor_ms)
                }
                _ => self.base_ms,
            });
            out.push(need.min().unwrap_or(self.base_ms));
        }
        let different: BTreeSet<i64> = out.iter().copied().filter(|r| *r != self.base_ms).collect();
        if different.len() > MAX_RATES {
            for rate in out.iter_mut().filter(|r| **r != self.base_ms) {
                *rate = step(self.floor_ms, *rate);
            }
        }
        out
    }

    /// Where every block belongs now. `blocks`: the base slot's and then those of the slots `first..`. Walks every tag of the
    /// device: not for an async thread.
    fn sort(&self, runner: &Runner, w: &Shared, blocks: Vec<Vec<BlockRef>>, now: f64) -> Sorted {
        let wanted = self.wanted(runner, w, &blocks);
        let mut st = lock(&self.state);
        let mut rates = st.rates.clone();
        let mut recheck: Option<f64> = None;
        let mut moves = Vec::new();
        let mut placed: Vec<(i64, BlockRef)> = Vec::with_capacity(wanted.len());
        let mut wanted = wanted.into_iter();
        let mut ages: Vec<(TagIndex, i64)> = Vec::new();
        let mut stay: Vec<bool> = vec![false; rates.len()];
        for (at, list) in blocks.into_iter().enumerate() {
            let (slot, rate) = if at == 0 { (self.base, self.base_ms) } else { (self.first + at - 1, rates[at - 1]) };
            for block in list {
                let mut to = wanted.next().unwrap_or(rate);
                let slow_down = (to > rate).then(|| *st.slower.entry(id(&block)).or_insert(now) + SLOW_DOWN_AFTER_S);
                match slow_down {
                    Some(at) if now < at => {
                        recheck = Some(recheck.map_or(at, |r: f64| r.min(at)));
                        to = rate;
                    }
                    _ => drop(st.slower.remove(&id(&block))),
                }
                if to != rate {
                    moves.push((id(&block), slot));
                    let limit = to.max(rate);
                    ages.extend(
                        block.tags().iter().filter_map(|t| Some((runner.registered(w).writer.index_of(t)?, limit))),
                    );
                } else if at > 0 {
                    stay[at - 1] = true;
                }
                placed.push((to, block));
            }
        }
        if moves.is_empty() {
            return Sorted { lists: None, rates, moves, ages, recheck };
        }
        // a rate keeps its slot; a new one takes a slot no block stays in, or one more
        let mut slot_of: HashMap<i64, usize> = HashMap::from([(self.base_ms, 0)]);
        for (i, rate) in rates.iter().enumerate().filter(|(i, _)| stay[*i]) {
            slot_of.insert(*rate, i + 1);
        }
        let new: BTreeSet<i64> = placed.iter().map(|(r, _)| *r).filter(|r| !slot_of.contains_key(r)).collect();
        for rate in new {
            let i = match (0..rates.len()).find(|i| !stay[*i]) {
                Some(i) => i,
                None => {
                    rates.push(rate);
                    stay.push(true);
                    rates.len() - 1
                }
            };
            (rates[i], stay[i]) = (rate, true);
            slot_of.insert(rate, i + 1);
        }
        let mut lists = vec![Vec::new(); rates.len() + 1];
        for (rate, block) in placed {
            lists[slot_of[&rate]].push(block);
        }
        Sorted { lists: Some(lists), rates, moves, ages, recheck }
    }
}

/// `rate` rounded down to `floor`, twice that, four times that...
fn step(floor: i64, rate: i64) -> i64 {
    let mut out = floor;
    while out * 2 <= rate {
        out *= 2;
    }
    out
}

impl Runner {
    /// Sort the blocks of a device that follows its clients, when it is time to. The rest: seconds until it is.
    pub(super) async fn client_step(self: &Arc<Self>, w: &Arc<Shared>, sched: &mut DeviceSchedule) -> Option<f64> {
        let client = self.client.as_ref()?;
        let wait = client.due_in(&self.id, mono())?;
        if wait > 0.0 {
            return Some(wait);
        }
        let version = client.reg.take(&self.id);
        let extra = lock(&client.state).rates.len();
        let blocks: Vec<Vec<BlockRef>> = {
            let st = self.state.lock().await;
            client.slots(extra).map(|i| st.groups.get(i).cloned().unwrap_or_default()).collect()
        };
        let sizes: Vec<usize> = blocks.iter().map(Vec::len).collect();
        let now = mono();
        let job = {
            let (runner, w) = (self.clone(), w.clone());
            move || runner.client.as_ref().map(|c| c.sort(&runner, &w, blocks, now))
        };
        let sorted = tokio::task::spawn_blocking(job).await;
        let mut st = self.state.lock().await;
        let mut cs = lock(&client.state);
        cs.sorted_at = Some(now);
        cs.moved_at = None;
        let same = client.slots(extra).zip(&sizes).all(|(i, n)| st.groups.get(i).map_or(0, Vec::len) == *n);
        let sorted = match sorted {
            Ok(Some(sorted)) if same => sorted,
            // the device rejected a block meanwhile (a `read_once`): sort again, a second from now
            _ => {
                cs.recheck = Some(now);
                return None;
            }
        };
        cs.seen = Some(version);
        cs.recheck = sorted.recheck;
        let Some(lists) = sorted.lists else { return None };
        for (block, from) in &sorted.moves {
            let last = cs.read.get(from).copied();
            cs.moved.entry(*block).or_insert(last);
        }
        self.set_max_age(w, &sorted.ages);
        // a slot that was taken for another rate starts again with that rate
        for (i, _) in cs.rates.iter().zip(&sorted.rates).enumerate().filter(|(_, (old, new))| old != new) {
            sched.remove(client.first + i);
        }
        cs.rates = sorted.rates;
        let slots: Vec<usize> = client.slots(cs.rates.len()).collect();
        st.groups.resize_with(client.first + cs.rates.len(), Vec::new);
        for ((i, slot), list) in slots.into_iter().enumerate().zip(lists) {
            let rate_s = if i == 0 { client.base_ms } else { cs.rates[i - 1] } as f64 / 1000.0;
            // a slot that starts goes on from when its blocks were last read
            let last = |b: &BlockRef| match cs.moved.get(&id(b)) {
                Some(at) => *at,
                None => cs.read.get(&slot).copied(),
            };
            let due = list.iter().map(|b| last(b).map_or(now, |at| at + rate_s)).fold(f64::INFINITY, f64::min).max(now);
            st.groups[slot] = list;
            if self.group_idle(&st, slot) {
                sched.remove(slot);
            } else {
                sched.insert(slot, rate_s, if due.is_finite() { due } else { now });
            }
        }
        debug!(channel = %w.channel, device = %self.id, blocks = sorted.moves.len(),
               ms = super::round1((mono() - now) * 1000.0), "device.client_rates");
        None
    }

    /// The blocks of `slot` were read: the stale limit of those that moved becomes that of their new rate.
    pub(super) fn client_read(&self, w: &Shared, slot: usize, rate_s: f64, blocks: &[BlockRef], started: f64) {
        let Some(client) = &self.client else { return };
        let mut st = lock(&client.state);
        if slot != client.base && slot < client.first {
            return;
        }
        st.read.insert(slot, started);
        if st.moved.is_empty() {
            return;
        }
        let rate_ms = (rate_s * 1000.0).round() as i64;
        let mut ages = Vec::new();
        for block in blocks {
            if st.moved.remove(&id(block)).is_some() {
                let writer = &self.registered(w).writer;
                ages.extend(block.tags().iter().filter_map(|t| Some((writer.index_of(t)?, rate_ms))));
            }
        }
        self.set_max_age(w, &ages);
    }

    /// The stale limits of tags whose block has another rate now.
    fn set_max_age(&self, w: &Shared, rates_ms: &[(TagIndex, i64)]) {
        let mut max_age = lock(&self.registered(w).max_age);
        for (tag, rate_ms) in rates_ms {
            if let Some(entry) = max_age.get_mut(*tag as usize) {
                entry.1 = STALE_FACTOR * *rate_ms as f64 / 1000.0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DType, Tag};

    fn run(reg: &Arc<ClientRates>) -> ClientRun {
        let mut d = Device::new("C/D", "C", "D", "fake", "192.0.2.1", 1, vec![Tag::new("T", "a", DType::Int16)]);
        (d.scan_mode, d.scan_ms, d.min_scan_ms) = (ScanMode::Client, 1000, 100);
        ClientRun::new(reg, &d, &[1000]).unwrap()
    }

    #[test]
    fn flapping_subscriptions_sort_the_blocks_at_most_once_a_second() {
        let reg = ClientRates::new();
        let c = run(&reg);
        assert_eq!(c.due_in("C/D", 0.0), Some(0.0), "sorted once when the device starts");
        let sorted = |at| {
            let mut st = lock(&c.state);
            (st.seen, st.sorted_at, st.moved_at) = (Some(reg.take("C/D")), Some(at), None);
        };
        sorted(0.0);
        assert_eq!(c.due_in("C/D", 0.5), None);
        let h = reg.holder();
        let mut sorts = 0;
        // a client that subscribes and unsubscribes every 10 ms for ten seconds
        for i in 0..1000 {
            let now = i as f64 / 100.0;
            h.set(1, &"C/D".into(), &"T".into(), 100.0);
            h.remove(1);
            if c.due_in("C/D", now).is_some_and(|wait| wait <= 0.0) {
                sorts += 1;
                sorted(now);
            }
        }
        assert!((8..=10).contains(&sorts), "{sorts}");
    }

    #[test]
    fn a_first_change_waits_for_the_rest_of_the_subscription() {
        let reg = ClientRates::new();
        let c = run(&reg);
        (lock(&c.state).seen, lock(&c.state).sorted_at) = (Some(0), Some(-100.0));
        let h = reg.holder();
        h.set(1, &"C/D".into(), &"T".into(), 100.0);
        assert!((c.due_in("C/D", 7.0).unwrap() - COLLECT_S).abs() < 1e-9);
        assert!(c.due_in("C/D", 7.05).unwrap() > 0.0);
        assert!(c.due_in("C/D", 7.0 + COLLECT_S).unwrap() <= 0.0);
    }

    #[test]
    fn a_device_without_a_tag_that_follows_is_a_periodic_one() {
        let reg = ClientRates::new();
        let mut d = Device::new("C/D", "C", "D", "fake", "192.0.2.1", 1, vec![Tag::new("T", "a", DType::Int16)]);
        assert!(ClientRun::new(&reg, &d, &[1000]).is_none());
        d.scan_mode = ScanMode::Client;
        assert!(ClientRun::new(&reg, &d, &[1000]).is_some());
        d.tags[0].scan_ms = Some(500);
        assert!(ClientRun::new(&reg, &d, &[1000]).is_none());
    }

    #[test]
    fn a_rate_is_rounded_down_and_never_below_the_floor() {
        let got: Vec<i64> = [100, 101, 199, 200, 999, 86_400_000].into_iter().map(|r| step(100, r)).collect();
        assert_eq!(got, [100, 100, 100, 200, 800, 52_428_800]);
    }
}
