//! The event buffer of one connection: events in the order they happened, at most `capacity` per class.
//!
//! An event is **selected** when a response that carries it has been built and **removed** when the master confirms that
//! response. A new request, or a confirm that does not come within the timeout, **releases** the selected events: they
//! are offered again. When a class is full the oldest event of that class is dropped and the overflow flag is set; it
//! stays set until the buffer is emptied by a confirm or the master takes a class 0 poll (the master then has the current
//! state, which is what events lost would have told it).

use std::collections::VecDeque;

use opencap_dnp3::encode::Reading;

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub id: u64,
    /// The position of the point in the map.
    pub point: usize,
    pub class: u8,
    pub reading: Reading,
    pub flags: u8,
    pub time_ms: u64,
    selected: bool,
}

#[derive(Debug)]
pub struct EventBuffer {
    events: VecDeque<Event>,
    capacity: usize,
    next_id: u64,
    overflow: bool,
    dropped: u64,
    /// Events put into the buffer, and events a master confirmed, since the buffer was made.
    pushed: u64,
    confirmed: u64,
    /// Events in the buffer per class (index 1 to 3).
    counts: [usize; 4],
}

impl EventBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            events: VecDeque::new(),
            capacity: capacity.max(1),
            next_id: 1,
            overflow: false,
            dropped: 0,
            pushed: 0,
            confirmed: 0,
            counts: [0; 4],
        }
    }

    /// Add an event (class 1 to 3). A full class loses its oldest event first.
    pub fn push(&mut self, point: usize, class: u8, reading: Reading, flags: u8, time_ms: u64) {
        debug_assert!((1..=3).contains(&class));
        let class = class.clamp(1, 3);
        if self.counts[usize::from(class)] >= self.capacity {
            if let Some(at) = self.events.iter().position(|e| e.class == class) {
                self.events.remove(at);
                self.counts[usize::from(class)] -= 1;
                self.dropped += 1;
                self.overflow = true;
            }
        }
        let id = self.next_id;
        self.next_id += 1;
        self.events.push_back(Event { id, point, class, reading, flags, time_ms, selected: false });
        self.counts[usize::from(class)] += 1;
        self.pushed += 1;
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Events dropped for lack of room since the buffer was made.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Events put into the buffer since it was made (those later dropped or confirmed included).
    pub fn pushed(&self) -> u64 {
        self.pushed
    }

    /// Events a master confirmed (and so took) since the buffer was made.
    pub fn confirmed(&self) -> u64 {
        self.confirmed
    }

    /// Whether events were lost and the master has not yet been given a way to catch up.
    pub fn overflow(&self) -> bool {
        self.overflow
    }

    /// Events were lost somewhere else (the change bus skipped some): say so as an overflow.
    pub fn mark_overflow(&mut self) {
        self.overflow = true;
    }

    /// The master read class 0: it has the current state of every point.
    pub fn clear_overflow(&mut self) {
        self.overflow = false;
    }

    /// Bit 1, 2 and 3 of the result: the class has events that no response carries yet.
    pub fn unselected_classes(&self) -> u8 {
        self.events.iter().filter(|e| !e.selected).fold(0u8, |m, e| m | (1 << e.class))
    }

    /// Select (in the order they happened) the unselected events `wanted` accepts, at most `limit`.
    pub fn select(&mut self, wanted: impl Fn(&Event) -> bool, limit: usize) -> Vec<Event> {
        let mut out = Vec::new();
        for e in self.events.iter_mut() {
            if out.len() >= limit {
                break;
            }
            if !e.selected && wanted(e) {
                e.selected = true;
                out.push(e.clone());
            }
        }
        out
    }

    /// The master confirmed the response that carried these events: they are gone.
    pub fn confirm(&mut self, ids: &[u64]) {
        let before = self.events.len();
        let counts = &mut self.counts;
        self.events.retain(|e| {
            let gone = ids.contains(&e.id);
            if gone {
                counts[usize::from(e.class)] -= 1;
            }
            !gone
        });
        self.confirmed += (before - self.events.len()) as u64;
        if before != self.events.len() && self.events.is_empty() {
            self.overflow = false;
        }
    }

    /// The response did not get its confirm: offer these events again.
    pub fn release(&mut self, ids: &[u64]) {
        for e in self.events.iter_mut() {
            if ids.contains(&e.id) {
                e.selected = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(b: &mut EventBuffer, class: u8, n: u64) {
        b.push(0, class, Reading::Count(n), 1, n);
    }

    #[test]
    fn events_come_out_in_order_and_go_when_confirmed() {
        let mut b = EventBuffer::new(10);
        push(&mut b, 1, 1);
        push(&mut b, 2, 2);
        push(&mut b, 1, 3);
        assert_eq!(b.unselected_classes(), 0b0110);
        let ids: Vec<u64> = b.select(|e| e.class == 1, 10).iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![1, 3]);
        assert_eq!(b.unselected_classes(), 0b0100, "selected events no longer set the class bit");
        assert!(b.select(|e| e.class == 1, 10).is_empty(), "an event is carried by one response");
        b.confirm(&ids);
        assert_eq!(b.len(), 1);
    }

    #[test]
    fn the_totals_count_what_came_in_what_a_master_took_and_what_was_lost() {
        let mut b = EventBuffer::new(2);
        for n in 0..3 {
            push(&mut b, 1, n);
        }
        assert_eq!((b.pushed(), b.dropped(), b.len(), b.confirmed()), (3, 1, 2, 0));
        let ids: Vec<u64> = b.select(|_| true, 10).iter().map(|e| e.id).collect();
        b.release(&ids);
        assert_eq!(b.confirmed(), 0, "a released event is offered again, not taken");
        b.confirm(&ids);
        assert_eq!((b.pushed(), b.confirmed(), b.len()), (3, 2, 0));
        b.confirm(&ids);
        assert_eq!(b.confirmed(), 2, "confirming nothing counts nothing");
    }

    #[test]
    fn released_events_are_offered_again() {
        let mut b = EventBuffer::new(10);
        push(&mut b, 1, 1);
        let ids: Vec<u64> = b.select(|_| true, 10).iter().map(|e| e.id).collect();
        b.release(&ids);
        assert_eq!(b.select(|_| true, 10).len(), 1);
    }

    #[test]
    fn a_limit_stops_the_selection() {
        let mut b = EventBuffer::new(10);
        for n in 0..5 {
            push(&mut b, 3, n);
        }
        assert_eq!(b.select(|_| true, 2).len(), 2);
        assert_eq!(b.select(|_| true, 100).len(), 3);
    }

    #[test]
    fn a_full_class_drops_its_oldest_event_and_sets_overflow() {
        let mut b = EventBuffer::new(3);
        for n in 0..5 {
            push(&mut b, 1, n);
        }
        push(&mut b, 2, 100);
        assert_eq!((b.len(), b.dropped(), b.overflow()), (4, 2, true));
        let first: Vec<u64> = b.select(|e| e.class == 1, 10).iter().map(|e| e.time_ms).collect();
        assert_eq!(first, vec![2, 3, 4], "the newest three stay");
        assert_eq!(b.select(|e| e.class == 2, 10).len(), 1, "another class is not touched");
    }

    #[test]
    fn overflow_ends_when_the_buffer_is_emptied_or_class_0_is_read() {
        let mut b = EventBuffer::new(1);
        push(&mut b, 1, 1);
        push(&mut b, 1, 2);
        assert!(b.overflow());
        let ids: Vec<u64> = b.select(|_| true, 10).iter().map(|e| e.id).collect();
        b.confirm(&ids);
        assert!(!b.overflow() && b.is_empty());
        b.mark_overflow();
        assert!(b.overflow());
        b.clear_overflow();
        assert!(!b.overflow());
    }
}
