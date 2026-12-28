//! Time-window aggregates of a derived tag (docs/spec/derived-tags.md section 2.5, D-570).
//!
//! A [`Window`] is pure state: it is handed the time of each sample **in monotonic milliseconds** (the caller injects
//! the clock, so a test moves time by hand and a step of the wall clock changes nothing) and the sample itself, and
//! answers with the aggregate of the **good** samples of the window.
//!
//! * **Sliding.** The window at time `now` is `(now - span, now]`: a sample exactly `span` old has left it. Samples are
//!   kept one per evaluation in a ring, so the memory of a tag is `span / period` samples, bounded when the project is
//!   loaded (`MAX_WINDOW_SAMPLES`); the ring also has a hard cap that drops the oldest sample (and counts it) if a
//!   clock or a task misbehaves.
//! * **Tumbling.** Consecutive windows `[start, start + span)` from the first sample of the tag. The output is the
//!   aggregate of the **last window that ended** until the next one ends; before the first one ends there is none. The
//!   memory is a fixed accumulator. With a [`Calendar`] the windows begin at round times of the clock instead (D-774): then
//!   the wall time of a sample says which window it belongs to, and nothing else. A window never goes back: a clock that is
//!   set back a little keeps filling the one that is open; a clock set back by more than a window was wrong before, and the
//!   windows start over.
//! * **Quality.** A sample that is not good is left out. A window with no good sample is bad, with the quality of the
//!   newest sample that was left out, `stale` when there was none.

use std::collections::VecDeque;

use opentag_core::config::derived::{WindowAgg, WindowMode};
use opentag_core::value::Quality;

use super::calendar::Calendar;

/// One reading of the input, as the window sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sample {
    Good(f64),
    /// Not usable; the quality is why (never read counts as `stale`).
    Bad(Quality),
}

/// What the window says after a sample.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WinOut {
    Value(f64),
    Bad(Quality),
}

/// The aggregate of a set of good samples, kept as running numbers (the tumbling window) or computed from the ring.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Acc {
    pub n: u64,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
    pub first: Option<(i64, f64)>,
    pub last: Option<(i64, f64)>,
    /// The quality of the newest sample that was left out.
    pub last_bad: Option<Quality>,
}

impl Acc {
    pub const EMPTY: Acc =
        Acc { n: 0, sum: 0.0, min: f64::INFINITY, max: f64::NEG_INFINITY, first: None, last: None, last_bad: None };

    fn add(&mut self, t: i64, v: f64) {
        self.n += 1;
        self.sum += v;
        self.min = self.min.min(v);
        self.max = self.max.max(v);
        if self.first.is_none() {
            self.first = Some((t, v));
        }
        self.last = Some((t, v));
    }

    fn leave_out(&mut self, q: Quality) {
        self.last_bad = Some(q);
    }

    fn result(&self, agg: WindowAgg, per_s: f64) -> WinOut {
        if self.n == 0 {
            return WinOut::Bad(self.last_bad.unwrap_or(Quality::Stale));
        }
        match agg {
            WindowAgg::Avg => WinOut::Value(self.sum / self.n as f64),
            WindowAgg::Min => WinOut::Value(self.min),
            WindowAgg::Max => WinOut::Value(self.max),
            WindowAgg::Sum => WinOut::Value(self.sum),
            WindowAgg::Count => WinOut::Value(self.n as f64),
            WindowAgg::Rate => match (self.first, self.last) {
                (Some((t0, v0)), Some((t1, v1))) if t1 > t0 => {
                    WinOut::Value((v1 - v0) / ((t1 - t0) as f64 / 1000.0) * per_s)
                }
                // one sample, or all of them at one instant: no change over time can be told
                _ => WinOut::Bad(Quality::Stale),
            },
        }
    }
}

/// What a window holds: all of it that a restart would lose.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Held {
    /// Sliding: the good samples `(monotonic ms, value)`, oldest first.
    pub ring: VecDeque<(i64, f64)>,
    /// Sliding: the quality of the newest sample left out since the last good one, for an empty window.
    pub ring_bad: Option<Quality>,
    /// Tumbling: where the current window began (wall time in ms with a calendar, else monotonic), what it holds so far, and
    /// the last one that ended.
    pub start: Option<i64>,
    pub acc: Acc,
    pub ended: Option<WinOut>,
}

impl Held {
    pub const NOTHING: Held = Held { ring: VecDeque::new(), ring_bad: None, start: None, acc: Acc::EMPTY, ended: None };
}

/// The state of one window tag.
#[derive(Debug, Clone)]
pub struct Window {
    agg: WindowAgg,
    mode: WindowMode,
    span_ms: i64,
    per_s: f64,
    calendar: Option<Calendar>,
    ring_cap: usize,
    held: Held,
    /// Samples dropped by the hard cap of the ring (never expected at the validated sizes).
    pub dropped: u64,
}

impl Window {
    /// `per_s` is the length in seconds of the time unit of a rate (`per`); `period_ms` the evaluation period, which
    /// sizes the ring.
    pub fn new(agg: WindowAgg, mode: WindowMode, span_ms: i64, period_ms: i64, per_s: f64) -> Window {
        let expected = (span_ms / period_ms.max(1)).max(1) as usize + 2;
        Window {
            agg,
            mode,
            span_ms: span_ms.max(1),
            per_s,
            calendar: None,
            ring_cap: expected * 2 + 16,
            held: Held::NOTHING,
            dropped: 0,
        }
    }

    /// A tumbling window that begins at the round times of `calendar`.
    pub fn on(mut self, calendar: Calendar) -> Window {
        self.calendar = Some(calendar);
        self
    }

    pub(super) fn follows_the_clock(&self) -> bool {
        self.calendar.is_some()
    }

    pub(super) fn content(&self) -> &Held {
        &self.held
    }

    /// Go on with what a window of the same definition held before a restart.
    pub(super) fn restore(&mut self, mut held: Held) {
        let over = held.ring.len().saturating_sub(self.ring_cap);
        held.ring.drain(..over);
        self.held = held;
    }

    /// Whether a sample of the past still counts at the monotonic time `now` (a tumbling window: always).
    pub(super) fn has_samples_at(&self, now: i64) -> bool {
        match self.mode {
            WindowMode::Sliding => self.held.ring.back().is_some_and(|(t, _)| *t > now - self.span_ms),
            WindowMode::Tumbling => self.held.start.is_some(),
        }
    }

    /// How many samples the sliding ring holds now (for the tests and the state route).
    pub fn held(&self) -> usize {
        self.held.ring.len()
    }

    /// The window after the sample `s` taken at monotonic time `now_ms`, when the clock on the wall said `wall_ms`.
    pub fn push_at(&mut self, now_ms: i64, wall_ms: i64, s: Sample) -> WinOut {
        match self.mode {
            WindowMode::Sliding => self.push_sliding(now_ms, s),
            WindowMode::Tumbling => {
                match self.calendar {
                    Some(calendar) => self.turn_with_the_clock(calendar, wall_ms),
                    None => self.turn(now_ms),
                }
                match s {
                    Sample::Good(v) => self.held.acc.add(now_ms, v),
                    Sample::Bad(q) => self.held.acc.leave_out(q),
                }
                self.held.ended.unwrap_or(WinOut::Bad(Quality::Stale))
            }
        }
    }

    fn push_sliding(&mut self, now: i64, s: Sample) -> WinOut {
        let held = &mut self.held;
        // a sample exactly `span` old has left the window
        while held.ring.front().is_some_and(|(t, _)| *t <= now - self.span_ms) {
            held.ring.pop_front();
        }
        match s {
            Sample::Good(v) => {
                if held.ring.len() >= self.ring_cap {
                    held.ring.pop_front();
                    self.dropped += 1;
                }
                held.ring.push_back((now, v));
                held.ring_bad = None;
            }
            Sample::Bad(q) => held.ring_bad = Some(q),
        }
        let mut acc = Acc { last_bad: held.ring_bad, ..Acc::EMPTY };
        for (t, v) in &held.ring {
            acc.add(*t, *v);
        }
        acc.result(self.agg, self.per_s)
    }

    /// Begin a new window when the one that was filling has ended by the monotonic clock.
    fn turn(&mut self, now: i64) {
        let start = *self.held.start.get_or_insert(now);
        if now >= start + self.span_ms {
            // a stall of more than one window leaves empty ones in between
            let k = (now - start) / self.span_ms;
            self.begin(start + k * self.span_ms, k == 1);
        }
    }

    /// The same by the clock on the wall.
    fn turn_with_the_clock(&mut self, calendar: Calendar, wall: i64) {
        let start = calendar.start_of(wall);
        let Some(open) = self.held.start else {
            self.held.start = Some(start);
            return;
        };
        if start > open {
            // is the open window the one right before this one?
            self.begin(start, calendar.start_of(start - 1) <= open);
        } else if wall < calendar.start_of(open - 1) {
            self.held = Held { start: Some(start), ..Held::NOTHING };
        }
    }

    /// The open window has ended; its answer is shown until the next one ends, unless whole windows without a sample lie between.
    fn begin(&mut self, start: i64, next: bool) {
        let ended = if next { self.held.acc.result(self.agg, self.per_s) } else { WinOut::Bad(Quality::Stale) };
        self.held.ended = Some(ended);
        self.held.acc = Acc::EMPTY;
        self.held.start = Some(start);
    }
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;

    use super::*;

    impl Window {
        /// A window that does not follow the clock on the wall has no use for its time.
        fn push(&mut self, now_ms: i64, s: Sample) -> WinOut {
            self.push_at(now_ms, 0, s)
        }
    }

    fn sliding(agg: WindowAgg, span: i64) -> Window {
        Window::new(agg, WindowMode::Sliding, span, 1000, 60.0)
    }

    fn tumbling(agg: WindowAgg, span: i64) -> Window {
        Window::new(agg, WindowMode::Tumbling, span, 1000, 60.0)
    }

    fn v(o: WinOut) -> f64 {
        match o {
            WinOut::Value(f) => f,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_sliding_window_is_open_at_the_old_end_and_closed_at_the_new_one() {
        let mut w = sliding(WindowAgg::Sum, 3000);
        assert_eq!(v(w.push(0, Sample::Good(1.0))), 1.0);
        assert_eq!(v(w.push(1000, Sample::Good(2.0))), 3.0);
        assert_eq!(v(w.push(2000, Sample::Good(4.0))), 7.0);
        // at 3000 the sample taken at 0 is exactly 3000 ms old: gone
        assert_eq!(v(w.push(3000, Sample::Good(8.0))), 14.0);
        // at 3999 the one at 1000 is 2999 ms old: still in
        assert_eq!(v(w.push(3999, Sample::Good(16.0))), 2.0 + 4.0 + 8.0 + 16.0);
        assert_eq!(w.held(), 4);
    }

    #[test]
    fn each_aggregate_over_one_window() {
        let feed = |agg| {
            let mut w = sliding(agg, 10_000);
            let mut last = WinOut::Bad(Quality::Stale);
            for (i, x) in [3.0, 9.0, 6.0].iter().enumerate() {
                last = w.push(i as i64 * 1000, Sample::Good(*x));
            }
            last
        };
        assert_eq!(v(feed(WindowAgg::Avg)), 6.0);
        assert_eq!(v(feed(WindowAgg::Min)), 3.0);
        assert_eq!(v(feed(WindowAgg::Max)), 9.0);
        assert_eq!(v(feed(WindowAgg::Sum)), 18.0);
        assert_eq!(v(feed(WindowAgg::Count)), 3.0);
        // from 3 at t=0 to 6 at t=2 s: 1.5 a second, 90 a minute
        assert_eq!(v(feed(WindowAgg::Rate)), 90.0);
    }

    #[test]
    fn a_rate_needs_two_samples_at_two_times() {
        let mut w = sliding(WindowAgg::Rate, 5000);
        assert_eq!(w.push(0, Sample::Good(10.0)), WinOut::Bad(Quality::Stale));
        assert_eq!(v(w.push(1000, Sample::Good(11.0))), 60.0);
        // the old one leaves: one sample again
        assert_eq!(w.push(6000, Sample::Good(50.0)), WinOut::Bad(Quality::Stale));
        // a counter that was reset gives a negative rate: it is the arithmetic, documented
        assert_eq!(v(w.push(7000, Sample::Good(0.0))), -50.0 * 60.0);
    }

    #[test]
    fn bad_samples_are_left_out_and_an_empty_window_is_bad_with_the_newest_bad_quality() {
        let mut w = sliding(WindowAgg::Avg, 3000);
        assert_eq!(v(w.push(0, Sample::Good(10.0))), 10.0);
        // a bad sample does not count and does not spoil the others
        assert_eq!(v(w.push(1000, Sample::Bad(Quality::BadComm))), 10.0);
        assert_eq!(v(w.push(2000, Sample::Good(20.0))), 15.0);
        // the good ones age out while the input stays bad: the window is empty
        assert_eq!(v(w.push(3000, Sample::Bad(Quality::BadComm))), 20.0, "the one at 0 left, 2000 is still in");
        assert_eq!(w.push(5000, Sample::Bad(Quality::BadComm)), WinOut::Bad(Quality::BadComm));
        // the quality of the newest sample that was left out
        assert_eq!(w.push(6000, Sample::Bad(Quality::Stale)), WinOut::Bad(Quality::Stale));
        assert_eq!(w.push(7000, Sample::Bad(Quality::BadConfig)), WinOut::Bad(Quality::BadConfig));
        // and it recovers with the first good sample, whatever happened before
        assert_eq!(v(w.push(8000, Sample::Good(1.0))), 1.0);
        // a window that never had a sample at all is stale
        let mut fresh = sliding(WindowAgg::Max, 3000);
        assert_eq!(fresh.push(0, Sample::Bad(Quality::Stale)), WinOut::Bad(Quality::Stale));
    }

    #[test]
    fn a_window_with_a_long_gap_forgets_everything_older_than_it() {
        let mut w = sliding(WindowAgg::Count, 3000);
        for t in [0, 1000, 2000] {
            w.push(t, Sample::Good(1.0));
        }
        // the task was starved for a minute: only the new sample is in the window
        assert_eq!(v(w.push(62_000, Sample::Good(1.0))), 1.0);
        assert_eq!(w.held(), 1);
    }

    #[test]
    fn the_ring_is_bounded_whatever_the_clock_does() {
        let mut w = Window::new(WindowAgg::Count, WindowMode::Sliding, 10_000, 1000, 1.0);
        // thousands of samples in the same millisecond (a stuck clock): the ring caps, counts what it dropped
        for _ in 0..10_000 {
            w.push(5, Sample::Good(1.0));
        }
        assert!(w.held() <= 2 * (10 + 2) + 16, "{}", w.held());
        assert!(w.dropped > 9_900, "{}", w.dropped);
    }

    #[test]
    fn a_tumbling_window_gives_the_last_window_that_ended() {
        let mut w = tumbling(WindowAgg::Avg, 3000);
        // nothing has ended yet: no value
        assert_eq!(w.push(0, Sample::Good(1.0)), WinOut::Bad(Quality::Stale));
        assert_eq!(w.push(1000, Sample::Good(2.0)), WinOut::Bad(Quality::Stale));
        assert_eq!(w.push(2000, Sample::Good(3.0)), WinOut::Bad(Quality::Stale));
        // the window [0, 3000) ends: its average, and the sample at 3000 belongs to the next one
        assert_eq!(v(w.push(3000, Sample::Good(100.0))), 2.0);
        assert_eq!(v(w.push(4000, Sample::Good(200.0))), 2.0, "held until the next window ends");
        assert_eq!(v(w.push(5999, Sample::Good(300.0))), 2.0);
        assert_eq!(v(w.push(6000, Sample::Good(0.0))), 200.0);
    }

    #[test]
    fn a_tumbling_window_with_no_good_sample_is_bad_and_a_stall_leaves_a_hole() {
        let mut w = tumbling(WindowAgg::Max, 2000);
        w.push(0, Sample::Bad(Quality::Stale));
        w.push(1000, Sample::Bad(Quality::BadComm));
        assert_eq!(w.push(2000, Sample::Good(5.0)), WinOut::Bad(Quality::BadComm));
        assert_eq!(v(w.push(4000, Sample::Good(6.0))), 5.0);
        // nothing evaluated for several windows: the one that ended is empty, and the clock of the windows jumps
        assert_eq!(w.push(11_000, Sample::Good(7.0)), WinOut::Bad(Quality::Stale));
        assert_eq!(v(w.push(12_000, Sample::Good(8.0))), 7.0, "[10000, 12000) held the sample at 11000");
    }

    #[test]
    fn tumbling_count_and_sum_are_per_window() {
        let mut c = tumbling(WindowAgg::Count, 2000);
        let mut s = tumbling(WindowAgg::Sum, 2000);
        let mut out = (WinOut::Bad(Quality::Stale), WinOut::Bad(Quality::Stale));
        for t in 0..=4 {
            out = (c.push(t * 1000, Sample::Good(10.0)), s.push(t * 1000, Sample::Good(10.0)));
        }
        assert_eq!((v(out.0), v(out.1)), (2.0, 20.0));
    }

    // ---- windows on the clock

    fn at(s: &str) -> i64 {
        DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis()
    }

    /// Hours of a zone, and a push that gives only the time on the wall: the monotonic clock runs beside it.
    fn hours(agg: WindowAgg, zone: &str) -> Window {
        tumbling(agg, 3_600_000).on(Calendar::new(zone.parse().unwrap(), 3_600_000))
    }

    fn see(w: &mut Window, wall: &str, x: f64) -> WinOut {
        w.push_at(at(wall), at(wall), Sample::Good(x))
    }

    const NONE: WinOut = WinOut::Bad(Quality::Stale);

    #[test]
    fn an_hour_on_the_clock_ends_on_the_hour_and_not_an_hour_after_the_first_sample() {
        let mut w = hours(WindowAgg::Avg, "Asia/Kolkata");
        assert_eq!(see(&mut w, "2026-12-01T10:40:00+05:30", 10.0), NONE);
        assert_eq!(see(&mut w, "2026-12-01T10:59:59+05:30", 20.0), NONE);
        assert_eq!(v(see(&mut w, "2026-12-01T11:00:00+05:30", 99.0)), 15.0);
        assert_eq!(v(see(&mut w, "2026-12-01T11:59:59+05:30", 1.0)), 15.0, "held until the next hour is over");
        assert_eq!(v(see(&mut w, "2026-12-01T12:00:01+05:30", 0.0)), 50.0);
        // nobody looked for two hours: the last hour that ended has no sample
        assert_eq!(see(&mut w, "2026-12-01T15:10:00+05:30", 7.0), NONE);
        assert_eq!(v(see(&mut w, "2026-12-01T16:00:00+05:30", 0.0)), 7.0);
    }

    #[test]
    fn the_two_hours_with_the_same_name_are_counted_apart_when_the_clocks_go_back() {
        let mut w = hours(WindowAgg::Count, "Europe/Berlin");
        let mut out = Vec::new();
        // a sample every 20 minutes from 01:00 summer time on
        for i in 0..13 {
            let t = at("2026-10-25T01:00:00+02:00") + i * 20 * 60_000;
            out.push(w.push_at(t, t, Sample::Good(1.0)));
        }
        assert_eq!((out[2], v(out[3]), v(out[6]), v(out[9]), v(out[12])), (NONE, 3.0, 3.0, 3.0, 3.0));
    }

    #[test]
    fn a_clock_that_is_set_forward_ends_the_window_early_and_makes_nothing_up() {
        let mut w = hours(WindowAgg::Sum, "UTC");
        see(&mut w, "2026-12-01T10:10:00Z", 1.0);
        // ten minutes to eleven becomes five past: one window on
        let t = at("2026-12-01T10:50:00Z");
        assert_eq!(v(w.push_at(t, at("2026-12-01T11:05:00Z"), Sample::Good(2.0))), 1.0);
        // and a jump over whole hours: they are empty
        assert_eq!(w.push_at(t + 1000, at("2026-12-01T18:05:00Z"), Sample::Good(4.0)), NONE);
    }

    #[test]
    fn a_clock_that_is_set_back_a_little_reopens_no_window_and_one_set_back_far_starts_over() {
        let mut w = hours(WindowAgg::Sum, "UTC");
        see(&mut w, "2026-12-01T10:59:59Z", 1.0);
        assert_eq!(v(see(&mut w, "2026-12-01T11:00:00Z", 2.0)), 1.0);
        // back over the hour: 10 o'clock is over, the sample counts for the window that is open
        assert_eq!(v(see(&mut w, "2026-12-01T10:59:58Z", 4.0)), 1.0);
        assert_eq!(v(see(&mut w, "2026-12-01T11:59:59Z", 8.0)), 1.0);
        assert_eq!(v(see(&mut w, "2026-12-01T12:00:00Z", 0.0)), 2.0 + 4.0 + 8.0);
        // the clock was a year ahead: waiting for it would hold the value for a year
        assert_eq!(see(&mut w, "2025-12-01T09:10:00Z", 5.0), NONE);
        assert_eq!(v(see(&mut w, "2025-12-01T10:00:00Z", 0.0)), 5.0);
    }

    #[test]
    fn a_rate_on_the_clock_is_measured_with_the_monotonic_clock() {
        let mut w = hours(WindowAgg::Rate, "UTC");
        let t = at("2026-12-01T10:10:00Z");
        w.push_at(t, t, Sample::Good(100.0));
        // a minute later by the monotonic clock, twenty by the one on the wall, which was set
        w.push_at(t + 60_000, t + 20 * 60_000, Sample::Good(130.0));
        assert_eq!(v(w.push_at(t + 61_000, at("2026-12-01T11:00:00Z"), Sample::Good(0.0))), 30.0, "per minute");
    }
}
