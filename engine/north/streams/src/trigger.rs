//! Trigger state machines (RFC 0006 §4). Each one turns what happened (value changes, events, the passing of time)
//! into [`Fired`] frames. They are pure: the caller passes the time (`now`) and, where a trigger needs every selected
//! tag (`interval`, a heartbeat, a resync), a function that returns them. Nothing sleeps, reads a device or takes a
//! lock, so the tests below run in microseconds. The task of [`crate::engine`] calls them.
//!
//! Tags are catalog ids ([`crate::catalog::Catalog`]); the caller passes only the changes of tags the stream selected
//! (the `tag -> streams` index does that).

use std::collections::{BTreeMap, HashMap};

use opentag_core::config::streams::{Align, Deadband, Flush, Per, QualityTo, TriggerSpec, MIN_TRIGGER_MS};
use opentag_core::time::{Span, Timestamp};
use opentag_core::value::{TagValue, Value};
use serde_json::Value as Json;

use crate::frame::QualityClass;

/// One selected tag in a frame: its current reading and, when the trigger knows it, the previous one.
#[derive(Debug, Clone, PartialEq)]
pub struct Obs {
    pub tag: usize,
    pub cur: TagValue,
    pub prev: Option<TagValue>,
}

/// An event of the engine's log (`device_status_changed`).
#[derive(Debug, Clone, PartialEq)]
pub struct EventObs {
    pub name: String,
    /// The log line's fields.
    pub fields: Json,
    pub ts: Timestamp,
}

/// What a trigger produced: the input of [`crate::frame::build`].
#[derive(Debug, Clone, PartialEq)]
pub struct Fired {
    /// `on_change`, `interval`, `quality_change`, `event` or `batch` (for `any_of`, the member that fired).
    pub kind: &'static str,
    /// The change bus lagged and the frame was rebuilt from a snapshot.
    pub resync: bool,
    /// The frame's `changed` lists its samples (false for `interval`, heartbeat and event frames).
    pub lists_changes: bool,
    /// For a frame that holds more than what changed (`on_change` per device): the tags that did.
    pub moved: Option<Vec<usize>>,
    pub samples: Vec<Obs>,
    pub event: Option<EventObs>,
}

/// Every selected tag with its current reading: the snapshot a trigger asks for when it needs the whole selection.
pub type Current<'a> = &'a dyn Fn() -> Vec<(usize, TagValue)>;

fn snapshot(cur: Current) -> Vec<Obs> {
    cur().into_iter().map(|(tag, cur)| Obs { tag, cur, prev: None }).collect()
}

fn floor() -> Span {
    Span::from_millis(MIN_TRIGGER_MS)
}

fn same(a: &Option<Value>, b: &Option<Value>) -> bool {
    match (a, b) {
        (Some(Value::Float(x)), Some(Value::Float(y))) => x == y || (x.is_nan() && y.is_nan()),
        _ => a == b,
    }
}

fn number(v: &Option<Value>) -> Option<f64> {
    match v {
        Some(Value::Int(i)) => Some(*i as f64),
        Some(Value::UInt(u)) => Some(*u as f64),
        Some(Value::Float(f)) if f.is_finite() => Some(*f),
        _ => None,
    }
}

/// Is `new` a change from the last delivered reading `base`? A different quality always is; a value is when it
/// differs, and for a number with a deadband when it moved by more than the deadband (absolute, or percent of the
/// delivered value; from zero any move counts).
fn changed(base: &TagValue, new: &TagValue, deadband: Option<Deadband>) -> bool {
    if base.quality != new.quality {
        return true;
    }
    if same(&base.value, &new.value) {
        return false;
    }
    let (Some(b), Some(n)) = (number(&base.value), number(&new.value)) else { return true };
    let delta = (n - b).abs();
    match deadband {
        Some(Deadband::Absolute(d)) if d > 0.0 => delta > d,
        Some(Deadband::Percent(p)) if p > 0.0 && b != 0.0 => delta > b.abs() * p / 100.0,
        _ => true,
    }
}

/// Changes held back until the floor of 50 ms has passed since the last frame. The latest reading of a tag wins and
/// keeps the `prev` of the first one held.
#[derive(Debug, Default)]
struct Pending {
    held: BTreeMap<usize, Obs>,
    last_fire: Option<Timestamp>,
}

impl Pending {
    fn hold(&mut self, o: Obs) {
        match self.held.get_mut(&o.tag) {
            Some(h) => h.cur = o.cur,
            None => {
                self.held.insert(o.tag, o);
            }
        }
    }

    fn due(&self) -> Option<Timestamp> {
        if self.held.is_empty() {
            None
        } else {
            Some(self.last_fire.map(|t| t + floor()).unwrap_or(Timestamp::MIN))
        }
    }

    /// The held changes when the floor allows a frame now.
    fn take(&mut self, now: Timestamp) -> Option<Vec<Obs>> {
        if self.held.is_empty() || self.due().is_some_and(|d| now < d) {
            return None;
        }
        self.last_fire = Some(now);
        Some(std::mem::take(&mut self.held).into_values().collect())
    }
}

#[derive(Debug)]
struct OnChange {
    deadband: Option<Deadband>,
    per: Per,
    heartbeat: Option<Span>,
    heartbeat_due: Option<Timestamp>,
    delivered: HashMap<usize, TagValue>,
    pending: Pending,
}

impl OnChange {
    fn frames(&mut self, now: Timestamp, obs: Vec<Obs>, cur: Current) -> Vec<Fired> {
        if self.per == Per::Device {
            return vec![self.device_frame(now, obs, cur)];
        }
        for o in &obs {
            self.delivered.insert(o.tag, o.cur.clone());
        }
        self.heartbeat_due = self.heartbeat.map(|h| now + h);
        let mk = |samples| Fired {
            kind: "on_change",
            resync: false,
            lists_changes: true,
            samples,
            event: None,
            moved: None,
        };
        match self.per {
            Per::Stream | Per::Device => vec![mk(obs)],
            Per::Tag => obs.into_iter().map(|o| mk(vec![o])).collect(),
        }
    }

    /// `per: device`: every selected tag of the device (this trigger is only given one, see `engine.rs`). All of them are
    /// now delivered, so the next change of each is measured from this frame.
    fn device_frame(&mut self, now: Timestamp, moved: Vec<Obs>, cur: Current) -> Fired {
        let mut samples = snapshot(cur);
        for o in &mut samples {
            o.prev = moved.iter().find(|m| m.tag == o.tag).and_then(|m| m.prev.clone());
            self.delivered.insert(o.tag, o.cur.clone());
        }
        self.heartbeat_due = self.heartbeat.map(|h| now + h);
        let moved = Some(moved.into_iter().map(|m| m.tag).collect());
        Fired { kind: "on_change", resync: false, lists_changes: true, samples, event: None, moved }
    }

    fn flush(&mut self, now: Timestamp, cur: Current) -> Vec<Fired> {
        match self.pending.take(now) {
            Some(obs) => self.frames(now, obs, cur),
            None => vec![],
        }
    }
}

#[derive(Debug)]
struct Interval {
    every: Span,
    align: Align,
    offset: Span,
    next: Timestamp,
}

impl Interval {
    /// The first firing time strictly after `now`.
    fn after(&self, now: Timestamp) -> Timestamp {
        match self.align {
            Align::None => now + self.every,
            Align::WallClock => {
                let (every, off) = (self.every.as_millis() as i64, self.offset.as_millis() as i64);
                let k = (now.unix_millis() - off).div_euclid(every) + 1;
                Timestamp::from_unix_millis(k * every + off).unwrap_or(now + self.every)
            }
        }
    }
}

#[derive(Debug)]
struct Quality {
    to: QualityTo,
    last: HashMap<usize, TagValue>,
    pending: Pending,
}

#[derive(Debug)]
struct EventTrig {
    events: Vec<String>,
    include_values: bool,
}

#[derive(Debug)]
struct Batch {
    window: Option<Span>,
    max: Option<usize>,
    flush: Flush,
    buf: Vec<Obs>,
    last: HashMap<usize, TagValue>,
    /// When the open window ends (`None`: no window is open).
    ends: Option<Timestamp>,
}

#[derive(Debug)]
enum Inner {
    OnChange(OnChange),
    Interval(Interval),
    Quality(Quality),
    Event(EventTrig),
    Batch(Batch),
    Any(Vec<Trigger>),
}

/// A running trigger.
#[derive(Debug)]
pub struct Trigger {
    inner: Inner,
}

impl Trigger {
    /// Start a trigger at `now`. The spec must have passed `config::streams` validation.
    pub fn new(spec: &TriggerSpec, now: Timestamp) -> Trigger {
        let ms = Span::from_millis;
        let inner = match spec {
            TriggerSpec::OnChange { deadband, per, heartbeat_ms } => {
                let heartbeat = heartbeat_ms.map(ms);
                Inner::OnChange(OnChange {
                    deadband: *deadband,
                    per: *per,
                    heartbeat,
                    heartbeat_due: heartbeat.map(|h| now + h),
                    delivered: HashMap::new(),
                    pending: Pending::default(),
                })
            }
            TriggerSpec::Interval { every_ms, align, offset_ms, per: _ } => {
                let mut i = Interval { every: ms(*every_ms), align: *align, offset: ms(*offset_ms), next: now };
                i.next = i.after(now);
                Inner::Interval(i)
            }
            TriggerSpec::QualityChange { to } => {
                Inner::Quality(Quality { to: *to, last: HashMap::new(), pending: Pending::default() })
            }
            TriggerSpec::Event { events, include_values } => {
                Inner::Event(EventTrig { events: events.clone(), include_values: *include_values })
            }
            TriggerSpec::Batch { window_ms, max_samples, flush } => {
                let window = window_ms.map(ms);
                let ends = match (flush, window) {
                    (Flush::Window, Some(w)) => Some(now + w),
                    _ => None,
                };
                Inner::Batch(Batch {
                    window,
                    max: max_samples.map(|m| m as usize),
                    flush: *flush,
                    buf: Vec::new(),
                    last: HashMap::new(),
                    ends,
                })
            }
            TriggerSpec::AnyOf { triggers } => Inner::Any(triggers.iter().map(|t| Trigger::new(t, now)).collect()),
        };
        Trigger { inner }
    }

    /// Value changes of selected tags (as they come from one write of a device, in order).
    pub fn changes(&mut self, now: Timestamp, changes: &[(usize, TagValue)], cur: Current) -> Vec<Fired> {
        match &mut self.inner {
            Inner::OnChange(t) => {
                for (tag, tv) in changes {
                    let pass = match t.delivered.get(tag) {
                        None => tv.value.is_some(),
                        Some(base) => changed(base, tv, t.deadband),
                    };
                    if pass {
                        let prev = t.delivered.get(tag).cloned();
                        t.pending.hold(Obs { tag: *tag, cur: tv.clone(), prev });
                    }
                }
                t.flush(now, cur)
            }
            Inner::Quality(t) => {
                for (tag, tv) in changes {
                    let class = QualityClass::of(tv);
                    // the first reading of a tag is the baseline, not a change
                    if let Some(old) = t.last.insert(*tag, tv.clone()) {
                        let was = QualityClass::of(&old);
                        let wanted = match t.to {
                            QualityTo::Any => true,
                            QualityTo::Bad => class == QualityClass::Bad,
                            QualityTo::Good => class == QualityClass::Good,
                        };
                        if was != class && wanted {
                            t.pending.hold(Obs { tag: *tag, cur: tv.clone(), prev: Some(old) });
                        }
                    }
                }
                match t.pending.take(now) {
                    Some(samples) => {
                        vec![Fired {
                            kind: "quality_change",
                            resync: false,
                            lists_changes: true,
                            samples,
                            event: None,
                            moved: None,
                        }]
                    }
                    None => vec![],
                }
            }
            Inner::Batch(t) => {
                for (tag, tv) in changes {
                    let prev = t.last.insert(*tag, tv.clone());
                    t.buf.push(Obs { tag: *tag, cur: tv.clone(), prev });
                }
                // `first` and `count` open their window at the first change
                if t.ends.is_none() && !t.buf.is_empty() && t.flush != Flush::Window {
                    t.ends = t.window.map(|w| now + w);
                }
                let mut out = Vec::new();
                if let Some(max) = t.max {
                    while t.buf.len() >= max {
                        let rest = t.buf.split_off(max);
                        let full = std::mem::replace(&mut t.buf, rest);
                        out.push(batch_frame(full, false));
                    }
                    if t.buf.is_empty() && t.flush != Flush::Window {
                        t.ends = None;
                    }
                }
                out
            }
            Inner::Any(ts) => ts.iter_mut().flat_map(|t| t.changes(now, changes, cur)).collect(),
            Inner::Interval(_) | Inner::Event(_) => vec![],
        }
    }

    /// An event of the engine's log.
    pub fn event(&mut self, ev: &EventObs, cur: Current) -> Vec<Fired> {
        match &mut self.inner {
            Inner::Event(t) if t.events.contains(&ev.name) => {
                let samples = if t.include_values { snapshot(cur) } else { vec![] };
                vec![Fired {
                    kind: "event",
                    resync: false,
                    lists_changes: false,
                    samples,
                    event: Some(ev.clone()),
                    moved: None,
                }]
            }
            Inner::Any(ts) => ts.iter_mut().flat_map(|t| t.event(ev, cur)).collect(),
            _ => vec![],
        }
    }

    /// Time has passed: due intervals, heartbeats, held changes, batch windows.
    pub fn tick(&mut self, now: Timestamp, cur: Current) -> Vec<Fired> {
        match &mut self.inner {
            Inner::OnChange(t) => {
                let mut out = t.flush(now, cur);
                if t.heartbeat_due.is_some_and(|d| now >= d) {
                    let all = snapshot(cur);
                    if !all.is_empty() {
                        for o in &all {
                            t.delivered.insert(o.tag, o.cur.clone());
                        }
                        t.pending.last_fire = Some(now);
                        out.push(Fired {
                            kind: "on_change",
                            resync: false,
                            lists_changes: false,
                            samples: all,
                            event: None,
                            moved: None,
                        });
                    }
                    t.heartbeat_due = t.heartbeat.map(|h| now + h);
                }
                out
            }
            Inner::Interval(t) => {
                if now < t.next {
                    return vec![];
                }
                t.next = t.after(now);
                vec![Fired {
                    kind: "interval",
                    resync: false,
                    lists_changes: false,
                    samples: snapshot(cur),
                    event: None,
                    moved: None,
                }]
            }
            Inner::Quality(t) => match t.pending.take(now) {
                Some(samples) => {
                    vec![Fired {
                        kind: "quality_change",
                        resync: false,
                        lists_changes: true,
                        samples,
                        event: None,
                        moved: None,
                    }]
                }
                None => vec![],
            },
            Inner::Batch(t) => {
                let Some(ends) = t.ends.filter(|e| now >= *e) else { return vec![] };
                let out = if t.buf.is_empty() { vec![] } else { vec![batch_frame(std::mem::take(&mut t.buf), false)] };
                t.ends = match (t.flush, t.window) {
                    (Flush::Window, Some(w)) => {
                        // stay on the grid; skip the windows that passed unnoticed
                        let mut e = ends + w;
                        while e <= now {
                            e += w;
                        }
                        Some(e)
                    }
                    _ => None,
                };
                out
            }
            Inner::Any(ts) => ts.iter_mut().flat_map(|t| t.tick(now, cur)).collect(),
            Inner::Event(_) => vec![],
        }
    }

    /// The change bus lagged: changes were lost. Rebuild from the snapshot: `on_change` and `batch` give one frame
    /// with every selected tag marked `resync`; `quality_change` takes the snapshot as its new baseline.
    pub fn resync(&mut self, now: Timestamp, cur: Current) -> Vec<Fired> {
        match &mut self.inner {
            Inner::OnChange(t) => {
                t.pending = Pending { held: BTreeMap::new(), last_fire: Some(now) };
                let all = snapshot(cur);
                t.delivered = all.iter().map(|o| (o.tag, o.cur.clone())).collect();
                t.heartbeat_due = t.heartbeat.map(|h| now + h);
                vec![Fired {
                    kind: "on_change",
                    resync: true,
                    lists_changes: false,
                    samples: all,
                    event: None,
                    moved: None,
                }]
            }
            Inner::Batch(t) => {
                t.buf.clear();
                let all = snapshot(cur);
                t.last = all.iter().map(|o| (o.tag, o.cur.clone())).collect();
                vec![batch_frame(all, true)]
            }
            Inner::Quality(t) => {
                t.pending = Pending::default();
                t.last = cur().into_iter().collect();
                vec![]
            }
            Inner::Any(ts) => ts.iter_mut().flat_map(|t| t.resync(now, cur)).collect(),
            Inner::Interval(_) | Inner::Event(_) => vec![],
        }
    }

    /// The next time `tick` has something to do (the engine sleeps until then); `None` while idle.
    pub fn next_wakeup(&self) -> Option<Timestamp> {
        match &self.inner {
            Inner::OnChange(t) => [t.pending.due(), t.heartbeat_due].into_iter().flatten().min(),
            Inner::Interval(t) => Some(t.next),
            Inner::Quality(t) => t.pending.due(),
            Inner::Batch(t) => t.ends,
            Inner::Any(ts) => ts.iter().filter_map(Trigger::next_wakeup).min(),
            Inner::Event(_) => None,
        }
    }
}

fn batch_frame(samples: Vec<Obs>, resync: bool) -> Fired {
    Fired { kind: "batch", resync, lists_changes: !resync, samples, event: None, moved: None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentag_core::value::Quality as Q;
    use serde_json::json;

    fn t0() -> Timestamp {
        Timestamp::utc(2026, 12, 1, 10, 0, 0).unwrap()
    }
    fn at(ms: i64) -> Timestamp {
        t0() + Span::from_millis(ms)
    }
    fn f(v: f64) -> TagValue {
        TagValue::new(Some(Value::Float(v)), Q::Good, Some(t0()))
    }
    fn q(v: f64, quality: Q) -> TagValue {
        TagValue::new(Some(Value::Float(v)), quality, Some(t0()))
    }
    fn spec(v: serde_json::Value) -> TriggerSpec {
        serde_json::from_value(v).unwrap()
    }
    fn none() -> Vec<(usize, TagValue)> {
        vec![]
    }
    fn two() -> Vec<(usize, TagValue)> {
        vec![(0, f(1.0)), (1, f(2.0))]
    }
    fn values(fired: &[Fired]) -> Vec<Vec<(usize, f64)>> {
        fired
            .iter()
            .map(|x| {
                x.samples
                    .iter()
                    .map(|o| {
                        (
                            o.tag,
                            match o.cur.value {
                                Some(Value::Float(v)) => v,
                                _ => f64::NAN,
                            },
                        )
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn on_change_delivers_the_first_value_then_only_changes() {
        let mut t = Trigger::new(&spec(json!({"kind": "on_change"})), at(0));
        // never read: not delivered until it has a value
        let never = TagValue { value: None, quality: Q::Stale, source_ts: None, server_ts: None };
        assert!(t.changes(at(0), &[(0, never)], &none).is_empty());
        let out = t.changes(at(100), &[(0, f(1.0))], &none);
        assert_eq!(values(&out), [[(0, 1.0)]]);
        assert!(out[0].lists_changes && out[0].samples[0].prev.is_none());
        assert!(t.changes(at(200), &[(0, f(1.0))], &none).is_empty(), "the same value is not a change");
        let out = t.changes(at(300), &[(0, f(2.0))], &none);
        assert_eq!(out[0].samples[0].prev.as_ref().unwrap().value, Some(Value::Float(1.0)));
        // a quality change is a change even when the value is the same
        let out = t.changes(at(400), &[(0, q(2.0, Q::BadComm))], &none);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn deadband_is_measured_from_the_last_delivered_value() {
        let mut t = Trigger::new(&spec(json!({"kind": "on_change", "deadband": {"absolute": 1.0}})), at(0));
        assert_eq!(t.changes(at(0), &[(0, f(10.0))], &none).len(), 1);
        assert!(t.changes(at(100), &[(0, f(10.5))], &none).is_empty());
        assert!(t.changes(at(200), &[(0, f(10.9))], &none).is_empty());
        assert!(t.changes(at(300), &[(0, f(10.0))], &none).is_empty());
        assert_eq!(t.changes(at(400), &[(0, f(11.5))], &none).len(), 1, "more than 1.0 away from 10.0");
        // creeping: each step is small, the sum from the delivered value is not
        assert!(t.changes(at(500), &[(0, f(12.0))], &none).is_empty());
        assert_eq!(t.changes(at(600), &[(0, f(12.6))], &none).len(), 1);

        let mut p = Trigger::new(&spec(json!({"kind": "on_change", "deadband": {"percent": 10.0}})), at(0));
        assert_eq!(p.changes(at(0), &[(0, f(200.0))], &none).len(), 1);
        assert!(p.changes(at(100), &[(0, f(219.0))], &none).is_empty());
        assert_eq!(p.changes(at(200), &[(0, f(221.0))], &none).len(), 1);
        // from zero any move counts
        let mut z = Trigger::new(&spec(json!({"kind": "on_change", "deadband": {"percent": 50.0}})), at(0));
        z.changes(at(0), &[(0, f(0.0))], &none);
        assert_eq!(z.changes(at(100), &[(0, f(0.001))], &none).len(), 1);
        // a deadband never hides a string or a bool
        let mut s = Trigger::new(&spec(json!({"kind": "on_change", "deadband": {"absolute": 100.0}})), at(0));
        let b = |v: bool| TagValue::new(Some(Value::Bool(v)), Q::Good, Some(t0()));
        s.changes(at(0), &[(0, b(false))], &none);
        assert_eq!(s.changes(at(100), &[(0, b(true))], &none).len(), 1);
    }

    #[test]
    fn per_tag_and_per_stream() {
        let batch = vec![(0, f(1.0)), (1, f(2.0)), (2, f(3.0))];
        let mut a = Trigger::new(&spec(json!({"kind": "on_change", "per": "tag"})), at(0));
        assert_eq!(values(&a.changes(at(0), &batch, &none)), [[(0, 1.0)], [(1, 2.0)], [(2, 3.0)]]);
        let mut b = Trigger::new(&spec(json!({"kind": "on_change", "per": "stream"})), at(0));
        assert_eq!(values(&b.changes(at(0), &batch, &none)), [[(0, 1.0), (1, 2.0), (2, 3.0)]]);
    }

    #[test]
    fn the_floor_holds_changes_and_the_latest_wins() {
        let mut t = Trigger::new(&spec(json!({"kind": "on_change", "per": "stream"})), at(0));
        assert_eq!(t.changes(at(0), &[(0, f(1.0))], &none).len(), 1);
        // 10 ms later: held, not lost
        assert!(t.changes(at(10), &[(0, f(2.0))], &none).is_empty());
        assert!(t.changes(at(20), &[(0, f(3.0)), (1, f(9.0))], &none).is_empty());
        assert_eq!(t.next_wakeup(), Some(at(50)));
        assert!(t.tick(at(49), &|| none()).is_empty());
        let out = t.tick(at(50), &|| none());
        assert_eq!(values(&out), [[(0, 3.0), (1, 9.0)]]);
        // the held tag 0 keeps the prev of what was delivered before
        assert_eq!(out[0].samples[0].prev.as_ref().unwrap().value, Some(Value::Float(1.0)));
        assert_eq!(t.next_wakeup(), None);
    }

    #[test]
    fn heartbeat_sends_everything_when_nothing_changed() {
        let mut t = Trigger::new(&spec(json!({"kind": "on_change", "heartbeat_ms": 1000})), at(0));
        assert_eq!(t.next_wakeup(), Some(at(1000)));
        assert!(t.tick(at(999), &|| two()).is_empty());
        let out = t.tick(at(1000), &|| two());
        assert_eq!(values(&out), [[(0, 1.0), (1, 2.0)]]);
        assert!(!out[0].lists_changes && !out[0].resync);
        assert_eq!(t.next_wakeup(), Some(at(2000)));
        // a change restarts the heartbeat
        t.changes(at(1500), &[(0, f(5.0))], &none);
        assert_eq!(t.next_wakeup(), Some(at(2500)));
        // the heartbeat values are the new baseline: the same values are no change
        assert!(t.changes(at(1600), &[(1, f(2.0))], &none).is_empty());
    }

    #[test]
    fn interval_with_and_without_wall_clock() {
        let all = || two();
        let mut t = Trigger::new(&spec(json!({"kind": "interval", "every_ms": 5000})), at(1234));
        assert_eq!(t.next_wakeup(), Some(at(6234)));
        assert!(t.tick(at(6233), &all).is_empty());
        assert_eq!(values(&t.tick(at(6234), &all)).len(), 1);
        // late: one frame, not a burst; the next one is a full period after now
        assert_eq!(t.tick(at(30_000), &all).len(), 1);
        assert_eq!(t.next_wakeup(), Some(at(35_000)));

        let mut w = Trigger::new(&spec(json!({"kind": "interval", "every_ms": 5000, "align": "wall_clock"})), at(1234));
        assert_eq!(w.next_wakeup(), Some(at(5000)), "the next :05 of the clock");
        assert_eq!(w.tick(at(5000), &all).len(), 1);
        assert_eq!(w.next_wakeup(), Some(at(10_000)));
        let mut o = Trigger::new(
            &spec(json!({"kind": "interval", "every_ms": 60_000, "align": "wall_clock", "offset_ms": 15_000})),
            at(0),
        );
        assert_eq!(o.next_wakeup(), Some(at(15_000)));
        o.tick(at(15_000), &all);
        assert_eq!(o.next_wakeup(), Some(at(75_000)));
        // changes are not an interval's business
        assert!(w.changes(at(5001), &[(0, f(1.0))], &none).is_empty());
    }

    #[test]
    fn interval_delivers_tags_never_read() {
        let never = TagValue { value: None, quality: Q::Stale, source_ts: None, server_ts: None };
        let mut t = Trigger::new(&spec(json!({"kind": "interval", "every_ms": 100})), at(0));
        let out = t.tick(at(100), &|| vec![(0, never.clone())]);
        assert_eq!(out[0].samples.len(), 1);
    }

    #[test]
    fn quality_change() {
        let mut t = Trigger::new(&spec(json!({"kind": "quality_change", "to": "bad"})), at(0));
        assert!(t.changes(at(0), &[(0, q(1.0, Q::Good))], &none).is_empty(), "the first reading is the baseline");
        assert!(t.changes(at(100), &[(0, q(1.0, Q::Good))], &none).is_empty());
        let out = t.changes(at(200), &[(0, q(1.0, Q::BadComm))], &none);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].samples[0].prev.as_ref().unwrap().quality, Q::Good);
        // bad_comm -> bad_decode is the same class
        assert!(t.changes(at(300), &[(0, q(1.0, Q::BadDecode))], &none).is_empty());
        // back to good is not "to bad"
        assert!(t.changes(at(400), &[(0, q(1.0, Q::Good))], &none).is_empty());
        let mut any = Trigger::new(&spec(json!({"kind": "quality_change"})), at(0));
        any.changes(at(0), &[(0, q(1.0, Q::Good))], &none);
        assert_eq!(any.changes(at(100), &[(0, q(1.0, Q::Stale))], &none).len(), 1, "good -> uncertain");
        assert_eq!(any.changes(at(200), &[(0, q(1.0, Q::Good))], &none).len(), 1);
        let mut good = Trigger::new(&spec(json!({"kind": "quality_change", "to": "good"})), at(0));
        good.changes(at(0), &[(0, q(1.0, Q::BadComm))], &none);
        assert_eq!(good.changes(at(100), &[(0, q(1.0, Q::Good))], &none).len(), 1);
    }

    #[test]
    fn events() {
        let ev = |n: &str| EventObs { name: n.into(), fields: json!({"device": "Plant A/PLC1"}), ts: at(0) };
        let mut t = Trigger::new(&spec(json!({"kind": "event", "events": ["device_status_changed"]})), at(0));
        let out = t.event(&ev("device_status_changed"), &|| two());
        assert_eq!(out.len(), 1);
        assert!(out[0].samples.is_empty() && out[0].event.is_some());
        assert!(t.event(&ev("other"), &|| two()).is_empty());
        let mut v = Trigger::new(
            &spec(json!({"kind": "event", "events": ["device_status_changed"], "include_values": true})),
            at(0),
        );
        assert_eq!(v.event(&ev("device_status_changed"), &|| two())[0].samples.len(), 2);
        assert!(t.changes(at(0), &[(0, f(1.0))], &none).is_empty());
    }

    #[test]
    fn batch_window_grid_and_count() {
        let mut t = Trigger::new(&spec(json!({"kind": "batch", "window_ms": 1000, "flush": "window"})), at(0));
        assert_eq!(t.next_wakeup(), Some(at(1000)));
        assert!(t.tick(at(1000), &|| none()).is_empty(), "an empty window gives no frame");
        assert_eq!(t.next_wakeup(), Some(at(2000)));
        t.changes(at(1100), &[(0, f(1.0))], &none);
        t.changes(at(1200), &[(0, f(2.0)), (1, f(5.0))], &none);
        let out = t.tick(at(2000), &|| none());
        assert_eq!(values(&out), [[(0, 1.0), (0, 2.0), (1, 5.0)]], "every change, in order");
        assert_eq!(out[0].samples[1].prev.as_ref().unwrap().value, Some(Value::Float(1.0)));
        // late by several windows: back on the grid
        assert!(t.tick(at(7500), &|| none()).is_empty());
        assert_eq!(t.next_wakeup(), Some(at(8000)));

        let mut c = Trigger::new(&spec(json!({"kind": "batch", "max_samples": 3, "flush": "count"})), at(0));
        assert_eq!(c.next_wakeup(), None);
        assert!(c.changes(at(0), &[(0, f(1.0)), (0, f(2.0))], &none).is_empty());
        let out = c.changes(at(10), &[(0, f(3.0)), (0, f(4.0)), (0, f(5.0)), (0, f(6.0)), (0, f(7.0))], &none);
        assert_eq!(values(&out), [[(0, 1.0), (0, 2.0), (0, 3.0)], [(0, 4.0), (0, 5.0), (0, 6.0)]]);
        // the seventh change waits for the next three
        assert_eq!(c.changes(at(20), &[(0, f(8.0)), (0, f(9.0))], &none).len(), 1);
    }

    #[test]
    fn batch_first_opens_a_window_at_the_first_change_and_count_may_time_out() {
        let mut t = Trigger::new(&spec(json!({"kind": "batch", "window_ms": 500, "flush": "first"})), at(0));
        assert_eq!(t.next_wakeup(), None, "idle until a change");
        t.changes(at(3000), &[(0, f(1.0))], &none);
        assert_eq!(t.next_wakeup(), Some(at(3500)));
        t.changes(at(3200), &[(1, f(2.0))], &none);
        let out = t.tick(at(3500), &|| none());
        assert_eq!(values(&out), [[(0, 1.0), (1, 2.0)]]);
        assert_eq!(t.next_wakeup(), None);

        let mut c =
            Trigger::new(&spec(json!({"kind": "batch", "window_ms": 500, "max_samples": 10, "flush": "count"})), at(0));
        c.changes(at(100), &[(0, f(1.0))], &none);
        assert_eq!(c.next_wakeup(), Some(at(600)), "a partial batch is not held back for ever");
        assert_eq!(c.tick(at(600), &|| none()).len(), 1);
        // the window flush also caps by count
        let mut w = Trigger::new(
            &spec(json!({"kind": "batch", "window_ms": 10_000, "max_samples": 2, "flush": "window"})),
            at(0),
        );
        assert_eq!(w.changes(at(1), &[(0, f(1.0)), (0, f(2.0))], &none).len(), 1);
        assert_eq!(w.next_wakeup(), Some(at(10_000)), "the grid stays");
    }

    #[test]
    fn resync_rebuilds_from_the_snapshot() {
        let mut t = Trigger::new(&spec(json!({"kind": "on_change", "heartbeat_ms": 1000})), at(0));
        t.changes(at(0), &[(0, f(1.0))], &none);
        t.changes(at(10), &[(0, f(2.0))], &none); // held
        let out = t.resync(at(20), &|| two());
        assert_eq!(out.len(), 1);
        assert!(out[0].resync && !out[0].lists_changes);
        assert_eq!(out[0].samples.len(), 2);
        assert!(t.tick(at(100), &|| two()).is_empty(), "the held change is part of the snapshot, not sent twice");
        assert!(t.changes(at(200), &[(0, f(1.0))], &none).is_empty(), "the snapshot is the baseline");
        assert_eq!(t.next_wakeup(), Some(at(1020)));
        let mut b = Trigger::new(&spec(json!({"kind": "batch", "window_ms": 1000})), at(0));
        b.changes(at(5), &[(0, f(7.0))], &none);
        let out = b.resync(at(10), &|| two());
        assert!(out[0].resync && out[0].samples.len() == 2);
        assert!(b.tick(at(1000), &|| none()).is_empty(), "the buffer was dropped");
        let mut i = Trigger::new(&spec(json!({"kind": "interval", "every_ms": 1000})), at(0));
        assert!(i.resync(at(10), &|| two()).is_empty());
    }

    #[test]
    fn any_of_runs_every_member_and_names_the_one_that_fired() {
        let mut t = Trigger::new(
            &spec(
                json!({"kind": "any_of", "triggers": [{"kind": "on_change", "per": "stream"}, {"kind": "interval", "every_ms": 60000},
                                                         {"kind": "event", "events": ["device_status_changed"]}]}),
            ),
            at(0),
        );
        assert_eq!(t.next_wakeup(), Some(at(60_000)));
        let out = t.changes(at(100), &[(0, f(1.0))], &none);
        assert_eq!(out.iter().map(|x| x.kind).collect::<Vec<_>>(), ["on_change"]);
        let out = t.tick(at(60_000), &|| two());
        assert_eq!(out.iter().map(|x| x.kind).collect::<Vec<_>>(), ["interval"]);
        let ev = EventObs { name: "device_status_changed".into(), fields: json!({}), ts: at(0) };
        assert_eq!(t.event(&ev, &|| none())[0].kind, "event");
    }

    #[test]
    fn nan_and_infinite_values_are_handled() {
        let mut t = Trigger::new(&spec(json!({"kind": "on_change", "deadband": {"absolute": 1.0}})), at(0));
        t.changes(at(0), &[(0, f(f64::NAN))], &none);
        assert!(t.changes(at(100), &[(0, f(f64::NAN))], &none).is_empty(), "NaN stays NaN");
        assert_eq!(t.changes(at(200), &[(0, f(1.0))], &none).len(), 1, "NaN to a number is a change");
        assert_eq!(t.changes(at(300), &[(0, f(f64::INFINITY))], &none).len(), 1);
    }
}
