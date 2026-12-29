//! One definition at work: what each new reading of its tag says to each of its conditions (`docs/spec/alarms.md`
//! sections 3 and 4), and the timers it waits for. Pure.

use std::collections::VecDeque;

use opentag_core::config::alarms::{AlarmKind, AlarmSpec, ConditionKind, Direction, StateValue, DEFAULT_WINDOW_MS};
use opentag_core::value::{Quality, TagValue, Value};

use crate::machine::{AckError, AlarmState, Condition, Delays, Event, Raw};

/// One change of one condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transition {
    pub condition: ConditionKind,
    pub event: Event,
    pub state: AlarmState,
    pub occurrence: u64,
}

/// The recent readings of a rate of change alarm: enough of them to find the newest one at least `window` old.
#[derive(Debug, Default)]
struct RateHistory {
    samples: VecDeque<(i64, f64)>,
}

impl RateHistory {
    /// Add the reading `(now, v)`; the change per millisecond against the reference sample, `None` until there is one.
    fn push(&mut self, now: i64, v: f64, window: i64) -> Option<f64> {
        if self.samples.back().is_some_and(|(t, _)| *t > now) {
            self.samples.clear(); // the clock stepped back
        }
        let horizon = now - window;
        while self.samples.get(1).is_some_and(|(t, _)| *t <= horizon) {
            self.samples.pop_front();
        }
        let rate = self.samples.front().filter(|(t, _)| *t <= horizon).map(|(t, old)| (v - old) / (now - t) as f64);
        // thinned to about 100 samples a window, whatever the scan rate
        let step = (window / 100).max(1);
        if self.samples.back().is_none_or(|(t, _)| now - t >= step) {
            self.samples.push_back((now, v));
        }
        rate
    }
}

#[derive(Debug)]
pub struct Monitor {
    spec: AlarmSpec,
    conditions: Vec<(ConditionKind, Condition)>,
    history: RateHistory,
    last: Option<TagValue>,
    /// When the last reading (real or idle) was evaluated.
    last_at: i64,
    /// How long without a reading before a good value counts as unchanged (rate of change only).
    idle_ms: i64,
}

impl Monitor {
    pub fn new(spec: AlarmSpec) -> Self {
        let conditions = spec.conditions().into_iter().map(|c| (c, Condition::default())).collect();
        let idle_ms = spec.window_ms.unwrap_or(DEFAULT_WINDOW_MS);
        Self { spec, conditions, history: RateHistory::default(), last: None, last_at: 0, idle_ms }
    }

    pub fn spec(&self) -> &AlarmSpec {
        &self.spec
    }

    /// The tag is polled every `scan_ms`: a rate of change alarm waits two scans (or its window, when longer) before it
    /// takes a missing reading to mean "unchanged" (a derived tag is only written when it changes).
    pub fn set_scan_ms(&mut self, scan_ms: i64) {
        let window = self.spec.window_ms.unwrap_or(DEFAULT_WINDOW_MS);
        self.idle_ms = window.max(scan_ms.saturating_mul(2));
    }

    /// Put back a persisted condition. `false` when the definition no longer has it.
    pub fn restore(&mut self, kind: ConditionKind, state: AlarmState, occurrence: u64) -> bool {
        match self.conditions.iter_mut().find(|(k, _)| *k == kind) {
            Some((_, c)) => {
                *c = Condition::restore(state, occurrence);
                true
            }
            None => false,
        }
    }

    pub fn condition(&self, kind: ConditionKind) -> Option<&Condition> {
        self.conditions.iter().find(|(k, _)| *k == kind).map(|(_, c)| c)
    }

    pub fn conditions(&self) -> impl Iterator<Item = (ConditionKind, &Condition)> {
        self.conditions.iter().map(|(k, c)| (*k, c))
    }

    /// The last reading seen.
    pub fn last(&self) -> Option<&TagValue> {
        self.last.as_ref()
    }

    /// A new reading of the tag.
    pub fn observe(&mut self, reading: &TagValue, now: i64) -> Vec<Transition> {
        let rate = self.rate_of(reading, now);
        self.last = Some(reading.clone());
        self.last_at = now;
        let delays = self.delays();
        let mut out = Vec::new();
        for (kind, c) in &mut self.conditions {
            let raw = raw(&self.spec, *kind, reading, rate);
            // a delay that ran out before this reading came: the earlier answer had held long enough
            if let Some(event) = c.tick(now, delays) {
                out.push(Transition { condition: *kind, event, state: c.state(), occurrence: c.occurrence() });
            }
            if let Some(event) = c.observe(raw, now, delays) {
                out.push(Transition { condition: *kind, event, state: c.state(), occurrence: c.occurrence() });
            }
        }
        out
    }

    /// Time passed: finish the delays that are over, and let a rate of change alarm see an unchanged value.
    pub fn tick(&mut self, now: i64) -> Vec<Transition> {
        let delays = self.delays();
        let mut out = Vec::new();
        for (kind, c) in &mut self.conditions {
            if let Some(event) = c.tick(now, delays) {
                out.push(Transition { condition: *kind, event, state: c.state(), occurrence: c.occurrence() });
            }
        }
        if self.idle_deadline().is_some_and(|d| d <= now) {
            if let Some(last) = self.last.clone() {
                out.extend(self.observe(&last, now));
            }
        }
        out
    }

    /// The next time [`Monitor::tick`] has something to do.
    pub fn deadline(&self) -> Option<i64> {
        let delays = self.delays();
        self.conditions.iter().filter_map(|(_, c)| c.deadline(delays)).chain(self.idle_deadline()).min()
    }

    pub fn check_ack(&self, kind: ConditionKind, occurrence: Option<u64>) -> Result<(), AckError> {
        self.condition(kind).ok_or(AckError::NothingToAcknowledge)?.check_ack(occurrence)
    }

    pub fn ack(&mut self, kind: ConditionKind, occurrence: Option<u64>) -> Result<Transition, AckError> {
        let (_, c) = self.conditions.iter_mut().find(|(k, _)| *k == kind).ok_or(AckError::NothingToAcknowledge)?;
        let event = c.ack(occurrence)?;
        Ok(Transition { condition: kind, event, state: c.state(), occurrence: c.occurrence() })
    }

    fn delays(&self) -> Delays {
        Delays { on_ms: self.spec.on_delay_ms, off_ms: self.spec.off_delay_ms }
    }

    /// Only a raised or waiting rate condition needs to hear that nothing changed.
    fn idle_deadline(&self) -> Option<i64> {
        if self.spec.kind != AlarmKind::RateOfChange {
            return None;
        }
        let c = self.condition(ConditionKind::Rate)?;
        let waiting = c.state().raised() || c.deadline(self.delays()).is_some();
        let good = self.last.as_ref().is_some_and(|v| v.quality == Quality::Good);
        (waiting && good).then(|| self.last_at.saturating_add(self.idle_ms))
    }

    /// The rate in the definition's units and direction, `None` when it cannot be told.
    fn rate_of(&mut self, reading: &TagValue, now: i64) -> Option<f64> {
        if self.spec.kind != AlarmKind::RateOfChange {
            return None;
        }
        let Some(v) = number(reading).filter(|_| reading.quality == Quality::Good) else {
            self.history = RateHistory::default();
            return None;
        };
        let window = self.spec.window_ms.unwrap_or(DEFAULT_WINDOW_MS);
        let per_ms = self.history.push(now, v, window)?;
        let r = per_ms * 1000.0 * self.spec.per.unwrap_or_default().seconds();
        Some(match self.spec.direction.unwrap_or_default() {
            Direction::Rise => r,
            Direction::Fall => -r,
            Direction::Both => r.abs(),
        })
    }
}

/// A finite number: ints, floats, and bools as 0 and 1.
fn number(tv: &TagValue) -> Option<f64> {
    tv.value.as_ref()?.number().filter(|f| f.is_finite())
}

/// What the reading says to one condition (the table of spec section 3). `rate` is the definition's rate of change.
pub fn raw(spec: &AlarmSpec, kind: ConditionKind, reading: &TagValue, rate: Option<f64>) -> Raw {
    if kind == ConditionKind::Bad {
        return match reading.quality {
            Quality::Good => Raw::Reset,
            // never read since the start: say nothing
            Quality::Stale if reading.source_ts.is_none() => Raw::Hold,
            _ => Raw::Set,
        };
    }
    if reading.quality != Quality::Good {
        return Raw::Hold;
    }
    let deadband = spec.deadband;
    match kind {
        ConditionKind::State => state_raw(spec.state.as_ref(), reading.value.as_ref()),
        ConditionKind::Rate => match (rate, spec.rate) {
            (Some(r), Some(limit)) => high(r, limit, deadband),
            _ => Raw::Hold,
        },
        limit => {
            let (Some(v), Some(l)) = (number(reading), spec.limits.as_ref().and_then(|l| l.get(limit))) else {
                return Raw::Hold;
            };
            match limit {
                ConditionKind::Hi | ConditionKind::Hihi => high(v, l.value, deadband),
                _ => high(-v, -l.value, deadband),
            }
        }
    }
}

/// Set at or above the limit, reset below the limit less the deadband (a low limit is the same, mirrored).
fn high(v: f64, limit: f64, deadband: f64) -> Raw {
    if v >= limit {
        Raw::Set
    } else if v < limit - deadband {
        Raw::Reset
    } else {
        Raw::Hold
    }
}

fn state_raw(state: Option<&StateValue>, value: Option<&Value>) -> Raw {
    let Some(value) = value else { return Raw::Hold };
    let number = value.number().filter(|f| f.is_finite());
    let truth = number.map(|f| f != 0.0);
    let met = match state {
        None => truth,
        Some(StateValue::Bool(want)) => truth.map(|t| t == *want),
        Some(StateValue::Number(want)) => number.map(|f| f == *want),
        Some(StateValue::Text(want)) => match value {
            Value::Str(s) => Some(s == want),
            _ => None,
        },
    };
    match met {
        Some(true) => Raw::Set,
        Some(false) => Raw::Reset,
        None => Raw::Hold,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentag_core::config::alarms::{LimitSpec, Limits, OnBadQuality, RatePer};
    use opentag_core::time::Timestamp;

    fn good(v: f64) -> TagValue {
        TagValue::good(Value::Float(v), Timestamp::now())
    }

    fn bad() -> TagValue {
        TagValue::bad(Quality::BadComm, Some(Timestamp::now()))
    }

    fn limit_spec() -> AlarmSpec {
        AlarmSpec {
            limits: Some(Limits {
                hihi: Some(LimitSpec::at(90.0)),
                hi: Some(LimitSpec::at(80.0)),
                lo: Some(LimitSpec::at(20.0)),
                lolo: Some(LimitSpec::at(10.0)),
            }),
            deadband: 2.0,
            ..AlarmSpec::new("l", "P/D/T", AlarmKind::Limit)
        }
    }

    fn changes(t: Vec<Transition>) -> Vec<(ConditionKind, Event)> {
        t.into_iter().map(|t| (t.condition, t.event)).collect()
    }

    #[test]
    fn limits_are_independent_and_clear_past_the_deadband() {
        use ConditionKind::{Hi, Hihi, Lo, Lolo};
        let mut m = Monitor::new(limit_spec());
        assert_eq!(changes(m.observe(&good(50.0), 0)), []);
        assert_eq!(changes(m.observe(&good(80.0), 1)), [(Hi, Event::Activated)], "at the limit is met");
        assert_eq!(changes(m.observe(&good(95.0), 2)), [(Hihi, Event::Activated)]);
        assert_eq!(changes(m.observe(&good(88.0), 3)), [], "hihi holds inside its deadband");
        assert_eq!(changes(m.observe(&good(87.9), 4)), [(Hihi, Event::Cleared)]);
        assert_eq!(changes(m.observe(&good(78.0), 5)), []);
        assert_eq!(
            changes(m.observe(&good(10.0), 6)),
            [(Hi, Event::Cleared), (Lo, Event::Activated), (Lolo, Event::Activated)]
        );
        assert_eq!(changes(m.observe(&good(12.0), 7)), []);
        assert_eq!(changes(m.observe(&good(12.1), 8)), [(Lolo, Event::Cleared)]);
        assert_eq!(changes(m.observe(&good(f64::NAN), 9)), [], "not a number says nothing");
        assert_eq!(changes(m.observe(&good(30.0), 10)), [(Lo, Event::Cleared)]);
    }

    #[test]
    fn bad_quality_holds_the_process_conditions() {
        let mut m = Monitor::new(limit_spec());
        m.observe(&good(85.0), 0);
        assert_eq!(changes(m.observe(&bad(), 1)), [], "a lost link clears nothing");
        assert_eq!(m.condition(ConditionKind::Hi).unwrap().state(), AlarmState::Active);
    }

    #[test]
    fn bad_quality_raises_when_configured_but_not_before_the_first_read() {
        let spec = AlarmSpec { on_bad_quality: OnBadQuality::Raise, ..limit_spec() };
        let mut m = Monitor::new(spec);
        let never = TagValue::bad(Quality::Stale, None);
        assert_eq!(changes(m.observe(&never, 0)), []);
        assert_eq!(changes(m.observe(&bad(), 1)), [(ConditionKind::Bad, Event::Activated)]);
        assert_eq!(changes(m.observe(&TagValue::bad(Quality::Stale, Some(Timestamp::now())), 2)), []);
        assert_eq!(changes(m.observe(&good(50.0), 3)), [(ConditionKind::Bad, Event::Cleared)]);
    }

    #[test]
    fn digital_states() {
        let case = |state: Option<StateValue>, v: Value, want: Raw| {
            let spec = AlarmSpec { state: state.clone(), ..AlarmSpec::new("d", "P/D/T", AlarmKind::Digital) };
            let got = raw(&spec, ConditionKind::State, &TagValue::good(v.clone(), Timestamp::now()), None);
            assert_eq!(got, want, "{state:?} {v:?}");
        };
        case(None, Value::Bool(true), Raw::Set);
        case(None, Value::Bool(false), Raw::Reset);
        case(Some(StateValue::Bool(false)), Value::Bool(false), Raw::Set);
        case(Some(StateValue::Bool(true)), Value::Int(5), Raw::Set);
        case(Some(StateValue::Number(3.0)), Value::Int(3), Raw::Set);
        case(Some(StateValue::Number(3.0)), Value::Int(4), Raw::Reset);
        case(Some(StateValue::Number(1.0)), Value::Bool(true), Raw::Set);
        case(Some(StateValue::Text("FAULT".into())), Value::Str("FAULT".into()), Raw::Set);
        case(Some(StateValue::Text("FAULT".into())), Value::Str("RUN".into()), Raw::Reset);
        case(Some(StateValue::Text("FAULT".into())), Value::Int(1), Raw::Hold);
        case(None, Value::Str("x".into()), Raw::Hold);
    }

    fn rate_spec(direction: Direction) -> AlarmSpec {
        AlarmSpec {
            rate: Some(60.0),
            per: Some(RatePer::Minute),
            direction: Some(direction),
            window_ms: Some(1000),
            ..AlarmSpec::new("r", "P/D/T", AlarmKind::RateOfChange)
        }
    }

    #[test]
    fn rate_of_change_waits_for_a_full_window_and_respects_the_direction() {
        // the limit is 1 unit a second
        let mut m = Monitor::new(rate_spec(Direction::Rise));
        m.set_scan_ms(500);
        assert_eq!(changes(m.observe(&good(0.0), 0)), []);
        assert_eq!(changes(m.observe(&good(10.0), 500)), [], "no sample a window old yet");
        assert_eq!(changes(m.observe(&good(10.0), 1000)), [(ConditionKind::Rate, Event::Activated)]);
        assert_eq!(changes(m.observe(&good(5.0), 2000)), [(ConditionKind::Rate, Event::Cleared)], "falling");
        let mut fall = Monitor::new(rate_spec(Direction::Fall));
        fall.observe(&good(10.0), 0);
        assert_eq!(changes(fall.observe(&good(5.0), 1000)), [(ConditionKind::Rate, Event::Activated)]);
        let mut both = Monitor::new(rate_spec(Direction::Both));
        both.observe(&good(10.0), 0);
        assert_eq!(changes(both.observe(&good(8.0), 1000)), [(ConditionKind::Rate, Event::Activated)]);
    }

    #[test]
    fn a_value_that_stops_changing_clears_the_rate_alarm_without_a_new_reading() {
        let mut m = Monitor::new(rate_spec(Direction::Both));
        assert_eq!(m.deadline(), None);
        m.observe(&good(0.0), 0);
        m.observe(&good(10.0), 1000);
        assert_eq!(m.deadline(), Some(2000), "one window, as no scan rate is known");
        assert_eq!(changes(m.tick(1999)), []);
        assert_eq!(changes(m.tick(2000)), [(ConditionKind::Rate, Event::Cleared)]);
        assert_eq!(m.deadline(), None);
    }

    #[test]
    fn bad_quality_drops_the_rate_history() {
        let mut m = Monitor::new(rate_spec(Direction::Both));
        m.observe(&good(0.0), 0);
        m.observe(&bad(), 500);
        assert_eq!(changes(m.observe(&good(100.0), 1500)), [], "no jump across a bad period");
        assert_eq!(changes(m.observe(&good(100.0), 2500)), []);
    }

    #[test]
    fn a_slow_scan_is_measured_over_the_scan() {
        let mut m = Monitor::new(rate_spec(Direction::Both));
        m.set_scan_ms(10_000);
        m.observe(&good(0.0), 0);
        // 5 units in 10 s is half the limit, although the window is 1 s
        assert_eq!(changes(m.observe(&good(5.0), 10_000)), []);
        assert_eq!(changes(m.observe(&good(25.0), 20_000)), [(ConditionKind::Rate, Event::Activated)]);
        assert_eq!(m.deadline(), Some(40_000));
    }
}
