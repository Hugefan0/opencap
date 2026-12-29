//! Property test of the alarm state machine (`docs/spec/alarms.md` sections 3 to 6): random readings, bad periods,
//! waits, acknowledgements and restarts against a second, separately written model of the spec's table and delays.

use opentag_core::time::Timestamp;
use proptest::prelude::*;

use opentag_alarms::{AlarmState, Event, Monitor, Transition};
use opentag_core::config::alarms::{AlarmKind, AlarmSpec, ConditionKind, LimitSpec, Limits, OnBadQuality};
use opentag_core::value::{Quality, TagValue, Value};

#[derive(Debug, Clone)]
enum Op {
    /// A reading after `dt` ms.
    Reading { dt: i64, value: i64, good: bool },
    /// `dt` ms pass and the engine's timer fires.
    Wait { dt: i64 },
    /// Acknowledge; `behind` > 0 names an occurrence the operator saw earlier.
    Ack { bad: bool, named: bool, behind: u64 },
    /// opentag stops and starts: states survive, running delays do not.
    Restart,
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    let op = prop_oneof![
        6 => (0i64..250, 0i64..100, prop::bool::weighted(0.85))
            .prop_map(|(dt, value, good)| Op::Reading { dt, value, good }),
        3 => (0i64..400).prop_map(|dt| Op::Wait { dt }),
        3 => (any::<bool>(), any::<bool>(), prop_oneof![4 => Just(0u64), 1 => 1u64..3])
            .prop_map(|(bad, named, behind)| Op::Ack { bad, named, behind }),
        1 => Just(Op::Restart),
    ];
    prop::collection::vec(op, 1..120)
}

#[derive(Debug, Clone, Copy)]
struct Params {
    limit: i64,
    deadband: i64,
    on: i64,
    off: i64,
}

fn params() -> impl Strategy<Value = Params> {
    let delay = prop_oneof![2 => Just(0i64), 3 => 1i64..500];
    (20i64..80, 0i64..15, delay.clone(), delay).prop_map(|(limit, deadband, on, off)| Params {
        limit,
        deadband,
        on,
        off,
    })
}

fn spec(p: Params) -> AlarmSpec {
    AlarmSpec {
        limits: Some(Limits { hi: Some(LimitSpec::at(p.limit as f64)), ..Default::default() }),
        deadband: p.deadband as f64,
        on_delay_ms: p.on,
        off_delay_ms: p.off,
        on_bad_quality: OnBadQuality::Raise,
        ..AlarmSpec::new("x", "P/D/T", AlarmKind::Limit)
    }
}

/// The spec's rules for one condition, written again.
#[derive(Debug, Clone, Default)]
struct Model {
    raised: bool,
    unacked: bool,
    occurrence: u64,
    /// Since when the readings have asked for the other `raised`.
    since: Option<i64>,
}

impl Model {
    fn state(&self) -> AlarmState {
        match (self.raised, self.unacked) {
            (true, true) => AlarmState::Active,
            (true, false) => AlarmState::Acknowledged,
            (false, true) => AlarmState::UnackedCleared,
            (false, false) => AlarmState::Cleared,
        }
    }

    fn due(&mut self, now: i64, p: Params) -> Option<Event> {
        let since = self.since?;
        if now - since < if self.raised { p.off } else { p.on } {
            return None;
        }
        self.since = None;
        self.raised = !self.raised;
        if self.raised {
            self.occurrence += 1;
            self.unacked = true;
            Some(Event::Activated)
        } else {
            Some(Event::Cleared)
        }
    }

    /// `answer`: `Some(true)` met, `Some(false)` gone, `None` hold.
    fn reading(&mut self, answer: Option<bool>, now: i64, p: Params) -> Vec<Event> {
        let mut out: Vec<Event> = self.due(now, p).into_iter().collect();
        if answer == Some(!self.raised) {
            self.since.get_or_insert(now);
        } else {
            self.since = None;
        }
        out.extend(self.due(now, p));
        out
    }

    fn ack(&mut self, named: Option<u64>) -> bool {
        if !self.unacked || named.is_some_and(|n| n != self.occurrence) {
            return false;
        }
        self.unacked = false;
        true
    }
}

fn allowed(from: AlarmState, event: Event, to: AlarmState) -> bool {
    use AlarmState::*;
    matches!(
        (from, event, to),
        (Cleared | UnackedCleared, Event::Activated, Active)
            | (Active, Event::Cleared, UnackedCleared)
            | (Acknowledged, Event::Cleared, Cleared)
            | (Active, Event::Acknowledged, Acknowledged)
            | (UnackedCleared, Event::Acknowledged, Cleared)
    )
}

const KINDS: [ConditionKind; 2] = [ConditionKind::Hi, ConditionKind::Bad];

struct World {
    p: Params,
    monitor: Monitor,
    models: [Model; 2],
    /// state and occurrence of each condition as the transitions tell it
    seen: [(AlarmState, u64); 2],
    now: i64,
    last: Option<TagValue>,
}

impl World {
    fn new(p: Params) -> Self {
        Self {
            p,
            monitor: Monitor::new(spec(p)),
            models: Default::default(),
            seen: [(AlarmState::Cleared, 0); 2],
            now: 1000,
            last: None,
        }
    }

    /// Each transition follows the table from the state before it, and only an activation counts a new occurrence.
    fn follow(&mut self, got: &[Transition]) -> Result<[Vec<Event>; 2], TestCaseError> {
        let mut events: [Vec<Event>; 2] = Default::default();
        for t in got {
            let i = KINDS.iter().position(|k| *k == t.condition).expect("a configured condition");
            let (state, occurrence) = self.seen[i];
            prop_assert!(allowed(state, t.event, t.state), "{state:?} -{:?}-> {:?}", t.event, t.state);
            let expect = occurrence + u64::from(t.event == Event::Activated);
            prop_assert_eq!(t.occurrence, expect);
            self.seen[i] = (t.state, t.occurrence);
            events[i].push(t.event);
        }
        Ok(events)
    }

    fn step(&mut self, op: &Op) -> Result<(), TestCaseError> {
        match *op {
            Op::Reading { dt, value, good } => {
                self.now += dt;
                let reading = if good {
                    TagValue::good(Value::Int(value), Timestamp::now())
                } else {
                    TagValue::bad(Quality::BadComm, Some(Timestamp::now()))
                };
                let before = self.monitor.condition(ConditionKind::Hi).unwrap().state();
                let hi_due = self.models[0].since.is_some();
                let got = self.monitor.observe(&reading, self.now);
                let events = self.follow(&got)?;
                let hi = good.then_some(()).and_then(|()| {
                    if value >= self.p.limit {
                        Some(true)
                    } else if value < self.p.limit - self.p.deadband {
                        Some(false)
                    } else {
                        None
                    }
                });
                let (now, p) = (self.now, self.p);
                prop_assert_eq!(&events[0], &self.models[0].reading(hi, now, p), "hi at {}", now);
                prop_assert_eq!(&events[1], &self.models[1].reading(Some(!good), now, p), "bad at {}", now);
                // a bad reading never moves the process condition (only a delay that had already run out may)
                if !good && !hi_due {
                    prop_assert_eq!(self.monitor.condition(ConditionKind::Hi).unwrap().state(), before);
                }
                self.last = Some(reading);
            }
            Op::Wait { dt } => {
                self.now += dt;
                let got = self.monitor.tick(self.now);
                let events = self.follow(&got)?;
                for i in 0..2 {
                    let want: Vec<Event> = self.models[i].due(self.now, self.p).into_iter().collect();
                    prop_assert_eq!(&events[i], &want, "{:?} after a wait to {}", KINDS[i], self.now);
                }
            }
            Op::Ack { bad, named, behind } => {
                let i = usize::from(bad);
                let named = named.then(|| self.models[i].occurrence.saturating_sub(behind));
                let result = self.monitor.ack(KINDS[i], named);
                prop_assert_eq!(result.is_ok(), self.models[i].ack(named), "{:?}", result);
                if let Ok(t) = result {
                    self.follow(&[t])?;
                }
            }
            Op::Restart => {
                let mut next = Monitor::new(spec(self.p));
                for (kind, c) in self.monitor.conditions() {
                    prop_assert!(next.restore(kind, c.state(), c.occurrence()));
                }
                self.monitor = next;
                for m in &mut self.models {
                    m.since = None;
                }
            }
        }
        for (i, kind) in KINDS.iter().enumerate() {
            let c = self.monitor.condition(*kind).unwrap();
            prop_assert_eq!(c.state(), self.models[i].state(), "{:?} at {}", kind, self.now);
            prop_assert_eq!(c.occurrence(), self.models[i].occurrence);
            prop_assert_eq!((c.state(), c.occurrence()), self.seen[i], "every change is a transition");
        }
        // a timer is only ever asked for in the future
        prop_assert!(self.monitor.deadline().is_none_or(|d| d > self.now));
        Ok(())
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    #[test]
    fn the_state_machine_follows_the_spec(p in params(), ops in ops()) {
        let mut w = World::new(p);
        for op in &ops {
            w.step(op)?;
        }
    }

    /// A condition that stays met gets raised, and one that stays gone clears, within its delay.
    #[test]
    fn a_steady_answer_wins_after_its_delay(p in params(), ops in ops(), met in any::<bool>()) {
        let mut w = World::new(p);
        for op in &ops {
            w.step(op)?;
        }
        let value = if met { p.limit } else { p.limit - p.deadband - 1 };
        w.step(&Op::Reading { dt: 1, value, good: true })?;
        w.step(&Op::Wait { dt: if met { p.on } else { p.off } })?;
        prop_assert_eq!(w.monitor.condition(ConditionKind::Hi).unwrap().state().raised(), met);
    }
}
