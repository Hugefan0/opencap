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
//!   memory is a fixed accumulator.
//! * **Quality.** A sample that is not good is left out. A window with no good sample is bad, with the quality of the
//!   newest sample that was left out, `stale` when there was none.

use std::collections::VecDeque;

use opencap_core::config::derived::{WindowAgg, WindowMode};
use opencap_core::value::Quality;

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
struct Acc {
    n: u64,
    sum: f64,
    min: f64,
    max: f64,
    first: Option<(i64, f64)>,
    last: Option<(i64, f64)>,
    /// The quality of the newest sample that was left out.
    last_bad: Option<Quality>,
}

impl Acc {
    const EMPTY: Acc =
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

/// The state of one window tag.
#[derive(Debug, Clone)]
pub struct Window {
    agg: WindowAgg,
    mode: WindowMode,
    span_ms: i64,
    per_s: f64,
    /// Sliding: the good samples `(monotonic ms, value)`, oldest first.
    ring: VecDeque<(i64, f64)>,
    ring_cap: usize,
    /// Sliding: the quality of the newest sample left out since the last good one, for an empty window.
    ring_bad: Option<Quality>,
    /// Tumbling: where the current window began, what it holds so far, and the last one that ended.
    start: Option<i64>,
    acc: Acc,
    ended: Option<WinOut>,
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
            ring: VecDeque::new(),
            ring_cap: expected * 2 + 16,
            ring_bad: None,
            start: None,
            acc: Acc::EMPTY,
            ended: None,
            dropped: 0,
        }
    }

    /// How many samples the sliding ring holds now (for the tests and the state route).
    pub fn held(&self) -> usize {
        self.ring.len()
    }

    /// The window after the sample `s` taken at monotonic time `now_ms`.
    pub fn push(&mut self, now_ms: i64, s: Sample) -> WinOut {
        match self.mode {
            WindowMode::Sliding => self.push_sliding(now_ms, s),
            WindowMode::Tumbling => self.push_tumbling(now_ms, s),
        }
    }

    fn push_sliding(&mut self, now: i64, s: Sample) -> WinOut {
        // a sample exactly `span` old has left the window
        while self.ring.front().is_some_and(|(t, _)| *t <= now - self.span_ms) {
            self.ring.pop_front();
        }
        match s {
            Sample::Good(v) => {
                if self.ring.len() >= self.ring_cap {
                    self.ring.pop_front();
                    self.dropped += 1;
                }
                self.ring.push_back((now, v));
                self.ring_bad = None;
            }
            Sample::Bad(q) => self.ring_bad = Some(q),
        }
        let mut acc = Acc { last_bad: self.ring_bad, ..Acc::EMPTY };
        for (t, v) in &self.ring {
            acc.add(*t, *v);
        }
        acc.result(self.agg, self.per_s)
    }

    fn push_tumbling(&mut self, now: i64, s: Sample) -> WinOut {
        let start = *self.start.get_or_insert(now);
        if now >= start + self.span_ms {
            // the window that was filling has ended; a stall of more than one window leaves empty ones in between
            let k = (now - start) / self.span_ms;
            self.ended = Some(if k == 1 { self.acc.result(self.agg, self.per_s) } else { WinOut::Bad(Quality::Stale) });
            self.acc = Acc::EMPTY;
            self.start = Some(start + k * self.span_ms);
        }
        match s {
            Sample::Good(v) => self.acc.add(now, v),
            Sample::Bad(q) => self.acc.leave_out(q),
        }
        self.ended.unwrap_or(WinOut::Bad(Quality::Stale))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
