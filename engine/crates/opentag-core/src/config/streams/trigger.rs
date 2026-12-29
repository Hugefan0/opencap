//! When a stream makes a frame (RFC 0006 §4).

use serde::{Deserialize, Serialize};

use super::range;
use super::select::STREAM_EVENTS;

/// Floor of every trigger period, as `MIN_PERIOD_MS` of the publisher (RFC 0006 §4).
pub const MIN_TRIGGER_MS: i64 = 50;
const MAX_PERIOD_MS: i64 = 7 * 86_400_000;
const MAX_ANY_OF: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Deadband {
    Absolute(f64),
    Percent(f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Per {
    /// A change of one tag gives a frame of that tag.
    #[default]
    Tag,
    /// The changes of one batch (one device write) give one frame with all the samples that changed.
    Stream,
    /// A change of any tag of a device gives a frame with every selected tag of that device; its `changed` lists the
    /// ones that moved (D-814).
    Device,
}

/// What one frame of an `interval` holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FramePer {
    /// Every selected tag.
    #[default]
    Stream,
    /// One frame for each device, with every selected tag of that device.
    Device,
}

impl FramePer {
    fn is_stream(&self) -> bool {
        *self == FramePer::Stream
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Align {
    #[default]
    None,
    /// Fires at `:00`, `:05` … of the wall clock, so streams and nodes line up.
    WallClock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityTo {
    #[default]
    Any,
    Bad,
    Good,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Flush {
    /// One frame per window.
    #[default]
    Window,
    /// One frame when `max_samples` is reached.
    Count,
    /// One frame when the first change arrives, with the window's changes so far.
    First,
}

/// When a frame is produced (RFC 0006 §4). `any_of` combines several; it cannot be nested.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TriggerSpec {
    OnChange {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deadband: Option<Deadband>,
        #[serde(default)]
        per: Per,
        /// A frame of every selected sample at least this often.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        heartbeat_ms: Option<i64>,
    },
    Interval {
        every_ms: i64,
        #[serde(default)]
        align: Align,
        #[serde(default)]
        offset_ms: i64,
        #[serde(default, skip_serializing_if = "FramePer::is_stream")]
        per: FramePer,
    },
    QualityChange {
        #[serde(default)]
        to: QualityTo,
    },
    Event {
        events: Vec<String>,
        /// Also put the selected samples in the frame.
        #[serde(default)]
        include_values: bool,
    },
    Batch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_ms: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_samples: Option<i64>,
        #[serde(default)]
        flush: Flush,
    },
    AnyOf {
        triggers: Vec<TriggerSpec>,
    },
}

impl TriggerSpec {
    /// Does each frame hold the tags of one device?
    pub fn per_device(&self) -> bool {
        matches!(
            self,
            TriggerSpec::OnChange { per: Per::Device, .. } | TriggerSpec::Interval { per: FramePer::Device, .. }
        )
    }

    /// `at` ends in `.trigger`.
    pub(super) fn check(&self, at: &str) -> Result<(), String> {
        self.check_in(at, false)
    }

    fn check_in(&self, path: &str, nested: bool) -> Result<(), String> {
        if nested && self.per_device() {
            return Err(format!("{path}.per: \"device\" cannot be used inside any_of; make it a stream of its own"));
        }
        match self {
            TriggerSpec::OnChange { deadband, heartbeat_ms, .. } => {
                match deadband {
                    Some(Deadband::Absolute(v)) | Some(Deadband::Percent(v)) if !v.is_finite() || *v < 0.0 => {
                        return Err(format!("{path}.deadband: must be a number of at least 0"));
                    }
                    Some(Deadband::Percent(v)) if *v > 100.0 => {
                        return Err(format!("{path}.deadband.percent: must be at most 100"));
                    }
                    _ => {}
                }
                if let Some(h) = heartbeat_ms {
                    check_period(&format!("{path}.heartbeat_ms"), *h)?;
                }
            }
            TriggerSpec::Interval { every_ms, offset_ms, .. } => {
                check_period(&format!("{path}.every_ms"), *every_ms)?;
                if *offset_ms < 0 || *offset_ms >= *every_ms {
                    return Err(format!("{path}.offset_ms: must be at least 0 and less than every_ms"));
                }
            }
            TriggerSpec::QualityChange { .. } => {}
            TriggerSpec::Event { events, .. } => {
                if events.is_empty() {
                    return Err(format!("{path}.events: needs at least one event"));
                }
                for (i, e) in events.iter().enumerate() {
                    if !STREAM_EVENTS.contains(&e.as_str()) {
                        return Err(format!(
                            "{path}.events[{i}]: unknown event {e:?} (known: {})",
                            STREAM_EVENTS.join(", ")
                        ));
                    }
                }
            }
            TriggerSpec::Batch { window_ms, max_samples, flush } => {
                if window_ms.is_none() && max_samples.is_none() {
                    return Err(format!("{path}: a batch needs window_ms, max_samples or both"));
                }
                if let Some(w) = window_ms {
                    check_period(&format!("{path}.window_ms"), *w)?;
                }
                if let Some(m) = max_samples {
                    range(&format!("{path}.max_samples"), *m, 1, 100_000)?;
                }
                if *flush == Flush::Count && max_samples.is_none() {
                    return Err(format!("{path}.flush: \"count\" needs max_samples"));
                }
                if matches!(flush, Flush::Window | Flush::First) && window_ms.is_none() {
                    let name = if *flush == Flush::Window { "window" } else { "first" };
                    return Err(format!("{path}.flush: \"{name}\" needs window_ms"));
                }
            }
            TriggerSpec::AnyOf { triggers } => {
                if nested {
                    return Err(format!("{path}: any_of cannot be nested"));
                }
                if triggers.len() < 2 || triggers.len() > MAX_ANY_OF {
                    return Err(format!("{path}.triggers: needs 2 to {MAX_ANY_OF} triggers (got {})", triggers.len()));
                }
                for (i, t) in triggers.iter().enumerate() {
                    t.check_in(&format!("{path}.triggers[{i}]"), true)?;
                }
            }
        }
        Ok(())
    }
}

fn check_period(path: &str, v: i64) -> Result<(), String> {
    if v < MIN_TRIGGER_MS {
        return Err(format!("{path}: {v} ms is below the floor of {MIN_TRIGGER_MS} ms"));
    }
    if v > MAX_PERIOD_MS {
        return Err(format!("{path}: {v} ms is above 7 days"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::samples::{problem, stream, with};
    use super::TriggerSpec;

    #[test]
    fn triggers() {
        let p = |t: serde_json::Value| problem(with(&["trigger"], t));
        assert!(p(json!({"kind": "interval", "every_ms": 10})).contains("below the floor of 50"));
        assert!(p(json!({"kind": "interval", "every_ms": 1000, "offset_ms": 1000})).contains("offset_ms"));
        assert!(p(json!({"kind": "on_change", "deadband": {"percent": 101}})).contains("at most 100"));
        assert!(p(json!({"kind": "on_change", "deadband": {"absolute": -1}})).contains("at least 0"));
        assert!(p(json!({"kind": "on_change", "heartbeat_ms": 49})).contains("floor"));
        assert!(p(json!({"kind": "event", "events": []})).contains("at least one"));
        assert!(p(json!({"kind": "event", "events": ["nope"]})).contains("unknown event"));
        assert!(p(json!({"kind": "batch"})).contains("window_ms, max_samples or both"));
        assert!(p(json!({"kind": "batch", "max_samples": 10, "flush": "window"})).contains("needs window_ms"));
        assert!(p(json!({"kind": "batch", "window_ms": 100, "flush": "count"})).contains("needs max_samples"));
        assert!(p(json!({"kind": "batch", "max_samples": 5, "flush": "first"})).contains("\"first\" needs window_ms"));
        assert!(p(json!({"kind": "any_of", "triggers": [{"kind": "quality_change"}]})).contains("2 to 8"));
        let nested = json!({"kind": "any_of", "triggers": [{"kind": "quality_change"},
            {"kind": "any_of", "triggers": [{"kind": "quality_change"}, {"kind": "interval", "every_ms": 1000}]}]});
        assert!(p(nested).contains("cannot be nested"));
        assert!(p(json!({"kind": "interval", "every_ms": 1000, "bogus": 1})).contains("unknown field"));
        assert!(p(json!({"kind": "cron"})).contains("unknown variant"));
        assert!(p(json!({"kind": "interval", "every_ms": 1000, "per": "tag"})).contains("unknown variant"));
        let per_device =
            json!({"kind": "any_of", "triggers": [{"kind": "quality_change"}, {"kind": "on_change", "per": "device"}]});
        assert!(p(per_device).contains("cannot be used inside any_of"));
        for ok in [
            json!({"kind": "interval", "every_ms": 5000, "align": "wall_clock", "offset_ms": 1000}),
            json!({"kind": "interval", "every_ms": 5000, "per": "device"}),
            json!({"kind": "on_change", "per": "device", "heartbeat_ms": 60000}),
            json!({"kind": "quality_change", "to": "bad"}),
            json!({"kind": "event", "events": ["device_status_changed"], "include_values": true}),
            json!({"kind": "batch", "window_ms": 1000, "max_samples": 500, "flush": "first"}),
            json!({"kind": "any_of", "triggers": [{"kind": "on_change"}, {"kind": "interval", "every_ms": 60000}]}),
        ] {
            stream(with(&["trigger"], ok.clone())).unwrap().validate("s").unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
    }

    #[test]
    fn an_interval_without_per_is_written_as_it_was() {
        let t: TriggerSpec = serde_json::from_value(json!({"kind": "interval", "every_ms": 1000})).unwrap();
        assert!(!t.per_device());
        assert!(serde_json::to_value(&t).unwrap().get("per").is_none());
        let t: TriggerSpec =
            serde_json::from_value(json!({"kind": "interval", "every_ms": 1000, "per": "device"})).unwrap();
        assert!(t.per_device());
        assert_eq!(serde_json::to_value(&t).unwrap()["per"], json!("device"));
    }
}
