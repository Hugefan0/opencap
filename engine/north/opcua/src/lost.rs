//! The subscriptions that ended because their client went away without a word (D-769).
//!
//! The stack (async-opcua-server 0.19) does not tell the node managers about the items of a subscription whose lifetime ran
//! out: it empties the subscription first and then reports the items that are left, which are none. Without this, such items
//! would count against `max_monitored_items`, hold dynamic tags and ask a device for a rate until the server stops. So the
//! server's loop looks once a second whether the subscriptions of the items it holds are still there.

use std::collections::HashMap;
use std::sync::Mutex;

use opcua::server::{SubscriptionCache, SubscriptionState};
use opentag_core::sync::lock;

struct Owner {
    session: u32,
    /// Not found the last time; a subscription that moves to another session at that moment is found the next time.
    missed: bool,
}

/// The subscriptions with items of this server, and the session each was last seen in.
#[derive(Default)]
pub(crate) struct Subscriptions(Mutex<HashMap<u32, Owner>>);

impl Subscriptions {
    pub(crate) fn seen(&self, subscription: u32, session: u32) {
        lock(&self.0).insert(subscription, Owner { session, missed: false });
    }

    /// The subscriptions that are gone, each named once. `sessions` is how many sessions the server has had: the stack numbers them
    /// one after the other, which bounds the search for a subscription that a client transferred to another session.
    pub(crate) fn gone(&self, cache: &SubscriptionCache, sessions: u32) -> Vec<u32> {
        let lives = |session: u32, subscription: u32| {
            cache.get_session_subscriptions(session).is_some_and(|s| {
                let session = s.lock();
                session.get(subscription).is_some_and(|sub| sub.state() != SubscriptionState::Closed)
            })
        };
        self.sweep(lives, sessions)
    }

    fn sweep(&self, lives: impl Fn(u32, u32) -> bool, sessions: u32) -> Vec<u32> {
        let mut known = lock(&self.0);
        let last = known.values().map(|o| o.session).max().unwrap_or(0).saturating_add(sessions);
        let mut gone = Vec::new();
        for (&subscription, owner) in known.iter_mut() {
            if lives(owner.session, subscription) {
                owner.missed = false;
            } else if let Some(session) = (1..=last).rev().find(|s| lives(*s, subscription)) {
                *owner = Owner { session, missed: false };
            } else if owner.missed {
                gone.push(subscription);
            } else {
                owner.missed = true;
            }
        }
        for subscription in &gone {
            known.remove(subscription);
        }
        gone
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subscription_is_gone_when_no_session_has_it_twice_in_a_row() {
        let subs = Subscriptions::default();
        subs.seen(7, 3);
        subs.seen(8, 3);
        let both = |s: u32, _: u32| s == 3;
        assert!(subs.sweep(both, 1).is_empty());
        let only_7 = |s: u32, sub: u32| s == 3 && sub == 7;
        assert!(subs.sweep(only_7, 1).is_empty(), "missed once");
        assert!(subs.sweep(both, 1).is_empty(), "and found again");
        assert!(subs.sweep(only_7, 1).is_empty());
        assert_eq!(subs.sweep(only_7, 1), [8]);
        assert!(subs.sweep(only_7, 1).is_empty(), "named once");
    }

    #[test]
    fn a_subscription_that_moved_to_another_session_is_followed() {
        let subs = Subscriptions::default();
        subs.seen(7, 3);
        let moved = |s: u32, _: u32| s == 5;
        for _ in 0..3 {
            assert!(subs.sweep(moved, 2).is_empty());
        }
        assert_eq!(lock(&subs.0)[&7].session, 5);
    }
}
