//! Device notifications on the engine's push path (D-497): what a sample of a notification means for the tags that read
//! its place.
//!
//! A [`Listener`] is the [`Receiver`](crate::conn::Receiver) of the connection while the device subscribes. A
//! notification names its place by a handle; the listener knows which tags read that place (one notification serves
//! every tag of an index group, offset and length) and turns each sample into one update for each of them with the
//! function a polled Read decodes with (`slice_value`), so type conversion and quality are those of a scan. The time is
//! the notification's own (a Windows FILETIME), else the arrival time when the device sent none. Samples reach the sink
//! in the order they arrived, all stamps and samples of a frame in one call.
//!
//! **Start up.** The router sends the current value of an on-change notification when it is added on a TwinCAT, but
//! nothing in ADS promises it, so the driver reads every notified place once as well. The two must not be put in the
//! wrong order: a sample that arrived before the answer of the Read is older than the value read, one that arrived after
//! it is newer. Until [`Listener::release`] the listener only holds what arrives (raw, bounded); `release` puts the
//! values read and the held frames in the order of the frames (`seq`) and then goes live.
//!
//! **Checks.** A notified place is read now and then ([`Listener::check`]) and compared with the last bytes the
//! listener has for it. A difference is a change nobody reported: the value read is delivered (it is the current value),
//! and when no notification of that place follows within the time a working one would take, the subscription is dead
//! ([`Listener::dead_suspect`]) and the driver asks the worker for a new connection, which adds every notification again.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use opentag_core::time::Timestamp;

use opentag_core::device_time::DeviceZone;
use opentag_core::push::{PushSink, PushUpdate};
use opentag_core::sync::lock;
use opentag_core::value::{now_utc, TagValue};

use crate::codec::{filetime_to_utc, Stamp};
use crate::conn::Receiver;
use crate::plan::Slice;

/// Samples held while a subscription starts. More than that is a flood before the first values: the oldest are dropped
/// and counted (the values read at start then give every tag its current value).
const HELD_MAX_SAMPLES: usize = 65_536;

/// One notified place and the tags that read it.
#[derive(Debug, Clone)]
pub struct Entry {
    pub group: u32,
    pub offset: u32,
    pub length: u32,
    /// What each tag reads from the place's bytes (`at` is 0) and the ADS base type of its variable.
    pub slices: Vec<(Slice, Option<u32>)>,
}

impl Entry {
    pub fn key(&self) -> (u32, u32, u32) {
        (self.group, self.offset, self.length)
    }

    pub fn tags(&self) -> impl Iterator<Item = &String> {
        self.slices.iter().map(|(s, _)| &s.tag)
    }
}

/// What reading a place gave: its bytes, or the code the device refused with, and the number of the frame that carried the
/// answer.
#[derive(Debug, Clone)]
pub struct PlaceRead {
    pub entry: usize,
    pub result: Result<Vec<u8>, u32>,
    pub seq: u64,
}

struct EntryState {
    entry: Entry,
    handle: Option<u32>,
    /// The bytes of the newest sample or value read, and the frame it came in.
    last: Option<Vec<u8>>,
    last_seq: u64,
    /// Samples the device sent for this place.
    samples: u64,
    /// `samples` at the time a check found a change nobody had reported.
    suspect: Option<u64>,
}

struct Held {
    seq: u64,
    stamps: Vec<Stamp>,
}

enum Phase {
    Holding { held: Vec<Held>, samples: usize },
    Live,
}

struct State {
    phase: Phase,
    entries: Vec<EntryState>,
    by_handle: HashMap<u32, usize>,
}

/// What the listener has counted, for the device's identity and the tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Samples of known handles delivered.
    pub samples: u64,
    /// Samples of a handle nobody knows (a notification that was deleted, a router that kept one).
    pub unknown: u64,
    /// Samples dropped while the subscription started.
    pub held_dropped: u64,
    /// Changes a check found that no notification had reported.
    pub unreported: u64,
}

pub struct Listener {
    sink: PushSink,
    zone: DeviceZone,
    state: Mutex<State>,
    samples: AtomicU64,
    unknown: AtomicU64,
    held_dropped: AtomicU64,
    unreported: AtomicU64,
}

fn value_of(zone: &DeviceZone, slice: &Slice, bytes: &[u8], base: Option<u32>, ts: Timestamp) -> TagValue {
    match crate::slice_value(zone, slice, bytes, base) {
        Ok(v) => TagValue::good(v, ts),
        Err(e) => TagValue::bad(e.quality, Some(ts)),
    }
}

impl Listener {
    pub fn new(sink: PushSink, zone: DeviceZone, entries: Vec<Entry>) -> Arc<Self> {
        let entries = entries
            .into_iter()
            .map(|entry| EntryState { entry, handle: None, last: None, last_seq: 0, samples: 0, suspect: None })
            .collect();
        Arc::new(Self {
            sink,
            zone,
            state: Mutex::new(State {
                phase: Phase::Holding { held: Vec::new(), samples: 0 },
                entries,
                by_handle: HashMap::new(),
            }),
            samples: AtomicU64::new(0),
            unknown: AtomicU64::new(0),
            held_dropped: AtomicU64::new(0),
            unreported: AtomicU64::new(0),
        })
    }

    pub fn counts(&self) -> Counts {
        Counts {
            samples: self.samples.load(Ordering::Relaxed),
            unknown: self.unknown.load(Ordering::Relaxed),
            held_dropped: self.held_dropped.load(Ordering::Relaxed),
            unreported: self.unreported.load(Ordering::Relaxed),
        }
    }

    /// The PLC gave notification `handle` for entry `entry`.
    pub fn set_handle(&self, entry: usize, handle: u32) {
        let mut st = lock(&self.state);
        st.entries[entry].handle = Some(handle);
        st.by_handle.insert(handle, entry);
    }

    /// The handles the PLC gave, in entry order.
    pub fn handles(&self) -> Vec<u32> {
        lock(&self.state).entries.iter().filter_map(|e| e.handle).collect()
    }

    /// The entries that have a notification: their index and place.
    pub fn notified(&self) -> Vec<(usize, (u32, u32, u32))> {
        lock(&self.state)
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.handle.is_some())
            .map(|(i, e)| (i, e.entry.key()))
            .collect()
    }

    /// Turn the bytes of one frame's stamps into updates, in order, and note them as the newest of their places.
    fn frame(&self, st: &mut State, seq: u64, stamps: &[Stamp], updates: &mut Vec<PushUpdate>) {
        let arrived = now_utc();
        for stamp in stamps {
            let ts = filetime_to_utc(stamp.filetime).unwrap_or(arrived);
            for sample in &stamp.samples {
                let Some(&i) = st.by_handle.get(&sample.handle) else {
                    self.unknown.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                self.samples.fetch_add(1, Ordering::Relaxed);
                let e = &mut st.entries[i];
                e.samples += 1;
                e.last_seq = seq;
                for (slice, base) in &e.entry.slices {
                    updates.push(PushUpdate {
                        tag: slice.tag.clone(),
                        value: value_of(&self.zone, slice, &sample.data, *base, ts),
                    });
                }
                e.last = Some(sample.data.clone());
            }
        }
    }

    /// A place's bytes (or the refusal of its Read) as updates for its tags, stamped with the time of arrival.
    fn read_updates(&self, e: &mut EntryState, result: &Result<Vec<u8>, u32>, seq: u64, out: &mut Vec<PushUpdate>) {
        let ts = now_utc();
        match result {
            Ok(bytes) => {
                for (slice, base) in &e.entry.slices {
                    out.push(PushUpdate {
                        tag: slice.tag.clone(),
                        value: value_of(&self.zone, slice, bytes, *base, ts),
                    });
                }
                e.last = Some(bytes.clone());
            }
            Err(code) => {
                let q = crate::quality_of_code(*code);
                for (slice, _) in &e.entry.slices {
                    out.push(PushUpdate { tag: slice.tag.clone(), value: TagValue::bad(q, Some(ts)) });
                }
                e.last = None;
            }
        }
        e.last_seq = seq;
    }

    /// The subscription is made: deliver what the Reads of the places gave and what arrived meanwhile, in the order of
    /// the frames, and from now on deliver what arrives.
    pub fn release(&self, reads: Vec<PlaceRead>) {
        let mut st = lock(&self.state);
        let held = match std::mem::replace(&mut st.phase, Phase::Live) {
            Phase::Holding { held, .. } => held,
            Phase::Live => Vec::new(),
        };
        enum Event {
            Read(PlaceRead),
            Frame(Vec<Stamp>),
        }
        let mut events: Vec<(u64, Event)> = reads.into_iter().map(|r| (r.seq, Event::Read(r))).collect();
        events.extend(held.into_iter().map(|h| (h.seq, Event::Frame(h.stamps))));
        events.sort_by_key(|(seq, _)| *seq);
        let mut updates = Vec::new();
        for (seq, event) in events {
            match event {
                Event::Read(r) => self.read_updates(&mut st.entries[r.entry], &r.result, seq, &mut updates),
                Event::Frame(stamps) => self.frame(&mut st, seq, &stamps, &mut updates),
            }
        }
        self.sink.push_all(updates);
    }

    /// Compare what a Read of the notified places gave with what the notifications said. A place whose bytes differ
    /// and that no newer frame has reported since the Read is delivered (it is the current value) and becomes a suspect.
    /// Returns how many places differed.
    pub fn check(&self, reads: Vec<PlaceRead>) -> usize {
        let mut st = lock(&self.state);
        let mut updates = Vec::new();
        let mut changed = 0;
        for r in reads {
            let e = &mut st.entries[r.entry];
            // a notification newer than the answer has the say
            if e.last_seq > r.seq {
                continue;
            }
            let Ok(bytes) = &r.result else { continue };
            if e.last.as_deref() == Some(bytes.as_slice()) {
                continue;
            }
            changed += 1;
            self.unreported.fetch_add(1, Ordering::Relaxed);
            if e.suspect.is_none() {
                e.suspect = Some(e.samples);
            }
            self.read_updates(e, &r.result, r.seq, &mut updates);
        }
        self.sink.push_all(updates);
        changed
    }

    /// After the time a working notification needs: a place whose change was found by a check and that has had no sample
    /// since is one the router does not report any more. Returns its description; places that were reported are cleared.
    pub fn dead_suspect(&self) -> Option<String> {
        let mut st = lock(&self.state);
        let mut dead = None;
        for e in &mut st.entries {
            match e.suspect {
                Some(then) if e.samples == then => {
                    dead.get_or_insert_with(|| {
                        format!("{:#x}:{:#x} ({} bytes)", e.entry.group, e.entry.offset, e.entry.length)
                    });
                }
                Some(_) => e.suspect = None,
                None => {}
            }
        }
        dead
    }

    /// True while some place has a change that nobody reported and the time to wait for a notification is not over.
    pub fn has_suspect(&self) -> bool {
        lock(&self.state).entries.iter().any(|e| e.suspect.is_some())
    }
}

impl Receiver for Listener {
    fn notification(&self, seq: u64, stamps: Vec<Stamp>) {
        let mut st = lock(&self.state);
        let count: usize = stamps.iter().map(|s| s.samples.len()).sum();
        match &mut st.phase {
            Phase::Holding { held, samples } => {
                held.push(Held { seq, stamps });
                *samples += count;
                // a flood before the first values: keep the newest
                while *samples > HELD_MAX_SAMPLES && held.len() > 1 {
                    let old = held.remove(0);
                    let n: usize = old.stamps.iter().map(|s| s.samples.len()).sum();
                    *samples -= n;
                    self.held_dropped.fetch_add(n as u64, Ordering::Relaxed);
                }
            }
            Phase::Live => {
                let mut updates = Vec::new();
                self.frame(&mut st, seq, &stamps, &mut updates);
                self.sink.push_all(updates);
            }
        }
    }

    fn closed(&self, why: &str) {
        self.sink.lost(format!("the connection to the router ended: {why}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Sample;
    use opentag_core::config::DType;
    use opentag_core::push::PushQueue;
    use opentag_core::value::{Quality, Value};

    fn slice(tag: &str, dtype: DType, len: usize) -> Slice {
        Slice { tag: tag.into(), dtype, at: 0, len, bit: None, dims: None }
    }

    fn entry(offset: u32, tags: &[(&str, DType)], len: u32) -> Entry {
        Entry {
            group: 0x4020,
            offset,
            length: len,
            slices: tags.iter().map(|(t, d)| (slice(t, *d, len as usize), None)).collect(),
        }
    }

    fn frame(handle: u32, ft: u64, data: &[u8]) -> Vec<Stamp> {
        vec![Stamp { filetime: ft, samples: vec![Sample { handle, data: data.to_vec() }] }]
    }

    fn setup(entries: Vec<Entry>) -> (Arc<PushQueue>, Arc<Listener>) {
        let q = PushQueue::new(1024);
        let l = Listener::new(q.open(), DeviceZone::Utc, entries);
        (q, l)
    }

    fn ints(updates: &[PushUpdate]) -> Vec<(String, i64)> {
        updates
            .iter()
            .map(|u| match u.value.value {
                Some(Value::Int(n)) => (u.tag.clone(), n),
                ref other => panic!("{other:?}"),
            })
            .collect()
    }

    const FT_2026: u64 = (1_767_225_600 + 11_644_473_600) * 10_000_000;

    #[test]
    fn a_read_and_the_frames_around_it_are_delivered_in_the_order_of_the_frames() {
        let (q, l) = setup(vec![entry(0, &[("A", DType::Uint16)], 2)]);
        l.set_handle(0, 7);
        // 1: a sample older than the read, 2: the read's answer, 3: a newer sample
        l.notification(1, frame(7, FT_2026, &[1, 0]));
        l.notification(3, frame(7, FT_2026 + 10_000, &[3, 0]));
        l.release(vec![PlaceRead { entry: 0, result: Ok(vec![2, 0]), seq: 2 }]);
        assert_eq!(ints(&q.take()), [("A".to_string(), 1), ("A".to_string(), 2), ("A".to_string(), 3)]);
        // live now
        l.notification(4, frame(7, FT_2026 + 20_000, &[4, 0]));
        let got = q.take();
        assert_eq!(ints(&got), [("A".to_string(), 4)]);
        assert_eq!(got[0].value.source_ts.unwrap().unix_millis(), 1_767_225_600_002);
    }

    #[test]
    fn several_stamps_and_samples_in_one_frame_keep_their_order_and_times() {
        let (q, l) = setup(vec![
            entry(0, &[("A", DType::Uint16)], 2),
            entry(2, &[("B", DType::Uint16), ("B2", DType::Int16)], 2),
        ]);
        l.set_handle(0, 1);
        l.set_handle(1, 2);
        l.release(vec![]);
        let stamps = vec![
            Stamp {
                filetime: FT_2026,
                samples: vec![Sample { handle: 1, data: vec![10, 0] }, Sample { handle: 2, data: vec![20, 0] }],
            },
            Stamp { filetime: FT_2026 + 5_000_000, samples: vec![Sample { handle: 1, data: vec![11, 0] }] },
            // a handle nobody knows, and a sample too short for its tag
            Stamp {
                filetime: FT_2026 + 6_000_000,
                samples: vec![Sample { handle: 99, data: vec![1] }, Sample { handle: 1, data: vec![1] }],
            },
        ];
        l.notification(5, stamps);
        let got = q.take();
        let tags: Vec<&str> = got.iter().map(|u| u.tag.as_str()).collect();
        assert_eq!(tags, ["A", "B", "B2", "A", "A"]);
        assert_eq!(got[3].value.source_ts.unwrap().unix_millis(), 1_767_225_600_500);
        assert_eq!(got[4].value.quality, Quality::BadDecode, "a short sample is a decode failure, as for a read");
        assert_eq!(l.counts().unknown, 1);
        assert_eq!(l.counts().samples, 4);
    }

    #[test]
    fn a_filetime_that_is_no_time_falls_back_to_the_arrival_time() {
        let (q, l) = setup(vec![entry(0, &[("A", DType::Uint16)], 2)]);
        l.set_handle(0, 1);
        l.release(vec![]);
        let before = now_utc();
        l.notification(1, frame(1, 0, &[1, 0]));
        let got = q.take();
        assert!(got[0].value.source_ts.unwrap() >= before);
    }

    #[test]
    fn a_check_delivers_a_change_nobody_reported_and_a_silent_place_is_found_dead() {
        let (q, l) = setup(vec![entry(0, &[("A", DType::Uint16)], 2), entry(2, &[("B", DType::Uint16)], 2)]);
        l.set_handle(0, 1);
        l.set_handle(1, 2);
        l.release(vec![
            PlaceRead { entry: 0, result: Ok(vec![1, 0]), seq: 1 },
            PlaceRead { entry: 1, result: Ok(vec![1, 0]), seq: 1 },
        ]);
        q.take();
        // nothing changed: nothing delivered
        assert_eq!(
            l.check(vec![
                PlaceRead { entry: 0, result: Ok(vec![1, 0]), seq: 10 },
                PlaceRead { entry: 1, result: Ok(vec![1, 0]), seq: 10 }
            ]),
            0
        );
        assert!(q.take().is_empty());
        // A changed and no notification came; B changed but a notification newer than the read came with it
        l.notification(11, frame(2, FT_2026, &[5, 0]));
        q.take();
        let n = l.check(vec![
            PlaceRead { entry: 0, result: Ok(vec![9, 0]), seq: 10 },
            PlaceRead { entry: 1, result: Ok(vec![4, 0]), seq: 10 },
        ]);
        assert_eq!(n, 1, "B was reported after the read, so the read says nothing about it");
        assert_eq!(ints(&q.take()), [("A".to_string(), 9)]);
        assert!(l.has_suspect());
        assert!(l.dead_suspect().is_some(), "no sample of A followed");
        // a sample of A arrives: it is alive
        l.notification(12, frame(1, FT_2026, &[10, 0]));
        assert!(l.dead_suspect().is_none());
        assert!(!l.has_suspect());
    }

    #[test]
    fn a_flood_while_starting_keeps_the_newest_and_counts_the_rest() {
        let (_q, l) = setup(vec![entry(0, &[("A", DType::Uint16)], 2)]);
        l.set_handle(0, 1);
        for i in 0..(HELD_MAX_SAMPLES as u64 + 10) {
            l.notification(i + 1, frame(1, FT_2026, &[1, 0]));
        }
        assert_eq!(l.counts().held_dropped, 10);
    }

    #[test]
    fn a_refused_read_gives_the_tag_a_bad_quality() {
        let (q, l) = setup(vec![entry(0, &[("A", DType::Uint16)], 2)]);
        l.set_handle(0, 1);
        l.release(vec![PlaceRead { entry: 0, result: Err(0x703), seq: 1 }]);
        assert_eq!(q.take()[0].value.quality, Quality::BadConfig);
    }
}
