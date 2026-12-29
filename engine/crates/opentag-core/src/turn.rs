//! Channels that share one medium take turns (CH-14, D-768): a radio or a slow line carries one request at a time, whichever
//! channel it is of.
//!
//! The channels of a `serialization_group` stand in a ring. The one whose turn it is sends up to `transactions_per_turn`
//! requests, then the next one that waits has its turn. A channel gives the rest of its turn away when it has nothing more to
//! send, and when it would keep the medium idle for a delay of its own (D-766).
//!
//! A channel asks for a turn while it holds its own wire (`crate::wire`), never the other way round, so there is at most one
//! request waiting for each channel. Giving up a wait, or being aborted in it, takes the request out of the ring.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, Weak};

use prometheus::{Counter, IntCounter};
use tokio::sync::Notify;

use crate::config::SerializationMode;
use crate::metrics::METRICS;
use crate::sync::lock;
use crate::value::mono;

/// The groups of the channels that run on this node.
#[derive(Default)]
pub struct TurnGroups {
    /// `serialization_mode: priority`; the workers that run follow a change.
    priority: Arc<AtomicBool>,
    groups: StdMutex<HashMap<String, Weak<Group>>>,
}

impl TurnGroups {
    pub fn set_mode(&self, mode: SerializationMode) {
        self.priority.store(mode == SerializationMode::Priority, Ordering::SeqCst);
    }

    pub fn mode(&self) -> SerializationMode {
        match self.priority.load(Ordering::SeqCst) {
            true => SerializationMode::Priority,
            false => SerializationMode::LoadBalanced,
        }
    }

    /// A place at the end of the ring of `group`, until the member is dropped.
    pub(crate) fn join(&self, group: &str, channel: &str, per_turn: i64) -> Member {
        let mut groups = lock(&self.groups);
        groups.retain(|_, g| g.strong_count() > 0);
        let shared = groups.get(group).and_then(Weak::upgrade).unwrap_or_else(|| {
            let new = Arc::new(Group { priority: self.priority.clone(), ring: StdMutex::default() });
            groups.insert(group.to_string(), Arc::downgrade(&new));
            new
        });
        let per_turn = per_turn.max(1) as u32;
        let turns = METRICS.serialization_turns.with_label_values(&[channel]);
        let owned = METRICS.serialization_owned.with_label_values(&[channel]);
        let granted = Arc::new(Notify::new());
        let mut ring = shared.lock();
        ring.next_id += 1;
        let id = ring.next_id;
        ring.places.push(Place {
            id,
            per_turn,
            waiting: false,
            more: 0,
            urgent: 0,
            granted: granted.clone(),
            turns: turns.clone(),
            owned: owned.clone(),
        });
        drop(ring);
        Member { name: group.to_string(), group: shared, id, per_turn, granted, turns, owned }
    }
}

/// What a grouped channel says of its turns (`GET /channels`, the tags of SYS-13).
#[derive(Debug, Clone, PartialEq)]
pub struct TurnStatus {
    pub group: String,
    pub transactions_per_turn: u32,
    /// It is this channel's turn now.
    pub owner: bool,
    /// Turns it had and the seconds they took, since the engine started (the metrics `serialization_*`).
    pub turns: u64,
    pub owned_seconds: f64,
}

struct Group {
    priority: Arc<AtomicBool>,
    ring: StdMutex<Ring>,
}

#[derive(Default)]
struct Ring {
    next_id: u64,
    places: Vec<Place>,
    /// Index in `places` where the search for the next turn begins.
    next: usize,
    turn: Option<Current>,
}

struct Place {
    id: u64,
    per_turn: u32,
    /// A request of the channel waits for a turn.
    waiting: bool,
    /// Requests of the channel that will ask in a moment (`Member::more`): the turn is kept for them.
    more: usize,
    /// Read-onces and writes under way (`Member::urgent`).
    urgent: usize,
    granted: Arc<Notify>,
    turns: IntCounter,
    owned: Counter,
}

/// Whose turn it is.
struct Current {
    id: u64,
    since: f64,
    /// Requests it may still send after the one on the medium.
    left: u32,
    /// Its request is on the medium.
    busy: bool,
}

impl Group {
    fn lock(&self) -> MutexGuard<'_, Ring> {
        lock(&self.ring)
    }
}

impl Ring {
    fn place(&mut self, id: u64) -> &mut Place {
        self.places.iter_mut().find(|p| p.id == id).expect("a member has its place until it is dropped")
    }

    fn has_turn(&self, id: u64) -> bool {
        self.turn.as_ref().is_some_and(|t| t.id == id)
    }

    fn on_the_medium(&self, id: u64) -> bool {
        self.turn.as_ref().is_some_and(|t| t.id == id && t.busy)
    }

    fn end_turn(&mut self) {
        if let Some(t) = self.turn.take() {
            self.place(t.id).owned.inc_by((mono() - t.since).max(0.0));
        }
    }

    /// Let the next request onto the medium, if it is free and there is one to come.
    fn grant(&mut self, priority: bool) {
        if let Some((id, left, busy)) = self.turn.as_ref().map(|t| (t.id, t.left, t.busy)) {
            if busy {
                return;
            }
            let place = self.place(id);
            if left > 0 && place.waiting {
                place.waiting = false;
                place.granted.notify_one();
                self.turn = self.turn.take().map(|t| Current { left: left - 1, busy: true, ..t });
                return;
            }
            if left > 0 && place.more > 0 {
                return; // it asks again in a moment
            }
            self.end_turn();
        }
        let n = self.places.len();
        let next = |ring: &Self, wanted: fn(&Place) -> bool| {
            (0..n).map(|i| (ring.next + i) % n).find(|i| ring.places[*i].waiting && wanted(&ring.places[*i]))
        };
        let urgent = if priority { next(self, |p| p.urgent > 0) } else { None };
        let Some(i) = urgent.or_else(|| next(self, |_| true)) else { return };
        self.next = (i + 1) % n;
        let place = &mut self.places[i];
        place.waiting = false;
        place.turns.inc();
        place.granted.notify_one();
        self.turn = Some(Current { id: place.id, since: mono(), left: place.per_turn - 1, busy: true });
    }
}

/// A channel's place in its group.
pub(crate) struct Member {
    name: String,
    group: Arc<Group>,
    id: u64,
    per_turn: u32,
    granted: Arc<Notify>,
    turns: IntCounter,
    owned: Counter,
}

impl Member {
    fn change(&self, change: impl FnOnce(&mut Ring)) {
        let mut ring = self.group.lock();
        change(&mut ring);
        ring.grant(self.group.priority.load(Ordering::SeqCst));
    }

    /// The medium for one request. One caller at a time: the channel's own wire sees to that.
    pub async fn take(&self) -> Turn<'_> {
        self.change(|ring| ring.place(self.id).waiting = true);
        // from here on a caller that goes away gives back what it waits for, or has got
        let turn = Turn(self);
        while !self.group.lock().on_the_medium(self.id) {
            self.granted.notified().await;
        }
        turn
    }

    /// The channel sends nothing for a while: the others need not wait for the rest of its turn.
    pub fn pass(&self) {
        self.change(|ring| {
            if ring.has_turn(self.id) && !ring.on_the_medium(self.id) {
                ring.end_turn();
            }
        });
    }

    /// While it lives, the channel is about to ask for another request, so its turn is kept for it.
    pub fn more(&self) -> Soon<'_> {
        self.group.lock().place(self.id).more += 1;
        Soon { member: self, count: |p| &mut p.more }
    }

    /// While it lives, somebody waits for this channel: with `serialization_mode: priority` it has the next turn.
    pub fn urgent(&self) -> Soon<'_> {
        self.group.lock().place(self.id).urgent += 1;
        Soon { member: self, count: |p| &mut p.urgent }
    }

    pub fn status(&self) -> TurnStatus {
        TurnStatus {
            group: self.name.clone(),
            transactions_per_turn: self.per_turn,
            owner: self.group.lock().has_turn(self.id),
            turns: self.turns.get(),
            owned_seconds: self.owned.get(),
        }
    }
}

impl Drop for Member {
    fn drop(&mut self) {
        self.change(|ring| {
            if ring.has_turn(self.id) {
                ring.end_turn();
            }
            let at = ring.places.iter().position(|p| p.id == self.id).expect("it is there until now");
            ring.places.remove(at);
            if ring.next > at {
                ring.next -= 1;
            }
            if ring.next >= ring.places.len() {
                ring.next = 0;
            }
        });
    }
}

/// The medium, or a wait for it.
pub(crate) struct Turn<'a>(&'a Member);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.change(|ring| {
            ring.place(self.0.id).waiting = false;
            if let Some(t) = ring.turn.as_mut().filter(|t| t.id == self.0.id) {
                t.busy = false;
            }
        });
    }
}

/// See [`Member::more`] and [`Member::urgent`].
pub(crate) struct Soon<'a> {
    member: &'a Member,
    count: fn(&mut Place) -> &mut usize,
}

impl Drop for Soon<'_> {
    fn drop(&mut self) {
        self.member.change(|ring| *(self.count)(ring.place(self.member.id)) -= 1);
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;

    use super::*;

    /// The turn, which must be there without waiting.
    fn now<'a>(m: &'a Member) -> Turn<'a> {
        m.take().now_or_never().expect("the medium is free")
    }

    #[tokio::test]
    async fn turns_go_round_with_the_requests_each_channel_may_send() {
        let groups = TurnGroups::default();
        let [a, b, c] = [("turn-A", 2), ("turn-B", 1), ("turn-C", 3)].map(|(name, n)| groups.join("radio", name, n));
        let log = StdMutex::new(String::new());
        let send = |m: Member, name: char, n: usize| {
            let log = &log;
            async move {
                let mut more = Some(m.more());
                for i in 1..=n {
                    if i == n {
                        more = None;
                    }
                    let _turn = m.take().await;
                    lock(log).push(name);
                    tokio::task::yield_now().await;
                }
                drop(more);
                m.status()
            }
        };
        let (a, b, c) = tokio::join!(send(a, 'a', 5), send(b, 'b', 3), send(c, 'c', 4));
        assert_eq!(*lock(&log), "aabcccaabcab");
        assert_eq!((a.group.as_str(), a.transactions_per_turn, a.owner), ("radio", 2, false));
        assert_eq!((a.turns, b.turns, c.turns), (3, 3, 2));
    }

    #[tokio::test]
    async fn a_turn_is_kept_for_what_is_announced_and_passed_on_when_nothing_is() {
        let groups = TurnGroups::default();
        let (a, b) = (groups.join("g", "turn-kept-A", 2), groups.join("g", "turn-kept-B", 1));
        let more = a.more();
        let first = now(&a);
        let mut other = std::pin::pin!(b.take());
        assert!(other.as_mut().now_or_never().is_none(), "one request at a time");
        drop(first);
        assert!(other.as_mut().now_or_never().is_none(), "A has announced its second one");
        assert!(a.status().owner && !b.status().owner);
        drop(now(&a));
        let got = other.as_mut().now_or_never().expect("A had its two");
        drop((got, more));
        // announced, and then not sent: a delay of its own
        let more = a.more();
        drop(now(&a));
        let mut other = std::pin::pin!(b.take());
        assert!(other.as_mut().now_or_never().is_none());
        a.pass();
        drop(other.as_mut().now_or_never().expect("A gave the rest away"));
        drop(more);
        assert_eq!((a.status().turns, b.status().turns), (2, 2));
    }

    #[tokio::test]
    async fn a_wait_that_is_given_up_leaves_the_ring_also_when_its_turn_had_come() {
        let groups = TurnGroups::default();
        let (a, b, c) = (groups.join("g", "t1", 1), groups.join("g", "t2", 1), groups.join("g", "t3", 1));
        let first = now(&a);
        let mut waiting = Box::pin(b.take());
        assert!(waiting.as_mut().now_or_never().is_none());
        drop(waiting);
        let mut granted = Box::pin(b.take());
        assert!(granted.as_mut().now_or_never().is_none());
        let mut last = Box::pin(c.take());
        assert!(last.as_mut().now_or_never().is_none());
        drop(first); // B has the turn and does not know it yet
        assert!(b.status().owner);
        drop(granted);
        drop(last.as_mut().now_or_never().expect("C is next"));
        // a channel that is stopped leaves no hole
        drop(last);
        drop(b);
        drop(now(&c));
        drop(now(&a));
    }

    #[tokio::test]
    async fn with_priority_the_channel_somebody_waits_for_has_the_next_turn() {
        for (mode, first) in [(SerializationMode::Priority, 'c'), (SerializationMode::LoadBalanced, 'b')] {
            let groups = TurnGroups::default();
            let [a, b, c] = ["p1", "p2", "p3"].map(|name| groups.join("g", name, 1));
            groups.set_mode(mode); // also for those that are there
            let busy = now(&a);
            let (mut at_b, mut at_c) = (Box::pin(b.take()), Box::pin(c.take()));
            assert!(at_b.as_mut().now_or_never().is_none() && at_c.as_mut().now_or_never().is_none());
            let _asked = c.urgent();
            drop(busy);
            let got = if b.status().owner { 'b' } else { 'c' };
            assert_eq!(got, first, "{mode:?}");
        }
    }

    #[tokio::test]
    async fn groups_do_not_wait_for_each_other() {
        let groups = TurnGroups::default();
        let (a, b) = (groups.join("g", "x1", 1), groups.join("h", "x2", 1));
        let _a = now(&a);
        let _b = now(&b);
    }
}
