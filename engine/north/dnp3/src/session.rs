//! The application layer of one master's connection: one request fragment in, at most one response fragment out.
//!
//! Pure with respect to the network (no sockets, no clock of its own: `now` is passed in) and **read-only**: the only
//! thing it reads is a [`TagSource`], and nothing it does reaches the tag store or a driver. Every request that is not a
//! READ is answered here, and answered with a refusal:
//!
//! | request | answer |
//! |---|---|
//! | READ | the data asked for (see [`Session::handle`]); unknown objects: IIN2.1, bad ranges and qualifiers: IIN2.2 |
//! | CONFIRM | releases the events of the response it confirms, and sends the next fragment of a long response |
//! | WRITE of g80v1 clearing IIN1.7 (DEVICE_RESTART) | done: the only thing a master can change, and it is in this session only |
//! | any other WRITE | IIN2.0 for the clock (g50), else IIN2.1 (the object is not writable); nothing is written |
//! | SELECT, OPERATE, DIRECT_OPERATE | the control objects echoed back with status NOT_SUPPORTED (4) |
//! | DIRECT_OPERATE_NR and the other "no response" requests | refused, and, as the standard says, no response |
//! | freeze, restart, application, file, authentication, ASSIGN_CLASS, RECORD_CURRENT_TIME | IIN2.0 |
//! | ENABLE and DISABLE_UNSOLICITED of class 1, 2 or 3 (g60v2 to v4) | with [`SessionConfig::unsolicited`]: the classes are switched, answered with the IIN; without it IIN2.0 |
//! | DELAY_MEASURE | g52v2 with a delay of 0 ms (it measures, it sets nothing) |
//!
//! **Unsolicited responses** (IEEE 1815 section 4.4): once a master has enabled a class, [`Session::poll_unsolicited`] makes
//! one UNSOLICITED_RESPONSE (function 0x82, UNS and CON set, its own sequence number) of the events of the enabled classes,
//! and sends no other until the master's CONFIRM with UNS set. Without it, after `confirm_timeout` the events go back into the
//! buffer and are offered again. A solicited response that waits for its CONFIRM holds unsolicited reporting back, and the
//! events of an unsolicited response are not offered to a poll while it is in flight. Nothing here makes the outstation say
//! more than a poll would: the events are the ones the buffer holds.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use opencap_core::config::dnp3_server::Dnp3PointType;
use opencap_core::store::{ChangeBatch, TagStoreReader};
use opencap_core::value::TagValue;
use opencap_dnp3::encode::{self, flags, Builder, Control, Iin, Part, RESPONSE};
use opencap_dnp3::request::{self, function, Block, Range, RequestHeader};

use crate::events::EventBuffer;
use crate::map::{kind_of_group, PointMap};
use crate::value::{report, Reported};

/// Where a request gets a tag's value.
pub trait TagSource: Send + Sync {
    fn get(&self, device: &str, tag: &str) -> Option<TagValue>;
}

impl TagSource for TagStoreReader {
    fn get(&self, device: &str, tag: &str) -> Option<TagValue> {
        TagStoreReader::get(self, device, tag)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SessionConfig {
    /// The largest application fragment sent, header included.
    pub max_fragment: usize,
    /// Events kept per class.
    pub event_capacity: usize,
    /// How long a response waits for its CONFIRM.
    pub confirm_timeout: Duration,
    /// Answer ENABLE_UNSOLICITED and send unsolicited responses to a master that enabled them (`dnp3_server.unsolicited`).
    pub unsolicited: bool,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self { max_fragment: 2048, event_capacity: 1000, confirm_timeout: Duration::from_secs(10), unsolicited: false }
    }
}

/// What a request was, for counters and logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Read,
    /// A CONFIRM that released events or sent the next fragment of a long response.
    Confirm,
    DelayMeasure,
    /// ENABLE or DISABLE_UNSOLICITED, accepted.
    UnsolicitedControl,
    /// A WRITE that cleared IIN1.7 and asked for nothing else.
    ClearRestart,
    /// Refused with an IIN or a control status: the function code. Nothing was done.
    Refused(u8),
    /// Refused, and as the standard says for these functions, without any response.
    RefusedSilently(u8),
    /// Not a request this session answers (a response, a malformed fragment, a CONFIRM of nothing).
    Ignored(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handled {
    /// The application fragment to send, if any.
    pub response: Option<Vec<u8>>,
    pub kind: Kind,
}

impl Handled {
    fn ignore(why: &'static str) -> Self {
        Handled { response: None, kind: Kind::Ignored(why) }
    }
}

struct Pending {
    /// Fragments still to send, the next first.
    rest: VecDeque<Part>,
    /// The sequence number and events of the fragment sent last, which the master has to confirm.
    awaiting: Option<(u8, Vec<u64>)>,
    /// The sequence number of the next fragment.
    next_seq: u8,
    /// IIN2 bits of the request's own faults, repeated in every fragment.
    extra: Iin,
    deadline: Instant,
}

/// An unsolicited response sent and not yet confirmed.
struct Unsol {
    seq: u8,
    /// The events in it, which go back into the buffer if the master does not confirm.
    ids: Vec<u64>,
    deadline: Instant,
}

pub struct Session {
    map: Arc<PointMap>,
    cfg: SessionConfig,
    /// IIN1.7: set when the connection starts, cleared by the master's WRITE of g80v1 index 7.
    restart: bool,
    events: EventBuffer,
    baseline: Vec<Reported>,
    pending: Option<Pending>,
    /// The classes (bits 1 to 3) the master enabled for unsolicited reporting.
    unsol_mask: u8,
    unsol: Option<Unsol>,
    /// The sequence number of the next unsolicited response (its own counter, apart from the master's).
    unsol_seq: u8,
    /// After an unsolicited response was not confirmed, the earliest time to offer the events again.
    unsol_retry_at: Option<Instant>,
    /// Unsolicited responses sent, confirmed and not confirmed in time.
    unsol_totals: (u64, u64, u64),
}

impl Session {
    pub fn new(map: Arc<PointMap>, cfg: SessionConfig) -> Self {
        Session {
            map,
            cfg,
            restart: true,
            events: EventBuffer::new(cfg.event_capacity),
            baseline: Vec::new(),
            pending: None,
            unsol_mask: 0,
            unsol: None,
            unsol_seq: 0,
            unsol_retry_at: None,
            unsol_totals: (0, 0, 0),
        }
    }

    /// Take the present values as the state events are measured against (at the start of the connection, and after the
    /// change bus skipped some changes).
    pub fn rebaseline(&mut self, src: &dyn TagSource, now_ms: u64) {
        self.baseline =
            self.map.points().iter().map(|p| report(p, src.get(&p.device, &p.tag).as_ref(), now_ms)).collect();
    }

    /// The change bus skipped changes: events may have been lost. Start again from the present values and tell the
    /// master (IIN2.3), which then polls class 0.
    pub fn lagged(&mut self, src: &dyn TagSource, now_ms: u64) {
        self.rebaseline(src, now_ms);
        self.events.mark_overflow();
    }

    /// A tag changed: every point it feeds that moved enough becomes an event.
    pub fn on_value(&mut self, device: &str, tag: &str, tv: &TagValue, now_ms: u64) {
        let map = Arc::clone(&self.map);
        for &i in map.of_tag(device, tag) {
            let p = &map.points()[i];
            let new = report(p, Some(tv), now_ms);
            let Some(last) = self.baseline.get(i) else { continue };
            if !new.is_event_after(last, p) {
                continue;
            }
            if p.class != 0 {
                let flags = new.flags_for(p.event_group(), p.event_variation);
                self.events.push(i, p.class, new.reading, flags, new.time_ms);
            }
            self.baseline[i] = new;
        }
    }

    pub fn on_batch(&mut self, batch: &ChangeBatch, now_ms: u64) {
        for (tag, tv) in batch.iter() {
            self.on_value(batch.device_name(), tag, tv, now_ms);
        }
    }

    /// The next time the session has something to do without a request: when a response in flight stops waiting for its
    /// CONFIRM, or when events of an unsolicited response that was not confirmed may be offered again (`None`: nothing).
    pub fn deadline(&self) -> Option<Instant> {
        [self.pending.as_ref().map(|p| p.deadline), self.unsol.as_ref().map(|u| u.deadline), self.unsol_retry_at]
            .into_iter()
            .flatten()
            .min()
    }

    /// The confirm did not come: the events go back into the buffer, the rest of a long response is dropped, an
    /// unsolicited response is offered again after one more `confirm_timeout`. Returns whether a confirm was missed.
    pub fn on_timeout(&mut self, now: Instant) -> bool {
        let mut missed = false;
        if self.pending.as_ref().is_some_and(|p| now >= p.deadline) {
            self.drop_pending();
            missed = true;
        }
        if self.unsol.as_ref().is_some_and(|u| now >= u.deadline) {
            if let Some(u) = self.unsol.take() {
                self.events.release(&u.ids);
            }
            self.unsol_totals.2 += 1;
            self.unsol_retry_at = Some(now + self.cfg.confirm_timeout);
            missed = true;
        }
        missed
    }

    /// Unsolicited responses sent, confirmed by the master and not confirmed in time, since the connection started.
    pub fn unsolicited_totals(&self) -> (u64, u64, u64) {
        self.unsol_totals
    }

    /// The classes (bits 1 to 3) the master has enabled for unsolicited reporting.
    pub fn unsolicited_classes(&self) -> u8 {
        self.unsol_mask
    }

    /// The unsolicited response to send now, if there is one: the master enabled a class, events of it are waiting, no
    /// unsolicited response is in flight and no solicited response waits for its CONFIRM.
    pub fn poll_unsolicited(&mut self, now: Instant) -> Option<Vec<u8>> {
        if self.unsol_retry_at.is_some_and(|t| now >= t) {
            self.unsol_retry_at = None;
        }
        if !self.cfg.unsolicited
            || self.unsol_mask == 0
            || self.unsol.is_some()
            || self.pending.is_some()
            || self.unsol_retry_at.is_some()
        {
            return None;
        }
        // one fragment's worth: an event takes at least a handful of octets, and what does not fit goes back
        let limit = self.cfg.max_fragment / 6 + 1;
        let mut out = Builder::new(self.cfg.max_fragment);
        self.event_objects(self.unsol_mask, limit, None, 0, &mut out);
        let mut parts = out.finish();
        let first = parts.remove(0);
        let later: Vec<u64> = parts.iter().flat_map(|p| p.tags.iter().copied()).collect();
        self.events.release(&later);
        if first.tags.is_empty() {
            return None;
        }
        let seq = self.unsol_seq;
        self.unsol_seq = (seq + 1) & 0x0F;
        let response = encode::fragment(
            Control { fir: true, fin: true, con: true, uns: true, seq },
            encode::UNSOLICITED_RESPONSE,
            self.iin(),
            &first.objects,
        );
        self.unsol = Some(Unsol { seq, ids: first.tags, deadline: now + self.cfg.confirm_timeout });
        self.unsol_totals.0 += 1;
        Some(response)
    }

    /// The master's CONFIRM of an unsolicited response.
    fn confirm_unsolicited(&mut self, seq: u8) -> Handled {
        match self.unsol.take() {
            Some(u) if u.seq == seq => {
                self.events.confirm(&u.ids);
                self.unsol_totals.1 += 1;
                Handled { response: None, kind: Kind::Confirm }
            }
            other => {
                self.unsol = other;
                Handled::ignore("a CONFIRM of another unsolicited sequence number")
            }
        }
    }

    /// ENABLE_UNSOLICITED and DISABLE_UNSOLICITED: the classes named by g60v2 to v4 (all objects) are switched. Anything else
    /// in the request is refused as a whole, and nothing is changed.
    fn unsolicited_control(&mut self, head: &RequestHeader, rest: &[u8]) -> Handled {
        let blocks = match request::parse_blocks(rest, request::no_data) {
            Ok(b) if !b.is_empty() => b,
            Err(request::BlockError::UnknownObject { .. }) => return self.refuse(head, Iin::OBJECT_UNKNOWN),
            _ => return self.refuse(head, Iin::PARAMETER_ERROR),
        };
        let mut mask = 0u8;
        for b in &blocks {
            match (b.group, b.variation, class_of(b)) {
                (60, 2..=4, Some(c)) if b.range == Range::All => mask |= 1 << c,
                (60, _, _) => return self.refuse(head, Iin::PARAMETER_ERROR),
                _ => return self.refuse(head, Iin::OBJECT_UNKNOWN),
            }
        }
        if head.function == function::ENABLE_UNSOLICITED {
            self.unsol_mask |= mask;
        } else {
            self.unsol_mask &= !mask;
        }
        Handled { response: Some(self.bare(head.seq, Iin(0))), kind: Kind::UnsolicitedControl }
    }

    /// Events in the buffer, and events dropped for lack of room.
    pub fn event_counts(&self) -> (usize, u64) {
        (self.events.len(), self.events.dropped())
    }

    /// Events put into the buffer, confirmed by the master and dropped for lack of room, since the connection started.
    pub fn event_totals(&self) -> (u64, u64, u64) {
        (self.events.pushed(), self.events.confirmed(), self.events.dropped())
    }

    /// Whether IIN1.7 is still set.
    pub fn restart_flag(&self) -> bool {
        self.restart
    }

    fn drop_pending(&mut self) {
        if let Some(p) = self.pending.take() {
            let mut ids: Vec<u64> = p.rest.iter().flat_map(|part| part.tags.iter().copied()).collect();
            if let Some((_, awaiting)) = p.awaiting {
                ids.extend(awaiting);
            }
            self.events.release(&ids);
        }
    }

    fn iin(&self) -> Iin {
        let mut iin = Iin(0);
        if self.restart {
            iin = iin.with(Iin::DEVICE_RESTART);
        }
        let classes = self.events.unselected_classes();
        for class in 1..=3 {
            if classes & (1 << class) != 0 {
                iin = iin.with(Iin::class(class));
            }
        }
        if self.events.overflow() {
            iin = iin.with(Iin::EVENT_BUFFER_OVERFLOW);
        }
        iin
    }

    /// One response fragment with no objects and the IIN of the session plus `extra`.
    fn bare(&self, seq: u8, extra: Iin) -> Vec<u8> {
        encode::fragment(
            Control { fir: true, fin: true, con: false, uns: false, seq },
            RESPONSE,
            self.iin().with(extra),
            &[],
        )
    }

    fn refuse(&self, head: &RequestHeader, error: Iin) -> Handled {
        Handled { response: Some(self.bare(head.seq, error)), kind: Kind::Refused(head.function) }
    }

    /// Handle one request fragment (a whole application fragment, transport already reassembled).
    pub fn handle(&mut self, fragment: &[u8], src: &dyn TagSource, now: Instant, now_ms: u64) -> Handled {
        let Some((head, rest)) = request::parse_header(fragment) else {
            return Handled::ignore("a fragment under two octets");
        };
        if head.function >= 0x80 {
            return Handled::ignore("a response, not a request");
        }
        if head.function == function::CONFIRM && head.uns && head.fir && head.fin {
            return self.confirm_unsolicited(head.seq);
        }
        if head.uns || !(head.fir && head.fin) {
            return Handled::ignore("a request that is not one whole fragment");
        }
        if head.function == function::CONFIRM {
            return self.confirm(head.seq, now);
        }
        // a new request ends a response the master did not finish confirming: its events are offered again
        self.drop_pending();
        match head.function {
            function::READ => self.read(&head, rest, src, now, now_ms),
            function::WRITE => self.write(&head, rest),
            function::SELECT | function::OPERATE | function::DIRECT_OPERATE => self.control(&head, rest),
            function::DELAY_MEASURE => {
                if rest.is_empty() {
                    let object = encode::time_delay_fine(0);
                    let response = encode::fragment(
                        Control { fir: true, fin: true, con: false, uns: false, seq: head.seq },
                        RESPONSE,
                        self.iin(),
                        &object,
                    );
                    Handled { response: Some(response), kind: Kind::DelayMeasure }
                } else {
                    self.refuse(&head, Iin::PARAMETER_ERROR)
                }
            }
            function::ENABLE_UNSOLICITED | function::DISABLE_UNSOLICITED if self.cfg.unsolicited => {
                self.unsolicited_control(&head, rest)
            }
            f if function::is_no_response(f) => Handled { response: None, kind: Kind::RefusedSilently(f) },
            // everything else is a function this outstation does not have: freezes, restarts, the application and file
            // functions, authentication, ASSIGN_CLASS, RECORD_CURRENT_TIME, ENABLE and DISABLE_UNSOLICITED, and the codes
            // that are not assigned
            _ => self.refuse(&head, Iin::NO_FUNC_CODE_SUPPORT),
        }
    }

    fn confirm(&mut self, seq: u8, now: Instant) -> Handled {
        let Some(mut pending) = self.pending.take() else { return Handled::ignore("a CONFIRM of nothing") };
        match pending.awaiting.take() {
            Some((awaited, ids)) if awaited == seq => self.events.confirm(&ids),
            other => {
                // the confirm of another response: keep waiting for ours
                pending.awaiting = other;
                self.pending = Some(pending);
                return Handled::ignore("a CONFIRM of another sequence number");
            }
        }
        let Some(part) = pending.rest.pop_front() else { return Handled { response: None, kind: Kind::Confirm } };
        let seq = pending.next_seq;
        let fin = pending.rest.is_empty();
        let con = !fin || !part.tags.is_empty();
        let response = encode::fragment(
            Control { fir: false, fin, con, uns: false, seq },
            RESPONSE,
            self.iin().with(pending.extra),
            &part.objects,
        );
        if con {
            pending.awaiting = Some((seq, part.tags));
            pending.next_seq = (seq + 1) & 0x0F;
            pending.deadline = now + self.cfg.confirm_timeout;
            self.pending = Some(pending);
        }
        Handled { response: Some(response), kind: Kind::Confirm }
    }

    // --- READ ---------------------------------------------------------------------------------------------------

    fn read(&mut self, head: &RequestHeader, rest: &[u8], src: &dyn TagSource, now: Instant, now_ms: u64) -> Handled {
        let Ok(blocks) = request::parse_blocks(rest, request::no_data) else {
            // a READ that cannot be decoded is answered, and is no refusal: nothing was asked that is not allowed
            return Handled { response: Some(self.bare(head.seq, Iin::PARAMETER_ERROR)), kind: Kind::Read };
        };
        let mut plan = Plan { out: Builder::new(self.cfg.max_fragment), extra: Iin(0), class0: false };
        let merge_classes = blocks.iter().filter(|b| class_of(b).is_some()).all(|b| b.range == Range::All);
        let mut classes_done = false;
        for b in &blocks {
            match (b.group, b.variation) {
                (60, 1) => {
                    if b.range == Range::All {
                        plan.class0 = true;
                        for kind in [
                            Dnp3PointType::BinaryInput,
                            Dnp3PointType::Counter,
                            Dnp3PointType::FrozenCounter,
                            Dnp3PointType::AnalogInput,
                        ] {
                            let positions: Vec<usize> = self.map.of_kind(kind).collect();
                            self.static_points(&positions, 0, src, now_ms, &mut plan.out);
                        }
                    } else {
                        plan.extra = plan.extra.with(Iin::PARAMETER_ERROR);
                    }
                }
                (60, 2..=4) => {
                    let limit = match b.range {
                        Range::All => usize::MAX,
                        Range::Count(n) => n as usize,
                        _ => {
                            plan.extra = plan.extra.with(Iin::PARAMETER_ERROR);
                            continue;
                        }
                    };
                    if merge_classes {
                        // one selection for every class of the request keeps the events in the order they happened
                        if !classes_done {
                            classes_done = true;
                            let mask = blocks.iter().filter_map(class_of).fold(0u8, |m, c| m | (1 << c));
                            self.event_objects(mask, usize::MAX, None, 0, &mut plan.out);
                        }
                    } else {
                        self.event_objects(1 << class_of(b).unwrap_or(1), limit, None, 0, &mut plan.out);
                    }
                }
                (60, _) => plan.extra = plan.extra.with(Iin::OBJECT_UNKNOWN),
                (1 | 20 | 21 | 30, v) => self.static_block(b, v, src, now_ms, &mut plan),
                (2 | 22 | 32, v) => self.event_block(b, v, &mut plan),
                _ => plan.extra = plan.extra.with(Iin::OBJECT_UNKNOWN),
            }
        }
        let Plan { out, extra, class0 } = plan;
        let mut parts = out.finish();
        let first = parts.remove(0);
        let fin = parts.is_empty();
        let con = !fin || !first.tags.is_empty();
        let response = encode::fragment(
            Control { fir: true, fin, con, uns: false, seq: head.seq },
            RESPONSE,
            self.iin().with(extra),
            &first.objects,
        );
        if con {
            self.pending = Some(Pending {
                rest: parts.into(),
                awaiting: Some((head.seq, first.tags)),
                next_seq: (head.seq + 1) & 0x0F,
                extra,
                deadline: now + self.cfg.confirm_timeout,
            });
        }
        if class0 {
            // the master has the state of every point now; what lost events would have said is in it
            self.events.clear_overflow();
        }
        Handled { response: Some(response), kind: Kind::Read }
    }

    fn static_block(&self, b: &Block<'_>, variation: u8, src: &dyn TagSource, now_ms: u64, plan: &mut Plan) {
        let Some(kind) = kind_of_group(b.group) else { return };
        if variation != 0 && !kind.static_variations().contains(&variation) {
            plan.extra = plan.extra.with(Iin::OBJECT_UNKNOWN);
            return;
        }
        let positions: Vec<usize> = match b.range {
            Range::All => self.map.of_kind(kind).collect(),
            Range::StartStop { start, stop } => {
                let found: Vec<usize> = self.map.in_range(kind, start, stop).collect();
                if (found.len() as u64) < u64::from(stop) - u64::from(start) + 1 {
                    plan.extra = plan.extra.with(Iin::PARAMETER_ERROR);
                }
                found
            }
            Range::Prefixed { .. } => {
                let mut wanted: Vec<u32> = b.indexed(0).into_iter().map(|(i, _)| i).collect();
                wanted.sort_unstable();
                wanted.dedup();
                let found: Vec<usize> = wanted.iter().filter_map(|i| self.map.find(kind, *i)).collect();
                if found.len() != wanted.len() {
                    plan.extra = plan.extra.with(Iin::PARAMETER_ERROR);
                }
                found
            }
            Range::Count(_) => {
                plan.extra = plan.extra.with(Iin::PARAMETER_ERROR);
                return;
            }
        };
        self.static_points(&positions, variation, src, now_ms, &mut plan.out);
    }

    fn event_block(&mut self, b: &Block<'_>, variation: u8, plan: &mut Plan) {
        let Some(kind) = kind_of_group(b.group) else { return };
        if variation != 0 && !kind.event_variations().contains(&variation) {
            plan.extra = plan.extra.with(Iin::OBJECT_UNKNOWN);
            return;
        }
        let limit = match b.range {
            Range::All => usize::MAX,
            Range::Count(n) => n as usize,
            _ => {
                plan.extra = plan.extra.with(Iin::PARAMETER_ERROR);
                return;
            }
        };
        self.event_objects(0b1110, limit, Some(kind), variation, &mut plan.out);
    }

    /// Static objects of the points at `positions` (ascending), each in its own variation or in `requested`; runs of
    /// consecutive indices in one variation share an object header.
    fn static_points(&self, positions: &[usize], requested: u8, src: &dyn TagSource, now_ms: u64, out: &mut Builder) {
        let mut run = Run::default();
        for &i in positions {
            let p = &self.map.points()[i];
            let group = p.group();
            let rep = report(p, src.get(&p.device, &p.tag).as_ref(), now_ms);
            let mut variation = if requested != 0 { requested } else { p.variation };
            let octet = rep.flags_for(group, variation);
            // a variation without a flags octet cannot say that the point is not good: that point goes in the one that can
            if !encode::has_flags(group, variation) && octet != flags::ONLINE {
                variation = encode::flagged_variation(group, variation);
            }
            let index = u32::from(p.index);
            if !run.accepts(group, variation, index) {
                run.flush(out);
            }
            if (group, variation) == (1, 1) {
                run.bit(group, variation, index, matches!(rep.reading, encode::Reading::State(true)));
            } else if let Some(bytes) = encode::encode_object(group, variation, rep.reading, octet, rep.time_ms) {
                run.object(group, variation, index, &bytes);
            } else {
                debug_assert!(false, "a point's reading always fits the variations of its type");
            }
        }
        run.flush(out);
    }

    /// Select events (see [`EventBuffer::select`]) of the classes in `classes` (bits 1 to 3) and, when `kind` is given, of
    /// that point type; encode them in the order they happened, each in `requested` or its point's event variation.
    fn event_objects(
        &mut self,
        classes: u8,
        limit: usize,
        kind: Option<Dnp3PointType>,
        requested: u8,
        out: &mut Builder,
    ) {
        let map = Arc::clone(&self.map);
        let chosen = self
            .events
            .select(|e| classes & (1 << e.class) != 0 && kind.is_none_or(|k| map.points()[e.point].kind == k), limit);
        let mut current: Option<(u8, u8)> = None;
        let (mut indices, mut tags, mut bytes): (Vec<u32>, Vec<u64>, Vec<u8>) = (Vec::new(), Vec::new(), Vec::new());
        let mut size = 0;
        let mut unusable = Vec::new();
        for ev in chosen {
            let p = &map.points()[ev.point];
            let group = p.event_group();
            let variation = if requested != 0 { requested } else { p.event_variation };
            let Some(object) = encode::encode_object(group, variation, ev.reading, ev.flags, ev.time_ms) else {
                unusable.push(ev.id);
                continue;
            };
            if current != Some((group, variation)) {
                if let Some((g, v)) = current {
                    out.prefixed(g, v, size, &indices, &tags, &bytes);
                }
                (indices, tags, bytes) = (Vec::new(), Vec::new(), Vec::new());
                current = Some((group, variation));
                size = object.len();
            }
            indices.push(u32::from(p.index));
            tags.push(ev.id);
            bytes.extend_from_slice(&object);
        }
        if let Some((g, v)) = current {
            out.prefixed(g, v, size, &indices, &tags, &bytes);
        }
        // an event that cannot be written in the variation asked for goes back
        self.events.release(&unusable);
    }

    // --- WRITE and controls --------------------------------------------------------------------------------------

    fn write(&mut self, head: &RequestHeader, rest: &[u8]) -> Handled {
        let blocks = match request::parse_blocks(rest, request::data_sizes) {
            Ok(b) => b,
            Err(request::BlockError::UnknownObject { .. }) => return self.refuse(head, Iin::OBJECT_UNKNOWN),
            Err(_) => return self.refuse(head, Iin::PARAMETER_ERROR),
        };
        let mut error = Iin(0);
        let mut clear_restart = false;
        for b in &blocks {
            match (b.group, b.variation) {
                (80, 1) => match iin_write(b) {
                    IinWrite::ClearRestart => clear_restart = true,
                    IinWrite::Refused => error = error.with(Iin::PARAMETER_ERROR),
                },
                // the clock is never set: the outstation has no time to set, the host's is not touched
                (50, _) => error = error.with(Iin::NO_FUNC_CODE_SUPPORT),
                _ => error = error.with(Iin::OBJECT_UNKNOWN),
            }
        }
        if blocks.is_empty() {
            error = error.with(Iin::PARAMETER_ERROR);
        }
        if clear_restart {
            self.restart = false;
        }
        let kind = if error == Iin(0) { Kind::ClearRestart } else { Kind::Refused(head.function) };
        Handled { response: Some(self.bare(head.seq, error)), kind }
    }

    fn control(&mut self, head: &RequestHeader, rest: &[u8]) -> Handled {
        let blocks = match request::parse_blocks(rest, request::data_sizes) {
            Ok(b) => b,
            Err(request::BlockError::UnknownObject { .. }) => return self.refuse(head, Iin::OBJECT_UNKNOWN),
            Err(_) => return self.refuse(head, Iin::PARAMETER_ERROR),
        };
        match encode::echo_controls(&blocks, encode::control_status::NOT_SUPPORTED) {
            Some(objects) if !blocks.is_empty() => Handled {
                response: Some(encode::fragment(
                    Control { fir: true, fin: true, con: false, uns: false, seq: head.seq },
                    RESPONSE,
                    self.iin(),
                    &objects,
                )),
                kind: Kind::Refused(head.function),
            },
            // objects that are not controls, or a qualifier a control does not have
            _ => self.refuse(
                head,
                if blocks.iter().all(|b| encode::is_control_object(b.group, b.variation)) {
                    Iin::PARAMETER_ERROR
                } else {
                    Iin::OBJECT_UNKNOWN
                },
            ),
        }
    }
}

struct Plan {
    out: Builder,
    extra: Iin,
    class0: bool,
}

/// The class (1 to 3) of a class event block (g60v2 to v4).
fn class_of(b: &Block<'_>) -> Option<u8> {
    (b.group == 60 && (2..=4).contains(&b.variation)).then(|| b.variation - 1)
}

enum IinWrite {
    ClearRestart,
    Refused,
}

/// A WRITE of internal indications: only IIN1.7 (index 7) may be written, and only to 0.
fn iin_write(b: &Block<'_>) -> IinWrite {
    let Range::StartStop { start, stop } = b.range else { return IinWrite::Refused };
    if start != 7 || stop != 7 || b.data.first().is_none_or(|bits| bits & 1 != 0) {
        return IinWrite::Refused;
    }
    IinWrite::ClearRestart
}

/// A run of consecutive points in one variation, being built.
#[derive(Default)]
struct Run {
    key: Option<(u8, u8)>,
    start: u32,
    next: u32,
    size: usize,
    bytes: Vec<u8>,
    bits: Vec<bool>,
}

impl Run {
    fn accepts(&self, group: u8, variation: u8, index: u32) -> bool {
        match self.key {
            None => true,
            Some(k) => k == (group, variation) && index == self.next,
        }
    }

    fn begin(&mut self, group: u8, variation: u8, index: u32) {
        if self.key.is_none() {
            self.key = Some((group, variation));
            self.start = index;
        }
    }

    fn object(&mut self, group: u8, variation: u8, index: u32, object: &[u8]) {
        self.begin(group, variation, index);
        self.size = object.len();
        self.bytes.extend_from_slice(object);
        self.next = index + 1;
    }

    fn bit(&mut self, group: u8, variation: u8, index: u32, on: bool) {
        self.begin(group, variation, index);
        self.bits.push(on);
        self.next = index + 1;
    }

    fn flush(&mut self, out: &mut Builder) {
        if let Some((group, variation)) = self.key.take() {
            if self.bits.is_empty() {
                out.range(group, variation, self.start, self.size, &self.bytes);
            } else {
                out.packed(group, variation, self.start, &self.bits);
            }
        }
        self.bytes.clear();
        self.bits.clear();
    }
}
