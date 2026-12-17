//! The window of messages handed to rumqttc and not yet deleted from an outbox, shared by the MQTT link (QoS 1, a
//! sliding window of PUBACKs, D-620) and the Sparkplug edge node (QoS 0, a replay deleted as it is written, D-641).

use std::collections::{HashMap, VecDeque};
#[cfg(test)]
use std::time::Duration;

use prometheus::Histogram;
use tokio::time::Instant;

/// What the event loop reported about the messages handed to it (the owner's poller task turns rumqttc's events into these).
#[derive(Debug)]
pub enum LinkEvent {
    /// `Outgoing::Publish(pkid)`: rumqttc wrote the next message (`pkid` 0 for QoS 0).
    Sent(u16),
    /// PUBACK or PUBCOMP.
    Acked(u16),
    /// The connection is gone.
    Lost(String),
}

/// One message handed to the client, in the order it was handed over.
pub struct Slot {
    seq: u64,
    /// The outbox id; below 0 for a message that is not in the outbox (the link's own, a non-durable stream's).
    id: i64,
    /// QoS 0: nothing to wait for once it is written.
    qos0: bool,
    /// The event loop has written it (`Outgoing::Publish`); a message refused locally never is.
    sent: bool,
    pkid: Option<u16>,
    acked: bool,
    /// When it was handed over.
    at: Instant,
}

/// What the drain has handed to rumqttc and not yet deleted: a window of `max` slots in send order.
///
/// rumqttc reports `Outgoing::Publish(pkid)` for each publish in the order it wrote them, so the n-th event belongs to
/// the n-th message handed over that has not had one; `PubAck(pkid)` then names it. An acknowledgement marks its slot;
/// only the contiguous run of acknowledged slots at the front leaves the window (and the outbox), so a PUBACK that
/// overtakes another waits. The window holds at most `max` slots, acknowledged or not, which is what keeps rumqttc's
/// packet ids (1 to `max`, in turn) from meeting a message still in flight.
pub struct Pipe {
    pub slots: VecDeque<Slot>,
    /// `seq` of the front slot, and of the next one to be added.
    pub first_seq: u64,
    pub next_seq: u64,
    /// `seq` of the first slot that may still wait for its `Outgoing::Publish`.
    pub scan_seq: u64,
    pub by_pkid: HashMap<u16, u64>,
    /// Slots not acknowledged yet.
    pub unacked: usize,
    /// The id of the last outbox row handed to the client: the next refill continues after it.
    pub cursor: i64,
    pub max: usize,
    /// `mqtt_ack_seconds` of the link, when there is one.
    pub ack_seconds: Option<Histogram>,
}

impl Pipe {
    pub fn new(max: usize) -> Self {
        Self {
            slots: VecDeque::with_capacity(max),
            first_seq: 0,
            next_seq: 0,
            scan_seq: 0,
            by_pkid: HashMap::new(),
            unacked: 0,
            cursor: 0,
            max,
            ack_seconds: None,
        }
    }

    pub fn free(&self) -> usize {
        self.max.saturating_sub(self.slots.len())
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Rows of the outbox in the window, acknowledged or not: all of them are sent again by the next session.
    pub fn rows_in_flight(&self) -> usize {
        self.slots.iter().filter(|s| s.id >= 0).count()
    }

    pub fn push(&mut self, id: i64, qos0: bool, now: Instant) {
        self.slots.push_back(Slot { seq: self.next_seq, id, qos0, sent: false, pkid: None, acked: false, at: now });
        self.next_seq += 1;
        self.unacked += 1;
    }

    /// A slot that is done on arrival: the message was refused and will never be sent.
    pub fn push_rejected(&mut self, id: i64, now: Instant) {
        self.slots.push_back(Slot {
            seq: self.next_seq,
            id,
            qos0: false,
            sent: true,
            pkid: None,
            acked: true,
            at: now,
        });
        self.next_seq += 1;
    }

    pub fn on_event(&mut self, ev: LinkEvent) -> Option<String> {
        match ev {
            LinkEvent::Sent(pkid) => self.sent(pkid),
            LinkEvent::Acked(pkid) => self.acked(pkid),
            LinkEvent::Lost(e) => return Some(e),
        }
        None
    }

    /// rumqttc wrote the next message (`pkid` 0 for QoS 0).
    pub fn sent(&mut self, pkid: u16) {
        let mut at = self.scan_seq.saturating_sub(self.first_seq) as usize;
        while self.slots.get(at).is_some_and(|s| s.sent) {
            at += 1;
        }
        let Some(slot) = self.slots.get_mut(at) else { return };
        slot.sent = true;
        if slot.qos0 {
            slot.acked = true;
            self.unacked -= 1;
        } else {
            slot.pkid = Some(pkid);
            self.by_pkid.insert(pkid, slot.seq);
        }
        self.scan_seq = slot.seq + 1;
    }

    /// The broker acknowledged `pkid` (PUBACK, or PUBCOMP for QoS 2). One it does not know is ignored.
    pub fn acked(&mut self, pkid: u16) {
        let Some(seq) = self.by_pkid.remove(&pkid) else { return };
        if let Some(slot) = seq.checked_sub(self.first_seq).and_then(|i| self.slots.get_mut(i as usize)) {
            if !slot.acked {
                slot.acked = true;
                self.unacked -= 1;
                if let Some(h) = &self.ack_seconds {
                    h.observe(slot.at.elapsed().as_secs_f64());
                }
            }
        }
    }

    /// Take the acknowledged slots off the front, in order; their outbox ids (below 0 are not in the outbox).
    pub fn pop_acked(&mut self) -> Vec<i64> {
        let mut ids = Vec::new();
        while self.slots.front().is_some_and(|s| s.acked) {
            if let Some(s) = self.slots.pop_front() {
                if s.id >= 0 {
                    ids.push(s.id);
                }
                self.first_seq = s.seq + 1;
            }
        }
        ids
    }

    /// When the oldest slot still waiting for its acknowledgement was handed over.
    pub fn oldest_unacked(&self) -> Option<Instant> {
        self.slots.iter().find(|s| !s.acked).map(|s| s.at)
    }
}

#[cfg(test)]
mod pipe_tests {
    use super::*;

    pub fn now() -> Instant {
        Instant::now()
    }

    /// `n` QoS 1 slots with outbox ids 10, 11, ... handed over and written with packet ids 1, 2, ...
    pub fn sent(n: usize, max: usize) -> Pipe {
        let mut p = Pipe::new(max);
        for i in 0..n {
            p.push(10 + i as i64, false, now());
        }
        for i in 0..n {
            p.sent(1 + i as u16);
        }
        p
    }

    #[test]
    pub fn acknowledgements_in_order_leave_the_window_as_they_come() {
        let mut p = sent(4, 8);
        assert_eq!((p.free(), p.unacked), (4, 4));
        p.acked(1);
        p.acked(2);
        assert_eq!(p.pop_acked(), [10, 11]);
        assert_eq!((p.free(), p.unacked), (6, 2));
        p.acked(3);
        p.acked(4);
        assert_eq!(p.pop_acked(), [12, 13]);
        assert!(p.is_empty() && p.pop_acked().is_empty());
    }

    #[test]
    pub fn an_acknowledgement_that_overtakes_another_waits_for_it() {
        let mut p = sent(5, 8);
        p.acked(3);
        p.acked(2);
        p.acked(5);
        assert!(p.pop_acked().is_empty(), "packet 1 is still out: nothing may be deleted");
        // the acknowledged slots keep their place in the window: it does not open before the gap closes
        assert_eq!((p.free(), p.unacked), (3, 2));
        p.acked(1);
        assert_eq!(p.pop_acked(), [10, 11, 12], "the run up to the next gap");
        assert_eq!(p.rows_in_flight(), 2);
        p.acked(4);
        assert_eq!(p.pop_acked(), [13, 14]);
        assert!(p.is_empty());
    }

    #[test]
    pub fn the_window_never_holds_more_than_its_size_acknowledged_slots_included() {
        let mut p = sent(3, 3);
        assert_eq!(p.free(), 0);
        p.acked(2);
        p.acked(3);
        assert_eq!(p.free(), 0, "slot 1 is out, so 2 and 3 stay: packet ids cannot meet a message in flight");
        p.acked(1);
        p.pop_acked();
        assert_eq!(p.free(), 3);
    }

    #[test]
    pub fn an_unknown_or_repeated_acknowledgement_is_ignored() {
        let mut p = sent(2, 4);
        p.acked(9);
        p.acked(1);
        p.acked(1);
        assert_eq!(p.unacked, 1);
        assert_eq!(p.pop_acked(), [10]);
        p.acked(1);
        assert_eq!((p.unacked, p.rows_in_flight()), (1, 1));
    }

    #[test]
    pub fn a_qos0_message_is_done_when_it_is_written_and_a_refused_one_never_waits_for_an_event() {
        let mut p = Pipe::new(8);
        p.push(1, false, now());
        p.push_rejected(2, now());
        p.push(3, true, now()); // QoS 0
        p.push(4, false, now());
        // events come in write order: the refused message has none
        p.sent(7);
        p.sent(0);
        p.sent(8);
        assert_eq!(p.unacked, 2, "slot 1 and slot 4");
        assert!(p.pop_acked().is_empty());
        p.acked(7);
        assert_eq!(p.pop_acked(), [1, 2, 3]);
        p.acked(8);
        assert_eq!(p.pop_acked(), [4]);
    }

    #[test]
    pub fn a_packet_id_can_be_used_again_once_it_is_acknowledged() {
        let mut p = Pipe::new(2);
        p.push(1, false, now());
        p.push(2, false, now());
        p.sent(1);
        p.sent(2);
        p.acked(1);
        assert_eq!(p.pop_acked(), [1]);
        p.push(3, false, now());
        p.sent(1); // the id comes round again
        p.acked(2);
        assert!(p.pop_acked().len() == 1);
        p.acked(1);
        assert_eq!(p.pop_acked(), [3]);
        assert!(p.is_empty());
    }

    #[test]
    pub fn messages_outside_the_outbox_take_a_slot_but_are_never_deleted_from_it() {
        let mut p = Pipe::new(4);
        p.push(-1, false, now()); // online
        p.push(5, false, now());
        p.sent(1);
        p.sent(2);
        p.acked(2);
        assert!(p.pop_acked().is_empty());
        p.acked(1);
        assert_eq!(p.pop_acked(), [5]);
        assert_eq!(p.rows_in_flight(), 0);
    }

    #[test]
    pub fn the_oldest_message_still_waiting_is_the_one_that_times_out() {
        let t0 = now();
        let mut p = Pipe::new(4);
        p.push(1, false, t0);
        p.push(2, false, t0 + Duration::from_secs(5));
        p.sent(1);
        p.sent(2);
        assert_eq!(p.oldest_unacked(), Some(t0));
        p.acked(1);
        p.pop_acked();
        assert_eq!(p.oldest_unacked(), Some(t0 + Duration::from_secs(5)));
        p.acked(2);
        p.pop_acked();
        assert_eq!(p.oldest_unacked(), None);
    }

    #[test]
    pub fn a_lost_connection_is_a_failure_and_acknowledgements_are_not() {
        let mut p = sent(1, 2);
        assert_eq!(p.on_event(LinkEvent::Acked(1)), None);
        assert_eq!(p.on_event(LinkEvent::Lost("reset".into())), Some("reset".into()));
    }
}
