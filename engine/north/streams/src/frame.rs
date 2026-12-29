//! The frame a trigger hands to the shape step (RFC 0006 §5.2) and its JSON form, which is what templates, `jq`
//! programs and scripts see. A frame is built from what a trigger fired and the catalog; nothing here reads a device.

use opentag_core::config::streams::QualityFilter;
use opentag_core::time::{Digits, Timestamp};
use opentag_core::value::{Quality, TagValue, Value};
use serde_json::{json, Map, Value as Json};

use crate::catalog::Catalog;
use crate::trigger::Fired;

/// The three qualities a stream sees (`Quality` of the script API). The tag store has five: `stale` with a value is
/// `uncertain` (last usable value), a tag never read and every `bad_*` is `bad` (ADR-0006).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum QualityClass {
    Good,
    Uncertain,
    Bad,
}

impl QualityClass {
    pub fn of(tv: &TagValue) -> QualityClass {
        match tv.quality {
            Quality::Good => QualityClass::Good,
            Quality::Stale if tv.value.is_some() => QualityClass::Uncertain,
            _ => QualityClass::Bad,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            QualityClass::Good => "good",
            QualityClass::Uncertain => "uncertain",
            QualityClass::Bad => "bad",
        }
    }
}

/// A tag value as JSON: 64-bit integers stay exact numbers (the script host hands them to JavaScript as `bigint`),
/// a float that is not finite is `null`.
pub fn value_json(v: &Value) -> Json {
    match v {
        Value::Bool(b) => Json::Bool(*b),
        Value::Int(i) => json!(i),
        Value::UInt(u) => json!(u),
        Value::Float(f) => serde_json::Number::from_f64(*f).map(Json::Number).unwrap_or(Json::Null),
        Value::Str(s) => Json::String(s.clone()),
        Value::List(l) => Json::Array(l.iter().map(value_json).collect()),
    }
}

/// ISO 8601 UTC with milliseconds, as every timestamp of a frame.
pub fn iso(t: Timestamp) -> String {
    t.rfc3339(Digits::Millis)
}

#[derive(Debug, Clone, PartialEq)]
pub struct PrevSample {
    pub value: Json,
    pub quality: &'static str,
    pub ts: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub channel: String,
    pub device: String,
    pub tag: String,
    pub path: String,
    pub dtype: String,
    pub value: Json,
    pub quality: &'static str,
    pub ts: String,
    pub unit: Option<String>,
    pub prev: Option<PrevSample>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub trigger: &'static str,
    pub at: Timestamp,
    pub resync: bool,
    pub stream: String,
    pub samples: Vec<Sample>,
    pub changed: Vec<String>,
}

fn tv_ts(tv: &TagValue, at: Timestamp) -> String {
    iso(tv.source_ts.or(tv.server_ts).unwrap_or(at))
}

fn prev_of(tv: &TagValue, at: Timestamp) -> PrevSample {
    PrevSample {
        value: tv.value.as_ref().map(value_json).unwrap_or(Json::Null),
        quality: QualityClass::of(tv).as_str(),
        ts: tv_ts(tv, at),
    }
}

impl Frame {
    /// The JSON the shapers get (RFC 0006 §5.2): keys in the documented order, `unit` and `prev` only when known.
    pub fn to_json(&self) -> Json {
        let samples: Vec<Json> = self
            .samples
            .iter()
            .map(|s| {
                let mut m = Map::new();
                m.insert("channel".into(), json!(s.channel));
                m.insert("device".into(), json!(s.device));
                m.insert("tag".into(), json!(s.tag));
                m.insert("path".into(), json!(s.path));
                m.insert("dtype".into(), json!(s.dtype));
                m.insert("value".into(), s.value.clone());
                m.insert("quality".into(), json!(s.quality));
                m.insert("ts".into(), json!(s.ts));
                if let Some(u) = &s.unit {
                    m.insert("unit".into(), json!(u));
                }
                if let Some(p) = &s.prev {
                    m.insert("prev".into(), json!({"value": p.value, "quality": p.quality, "ts": p.ts}));
                }
                Json::Object(m)
            })
            .collect();
        json!({"trigger": self.trigger, "at": iso(self.at), "resync": self.resync, "stream": self.stream,
               "samples": samples, "changed": self.changed})
    }
}

/// Make the frame of what a trigger fired. `None` when the quality filter leaves no sample and there is no event
/// (nothing to shape). Tags the catalog does not know are skipped (a reload removed them).
pub fn build(stream: &str, at: Timestamp, fired: &Fired, catalog: &Catalog, filter: QualityFilter) -> Option<Frame> {
    let mut samples = Vec::new();
    let mut changed: Vec<String> = Vec::new();
    for o in &fired.samples {
        let Some(t) = catalog.get(o.tag) else { continue };
        let class = QualityClass::of(&o.cur);
        let keep = match filter {
            QualityFilter::Any => true,
            QualityFilter::Good => class == QualityClass::Good,
            QualityFilter::NotBad => class != QualityClass::Bad,
        };
        if !keep {
            continue;
        }
        let moved = fired.moved.as_ref().is_none_or(|moved| moved.contains(&o.tag));
        if fired.lists_changes && moved && !changed.contains(&t.path) {
            changed.push(t.path.clone());
        }
        samples.push(Sample {
            channel: t.channel.clone(),
            device: t.device.clone(),
            tag: t.tag.clone(),
            path: t.path.clone(),
            dtype: t.dtype.clone(),
            value: o.cur.value.as_ref().map(value_json).unwrap_or(Json::Null),
            quality: class.as_str(),
            ts: tv_ts(&o.cur, at),
            unit: t.unit.clone(),
            prev: o.prev.as_ref().map(|p| prev_of(p, at)),
        });
    }
    if let Some(ev) = &fired.event {
        samples.insert(
            0,
            Sample {
                channel: String::new(),
                device: String::new(),
                tag: ev.name.clone(),
                path: format!("event:{}", ev.name),
                dtype: "event".into(),
                value: ev.fields.clone(),
                quality: "good",
                ts: iso(ev.ts),
                unit: None,
                prev: None,
            },
        );
    }
    if samples.is_empty() {
        return None;
    }
    Some(Frame { trigger: fired.kind, at, resync: fired.resync, stream: stream.to_string(), samples, changed })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::CatalogTag;
    use crate::trigger::{EventObs, Obs};
    use opentag_core::time::Span;

    fn at() -> Timestamp {
        Timestamp::utc(2026, 12, 1, 10, 0, 0).unwrap() + Span::from_millis(250)
    }

    fn catalog() -> Catalog {
        let mut c = Catalog::new();
        c.add(CatalogTag {
            channel: "Plant A".into(),
            device_id: "Plant A/PLC1".into(),
            device: "PLC1".into(),
            tag: "FLOW_1".into(),
            path: "Plant A/PLC1/FLOW_1".into(),
            dtype: "float32".into(),
            unit: Some("m3/h".into()),
            system: false,
            stored: None,
        });
        c
    }

    fn tv(v: Option<Value>, q: Quality, ms: i64) -> TagValue {
        TagValue::new(v, q, Some(Timestamp::from_unix_millis(1_796_119_200_000 + ms).unwrap()))
    }

    #[test]
    fn the_frame_of_the_rfc_example() {
        let fired = Fired {
            kind: "on_change",
            resync: false,
            lists_changes: true,
            moved: None,
            event: None,
            samples: vec![Obs {
                tag: 0,
                cur: tv(Some(Value::Float(12.5)), Quality::Good, 200),
                prev: Some(tv(Some(Value::Float(12.1)), Quality::Good, -800)),
            }],
        };
        let f = build("plant-a-json", at(), &fired, &catalog(), QualityFilter::Any).unwrap();
        let expected = json!({"trigger": "on_change", "at": "2026-12-01T10:00:00.250Z", "resync": false, "stream": "plant-a-json",
          "samples": [{"channel": "Plant A", "device": "PLC1", "tag": "FLOW_1", "path": "Plant A/PLC1/FLOW_1", "dtype": "float32",
            "value": 12.5, "quality": "good", "ts": "2026-12-01T10:00:00.200Z", "unit": "m3/h",
            "prev": {"value": 12.1, "quality": "good", "ts": "2026-12-01T09:59:59.200Z"}}],
          "changed": ["Plant A/PLC1/FLOW_1"]});
        assert_eq!(f.to_json(), expected);
        // key order is the documented one
        let keys: Vec<_> = f.to_json()["samples"][0].as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["channel", "device", "tag", "path", "dtype", "value", "quality", "ts", "unit", "prev"]);
    }

    #[test]
    fn quality_classes() {
        let c = |v: Option<Value>, q| QualityClass::of(&tv(v, q, 0)).as_str();
        assert_eq!(c(Some(Value::Int(1)), Quality::Good), "good");
        assert_eq!(c(Some(Value::Int(1)), Quality::Stale), "uncertain");
        assert_eq!(c(None, Quality::Stale), "bad");
        assert_eq!(c(Some(Value::Int(1)), Quality::BadComm), "bad");
        assert_eq!(c(None, Quality::BadDecode), "bad");
    }

    #[test]
    fn values_as_json() {
        assert_eq!(value_json(&Value::UInt(u64::MAX)), json!(u64::MAX));
        assert_eq!(value_json(&Value::Int(i64::MIN)), json!(i64::MIN));
        assert_eq!(value_json(&Value::Float(f64::NAN)), Json::Null);
        assert_eq!(value_json(&Value::Float(f64::INFINITY)), Json::Null);
        assert_eq!(value_json(&Value::List(vec![Value::Bool(true), Value::Str("x".into())])), json!([true, "x"]));
    }

    #[test]
    fn the_quality_filter_and_never_read_tags() {
        let fired = |q: Quality, v: Option<Value>| Fired {
            kind: "interval",
            resync: false,
            lists_changes: false,
            moved: None,
            event: None,
            samples: vec![Obs { tag: 0, cur: tv(v, q, 0), prev: None }],
        };
        let build_with = |f: QualityFilter, q, v| build("s", at(), &fired(q, v), &catalog(), f);
        assert!(build_with(QualityFilter::Good, Quality::BadComm, Some(Value::Int(1))).is_none());
        assert!(build_with(QualityFilter::NotBad, Quality::BadComm, Some(Value::Int(1))).is_none());
        assert!(build_with(QualityFilter::NotBad, Quality::Stale, Some(Value::Int(1))).is_some());
        assert!(build_with(QualityFilter::Good, Quality::Stale, Some(Value::Int(1))).is_none());
        // any: delivered with its quality; a tag never read has a null value and the frame time
        let f = build_with(QualityFilter::Any, Quality::Stale, None).unwrap();
        let s = &f.to_json()["samples"][0];
        assert_eq!((s["value"].clone(), s["quality"].clone()), (Json::Null, json!("bad")));
        let never = TagValue { value: None, quality: Quality::Stale, source_ts: None, server_ts: None };
        let fired = Fired { samples: vec![Obs { tag: 0, cur: never, prev: None }], ..fired(Quality::Stale, None) };
        let f = build("s", at(), &fired, &catalog(), QualityFilter::Any).unwrap();
        assert_eq!(f.samples[0].ts, "2026-12-01T10:00:00.250Z");
        // interval frames list nothing as changed
        assert!(f.changed.is_empty());
    }

    #[test]
    fn an_event_frame() {
        let fired = Fired {
            kind: "event",
            resync: false,
            lists_changes: false,
            moved: None,
            samples: vec![],
            event: Some(EventObs {
                name: "device_status_changed".into(),
                fields: json!({"device": "Plant A/PLC1", "old": "up", "new": "down"}),
                ts: at(),
            }),
        };
        let f = build("s", at(), &fired, &catalog(), QualityFilter::Good).unwrap();
        let s = &f.to_json()["samples"][0];
        assert_eq!(s["dtype"], "event");
        assert_eq!(s["path"], "event:device_status_changed");
        assert_eq!(s["value"]["new"], "down");
    }

    #[test]
    fn unknown_tags_are_skipped() {
        let fired = Fired {
            kind: "on_change",
            resync: false,
            lists_changes: true,
            moved: None,
            event: None,
            samples: vec![Obs { tag: 99, cur: tv(Some(Value::Int(1)), Quality::Good, 0), prev: None }],
        };
        assert!(build("s", at(), &fired, &catalog(), QualityFilter::Any).is_none());
    }
}
