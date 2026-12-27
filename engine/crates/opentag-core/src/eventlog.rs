//! The event log behind `GET /api/v1/events` (G6): the last [`CAPACITY`] log lines the engine
//! wrote, kept in memory in the one log format (`logging.rs`), newest first when read. Only lines
//! that were written reach it (flood control runs before), so the API shows what the log shows.

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

use crate::config::Stations;
use crate::sync::lock;
use serde_json::{json, Map, Value};

/// Lines kept; the oldest are dropped first.
pub const CAPACITY: usize = 5000;
pub const DEFAULT_LIMIT: usize = 100;
pub const MAX_LIMIT: usize = 1000;

/// Severity rank: `debug` 0, `info` 1, `warning` 2, `error` 3.
pub fn rank(level: &str) -> Option<u8> {
    match level {
        "debug" => Some(0),
        "info" => Some(1),
        "warning" | "warn" => Some(2),
        "error" => Some(3),
        _ => None,
    }
}

/// Filters of one read. All optional.
#[derive(Debug, Clone, Default)]
pub struct EventQuery {
    /// ISO-8601 UTC text; events at or after it (compared as text, the format is fixed-width).
    pub since: Option<String>,
    /// The lowest level returned.
    pub severity: Option<String>,
    /// An event-name prefix (`device`, `mqtt`, `device.offline`) or a device id.
    pub source: Option<String>,
    /// Page size, `DEFAULT_LIMIT` when unset, capped at `MAX_LIMIT`.
    pub limit: Option<usize>,
    /// Only the events about a device or a channel of these stations; `None`: all there are.
    pub only: Option<&'static Stations>,
    /// Cursor: only events with `seq` below this (the previous page's `next_before`).
    pub before: Option<u64>,
}

struct Inner {
    next_seq: u64,
    lines: VecDeque<(u64, Map<String, Value>)>,
}

pub struct EventRing {
    inner: Mutex<Inner>,
    capacity: usize,
    /// The lines of the events a stream can trigger on ([`crate::config::streams::STREAM_EVENTS`]), as they are
    /// written: the streams task reads them here, so it needs no hook in the code that logs them.
    feed: tokio::sync::broadcast::Sender<String>,
}

impl EventRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(Inner { next_seq: 1, lines: VecDeque::new() }),
            capacity: capacity.max(1),
            feed: tokio::sync::broadcast::channel(256).0,
        }
    }

    /// Keep one written log line (a JSON object); anything else is ignored.
    pub fn push_line(&self, line: &str) {
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(line) else { return };
        if map.get("event").and_then(Value::as_str).is_some_and(|e| crate::config::streams::STREAM_EVENTS.contains(&e))
        {
            let _ = self.feed.send(line.to_string()); // no receiver: no stream listens
        }
        let mut g = lock(&self.inner);
        let seq = g.next_seq;
        g.next_seq += 1;
        g.lines.push_back((seq, map));
        while g.lines.len() > self.capacity {
            g.lines.pop_front();
        }
    }

    /// The lines of the events streams can trigger on, from now on.
    pub fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.feed.subscribe()
    }

    /// `{"items": [...newest first], "next_before": seq|null}`. Each item is the log line's own
    /// fields plus `seq`, `severity` (= `level`) and `source` (the event's first dotted part).
    pub fn query(&self, q: &EventQuery) -> Value {
        let limit = q.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        let min = q.severity.as_deref().and_then(rank).unwrap_or(0);
        let g = lock(&self.inner);
        let mut items = Vec::new();
        let mut more = false;
        for (seq, m) in g.lines.iter().rev() {
            if q.before.is_some_and(|b| *seq >= b) {
                continue;
            }
            let s = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or("");
            if rank(s("level")).unwrap_or(1) < min {
                continue;
            }
            if let Some(since) = &q.since {
                if s("timestamp") < since.as_str() {
                    // lines are in time order: everything older is older still
                    break;
                }
            }
            if let Some(only) = q.only {
                let about = [s("device"), s("channel")].into_iter().find(|path| !path.is_empty());
                if !about.is_some_and(|path| only.show(path)) {
                    continue;
                }
            }
            if let Some(src) = &q.source {
                let ev = s("event");
                let hit = ev == src
                    || ev.strip_prefix(src.as_str()).is_some_and(|r| r.starts_with('.'))
                    || s("device") == src;
                if !hit {
                    continue;
                }
            }
            if items.len() == limit {
                more = true;
                break;
            }
            let mut item = m.clone();
            item.insert("seq".into(), (*seq).into());
            item.insert("severity".into(), s("level").into());
            item.insert("source".into(), s("event").split('.').next().unwrap_or("").into());
            items.push((*seq, Value::Object(item)));
        }
        let next_before = if more { items.last().map(|(s, _)| json!(s)) } else { None };
        json!({"items": items.into_iter().map(|(_, v)| v).collect::<Vec<_>>(), "next_before": next_before})
    }
}

/// The engine's ring, fed by the log formatter.
pub fn global() -> &'static EventRing {
    static RING: OnceLock<EventRing> = OnceLock::new();
    RING.get_or_init(|| EventRing::new(CAPACITY))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(ts: &str, level: &str, event: &str, device: &str) -> String {
        json!({"timestamp": ts, "level": level, "event": event, "device": device}).to_string()
    }

    fn ring() -> EventRing {
        let r = EventRing::new(10);
        r.push_line(&line("2026-01-01T00:00:01.000000Z", "info", "device.online", "a/1"));
        r.push_line(&line("2026-01-01T00:00:02.000000Z", "warning", "device.offline", "a/2"));
        r.push_line(&line("2026-01-01T00:00:03.000000Z", "error", "mqtt_disconnected", ""));
        r.push_line("not json");
        r
    }

    fn events(v: &Value) -> Vec<&str> {
        v["items"].as_array().unwrap().iter().map(|i| i["event"].as_str().unwrap()).collect()
    }

    #[test]
    fn newest_first_with_severity_source_and_since() {
        let r = ring();
        let all = r.query(&EventQuery::default());
        assert_eq!(events(&all), ["mqtt_disconnected", "device.offline", "device.online"]);
        assert_eq!(all["items"][0]["source"], "mqtt_disconnected");
        assert_eq!(all["items"][1]["source"], "device");
        let warn = r.query(&EventQuery { severity: Some("warning".into()), ..Default::default() });
        assert_eq!(events(&warn), ["mqtt_disconnected", "device.offline"]);
        let dev = r.query(&EventQuery { source: Some("device".into()), ..Default::default() });
        assert_eq!(events(&dev), ["device.offline", "device.online"]);
        let by_dev = r.query(&EventQuery { source: Some("a/1".into()), ..Default::default() });
        assert_eq!(events(&by_dev), ["device.online"]);
        let since = r.query(&EventQuery { since: Some("2026-01-01T00:00:02.000000Z".into()), ..Default::default() });
        assert_eq!(events(&since), ["mqtt_disconnected", "device.offline"]);
    }

    #[test]
    fn whoever_has_access_to_some_stations_hears_of_those() {
        let r = ring();
        r.push_line(&json!({"timestamp": "2026-01-01T00:00:04Z", "event": "channel.x", "channel": "a"}).to_string());
        r.push_line(&line("2026-01-01T00:00:05.000000Z", "info", "device.online", "ab/1"));
        let stations = Stations::from_json(&json!({"a": ["read"]})).unwrap();
        let only = crate::config::Role::at(stations).sees_only();
        let seen = r.query(&EventQuery { only, ..Default::default() });
        // nothing of the node, and nothing of another station
        assert_eq!(events(&seen), ["channel.x", "device.offline", "device.online"]);
        assert_eq!(seen["items"][2]["device"], "a/1");
    }

    #[tokio::test]
    async fn only_the_events_a_stream_can_trigger_on_reach_the_feed() {
        let ring = EventRing::new(10);
        let mut rx = ring.subscribe_events();
        ring.push_line(&line("2026-12-04T10:00:00Z", "info", "device.connected", "A/B"));
        let changed = line("2026-12-04T10:00:01Z", "info", "device_status_changed", "A/B");
        ring.push_line(&changed);
        assert_eq!(rx.recv().await.unwrap(), changed);
        assert!(rx.try_recv().is_err(), "the other line was not sent");
    }

    #[test]
    fn paging_by_cursor_and_the_ring_drops_the_oldest() {
        let r = ring();
        let p1 = r.query(&EventQuery { limit: Some(2), ..Default::default() });
        assert_eq!(events(&p1), ["mqtt_disconnected", "device.offline"]);
        let cur = p1["next_before"].as_u64().unwrap();
        let p2 = r.query(&EventQuery { limit: Some(2), before: Some(cur), ..Default::default() });
        assert_eq!(events(&p2), ["device.online"]);
        assert!(p2["next_before"].is_null());
        for i in 0..20 {
            r.push_line(&line("2026-01-01T00:01:00.000000Z", "info", &format!("e{i}"), ""));
        }
        assert_eq!(
            r.query(&EventQuery { limit: Some(MAX_LIMIT), ..Default::default() })["items"].as_array().unwrap().len(),
            10
        );
    }
}
