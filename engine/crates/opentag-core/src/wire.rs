//! The wire of a channel: the lock that lets one request out at a time (D-015), and the idle time the configuration asks for
//! between two requests (CH-05, DEV-17, D-766).
//!
//! Whoever holds the wire waits out the idle time while holding it, so a pause for a slow device also holds up the other
//! devices of the channel, and nothing can get between the pause and the request. Closing a connection is not a request:
//! it neither waits nor counts.
//!
//! A channel of a `serialization_group` also waits for its turn on the medium of the group (`crate::turn`, D-768), after the idle
//! time, so that the others can use it meanwhile.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use tokio::sync::{watch, Mutex, MutexGuard};

use crate::turn::{Member, Soon, Turn, TurnStatus};
use crate::value::mono;

/// What went over the wire until now, on the scale of [`mono`].
#[derive(Debug, Default)]
struct Line {
    /// The device of the last request.
    last: Option<String>,
    /// When the last request ended, whatever its device.
    ended: f64,
    /// When the last request to each device ended.
    device_ended: HashMap<String, f64>,
}

impl Line {
    /// Seconds the wire stays idle before a request to `device` at `now`: `gap` after a request to another device, `pause`
    /// after the last request to this one, whichever is over later.
    fn idle_for(&self, device: &str, gap: f64, pause: f64, now: f64) -> f64 {
        let other = self.last.as_deref().is_some_and(|last| last != device);
        let gap_over = if other { self.ended + gap } else { now };
        let pause_over = self.device_ended.get(device).map_or(now, |ended| ended + pause);
        (gap_over.max(pause_over) - now).max(0.0)
    }

    fn sent(&mut self, device: &str, now: f64) {
        self.last = Some(device.to_string());
        self.ended = now;
        self.device_ended.insert(device.to_string(), now);
    }
}

pub(crate) struct Wire {
    line: Mutex<Line>,
    /// `Channel.inter_device_delay_ms` in seconds.
    gap: f64,
    /// The channel's place in its `serialization_group`.
    turns: Option<Member>,
    /// The worker is stopping (`request_until_stop`).
    stopping: watch::Sender<bool>,
    /// Requests on the wire now (0 or 1) and the most at once since start (system tags `_PendingReads`, `_MaxPendingReads`).
    in_flight: AtomicU32,
    max_in_flight: AtomicU32,
}

/// Held while a request is on the wire.
pub(crate) struct OnWire<'a> {
    /// First, so that it ends before the line is free: a channel has one request in its group at a time.
    _turn: Option<Turn<'a>>,
    line: MutexGuard<'a, Line>,
    wire: &'a Wire,
    /// `None` for a close, which is no request.
    device: Option<&'a str>,
}

impl OnWire<'_> {
    /// Give the wire back without having sent anything.
    pub fn unused(mut self) {
        self.device = None;
    }
}

impl Drop for OnWire<'_> {
    fn drop(&mut self) {
        if let Some(device) = self.device {
            self.line.sent(device, mono());
        }
        self.wire.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Wire {
    pub fn new(inter_device_delay_ms: i64, turns: Option<Member>) -> Self {
        Self {
            line: Mutex::default(),
            gap: inter_device_delay_ms.max(0) as f64 / 1000.0,
            turns,
            stopping: watch::Sender::new(false),
            in_flight: AtomicU32::new(0),
            max_in_flight: AtomicU32::new(0),
        }
    }

    fn hold<'a>(&'a self, line: MutexGuard<'a, Line>, turn: Option<Turn<'a>>, device: Option<&'a str>) -> OnWire<'a> {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        OnWire { _turn: turn, line, wire: self, device }
    }

    /// The wire for one request to `device`, after the idle time due before it; `pause` is the device's
    /// `inter_request_delay_ms` in seconds.
    pub async fn request<'a>(&'a self, device: &'a str, pause: f64) -> OnWire<'a> {
        self.after_idle(device, pause, std::future::pending()).await
    }

    /// [`request`](Self::request) for a caller that looks once more before it sends (a write, D-753): it stops waiting when
    /// the worker stops, and is refused then.
    #[cfg(feature = "writes")]
    pub async fn request_until_stop<'a>(&'a self, device: &'a str, pause: f64) -> OnWire<'a> {
        let mut stopping = self.stopping.subscribe();
        let stopped = async move {
            let _ = stopping.wait_for(|s| *s).await;
        };
        self.after_idle(device, pause, stopped).await
    }

    async fn after_idle<'a>(&'a self, device: &'a str, pause: f64, enough: impl Future<Output = ()>) -> OnWire<'a> {
        // the turn of the channel is kept for a request that waits only for the one before it
        let _more = self.more();
        let line = self.line.lock().await;
        let idle = line.idle_for(device, self.gap, pause, mono());
        let ready = async {
            if idle > 0.0 {
                if let Some(turns) = &self.turns {
                    turns.pass();
                }
                tokio::time::sleep(Duration::from_secs_f64(idle)).await;
            }
            match &self.turns {
                Some(turns) => Some(turns.take().await),
                None => None,
            }
        };
        let turn = tokio::select! {
            biased;
            turn = ready => turn,
            _ = enough => None,
        };
        self.hold(line, turn, Some(device))
    }

    /// While it lives, another request of this channel comes in a moment.
    pub fn more(&self) -> Option<Soon<'_>> {
        self.turns.as_ref().map(Member::more)
    }

    /// While it lives, somebody waits for this channel.
    pub fn urgent(&self) -> Option<Soon<'_>> {
        self.turns.as_ref().map(Member::urgent)
    }

    pub fn turns(&self) -> Option<TurnStatus> {
        self.turns.as_ref().map(Member::status)
    }

    /// The wire for closing a connection. Some protocols say goodbye, so a grouped channel waits for its turn, but not longer than
    /// `limit`, and not when it is stopping: a connection must come to its end.
    pub async fn close(&self, limit: Duration) -> OnWire<'_> {
        let line = self.line.lock().await;
        let turn = match &self.turns {
            Some(turns) if !*self.stopping.borrow() => tokio::time::timeout(limit, turns.take()).await.ok(),
            _ => None,
        };
        self.hold(line, turn, None)
    }

    /// End the waits of `request_until_stop`, now and from now on.
    pub fn stop(&self) {
        self.stopping.send_replace(true);
    }

    pub fn in_flight(&self) -> (u32, u32) {
        (self.in_flight.load(Ordering::SeqCst), self.max_in_flight.load(Ordering::SeqCst))
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;

    use super::*;

    #[test]
    fn the_wire_is_idle_between_two_devices_and_after_a_devices_own_request() {
        let mut line = Line::default();
        assert_eq!(line.idle_for("A", 2.0, 5.0, 100.0), 0.0, "nothing was sent yet");
        line.sent("A", 100.0);
        assert_eq!(line.idle_for("B", 2.0, 0.0, 100.5), 1.5, "another device: the gap");
        assert_eq!(line.idle_for("A", 2.0, 0.0, 100.5), 0.0, "the same device: no gap");
        assert_eq!(line.idle_for("A", 2.0, 5.0, 100.5), 4.5, "but its own pause");
        line.sent("B", 102.0);
        assert_eq!(line.idle_for("A", 2.0, 5.0, 102.0), 3.0, "the pause counts from the device's own last request");
        assert_eq!(line.idle_for("A", 4.0, 5.0, 102.0), 4.0, "the later of the two");
        assert_eq!(line.idle_for("A", 2.0, 5.0, 200.0), 0.0, "both are over");
    }

    #[cfg(feature = "writes")]
    #[tokio::test]
    async fn stopping_ends_a_wait_and_a_close_neither_waits_nor_counts() {
        let wire = Wire::new(60_000, None);
        drop(wire.request("A", 0.0).await);
        drop(wire.close(Duration::ZERO).await);
        let waiting = wire.request_until_stop("B", 0.0);
        tokio::pin!(waiting);
        assert!(waiting.as_mut().now_or_never().is_none(), "a close did not end the gap");
        assert_eq!(wire.in_flight().0, 0, "waiting is not on the wire");
        wire.stop();
        let on = waiting.await;
        assert_eq!(wire.in_flight(), (1, 1));
        drop(on);
    }

    #[tokio::test]
    async fn a_request_given_up_while_it_waits_was_not_sent() {
        let wire = Wire::new(60_000, None);
        drop(wire.request("A", 0.0).await);
        {
            let waiting = wire.request("B", 0.0);
            tokio::pin!(waiting);
            assert!(waiting.as_mut().now_or_never().is_none());
        }
        assert_eq!(wire.line.lock().await.last.as_deref(), Some("A"));
    }
}
