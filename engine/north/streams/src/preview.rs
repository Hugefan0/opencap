//! The dry run behind the editor's preview (RFC 0006 §11, `POST /api/v1/streams/_preview`): a stream spec and,
//! optionally, a sample frame go in; what the stream *would* send comes out, stage by stage, with every error
//! located. Nothing is sent, nothing is stored, no sink is touched: this is the same select, frame and shape code the
//! running stream uses, so a preview that shows a payload is a payload the stream produces.
//!
//! Stages: `spec` (the load rules), `sink` (the node's connections), `select`, `frame`, `shape`. A failing stage
//! stops the ones after it that need its result; the earlier ones are still reported.

use chrono::{DateTime, Utc};
use opencap_core::config::streams::{ContentType, QualityFilter, ShapeSpec, StreamSpec, TriggerSpec, STREAM_EVENTS};
use serde_json::{json, Value as Json};

use crate::catalog::{Catalog, CatalogTag, Selector};
use crate::frame::{iso, Frame, QualityClass, Sample};
use crate::shape::{ShapeError, ShapeLimits, Shaper};

/// The current reading of a tag as the engine's API shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveValue {
    pub value: Json,
    /// `good`, `stale`, `bad_comm`, `bad_config`, `bad_decode`.
    pub quality: String,
    pub ts: Option<String>,
}

pub struct PreviewInput<'a> {
    pub spec: &'a StreamSpec,
    pub catalog: &'a Catalog,
    /// The names of the node's MQTT connections.
    pub connections: &'a [String],
    /// A frame the editor supplies (a captured one, or hand-made): used as it is.
    pub supplied_frame: Option<Json>,
    pub live: &'a dyn Fn(&CatalogTag) -> Option<LiveValue>,
    pub now: DateTime<Utc>,
    /// The node's `streams.script` limits.
    pub limits: ShapeLimits,
}

/// How many samples a preview frame holds at most.
pub const MAX_SAMPLES: usize = 200;
/// How much of a payload the answer carries.
pub const MAX_PAYLOAD_SHOWN: usize = 64 * 1024;

fn error(stage: &str, message: impl Into<String>) -> Json {
    json!({"stage": stage, "message": message.into()})
}

/// `template: line 2, column 5: msg` -> the error object with `line` and `col`.
fn located(stage: &str, e: &ShapeError) -> Json {
    let text = e.to_string();
    let mut out = error(stage, text.clone());
    if let Some(i) = text.find("line ") {
        let rest = &text[i + 5..];
        let line: Option<u64> = rest.split(',').next().and_then(|n| n.trim().parse().ok());
        let col: Option<u64> =
            rest.split("column ").nth(1).and_then(|c| c.split(':').next()).and_then(|n| n.trim().parse().ok());
        if let (Some(l), Some(c)) = (line, col) {
            out["line"] = json!(l);
            out["col"] = json!(c);
            // the message without the place, which is in the fields
            if let Some(m) = text.split_once(": line ").and_then(|(_, r)| r.split_once(": ")).map(|x| x.1.to_string()) {
                out["message"] = json!(m);
                out["where"] = json!(text.split(": line ").next().unwrap_or(""));
            }
        }
    }
    out
}

fn first_kind(t: &TriggerSpec) -> &'static str {
    match t {
        TriggerSpec::OnChange { .. } => "on_change",
        TriggerSpec::Interval { .. } => "interval",
        TriggerSpec::QualityChange { .. } => "quality_change",
        TriggerSpec::Event { .. } => "event",
        TriggerSpec::Batch { .. } => "batch",
        TriggerSpec::AnyOf { triggers } => triggers.first().map_or("interval", first_kind),
    }
}

fn first_event(t: &TriggerSpec) -> Option<(&str, bool)> {
    match t {
        TriggerSpec::Event { events, include_values } => {
            Some((events.first().map_or(STREAM_EVENTS[0], String::as_str), *include_values))
        }
        TriggerSpec::AnyOf { triggers } => triggers.iter().find_map(first_event),
        _ => None,
    }
}

fn class_of(l: &LiveValue) -> QualityClass {
    match l.quality.as_str() {
        "good" => QualityClass::Good,
        "stale" if !l.value.is_null() => QualityClass::Uncertain,
        _ => QualityClass::Bad,
    }
}

/// Run the preview. The answer is always JSON; `ok` is false when any stage reported an error.
pub fn preview(inp: &PreviewInput) -> Json {
    let spec = inp.spec;
    let mut errors: Vec<Json> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    // spec: the same rules the load applies
    if let Err(e) = spec.validate("streams[0]") {
        return json!({"ok": false, "stream": spec.id, "errors": [error("spec", e)], "warnings": warnings,
                      "select": null, "frame": null, "messages": []});
    }
    let connection = spec.sink.connection();
    if !inp.connections.iter().any(|c| c == connection) {
        let known = if inp.connections.is_empty() {
            "the node has none".to_string()
        } else {
            format!("known: {}", inp.connections.join(", "))
        };
        errors.push(error(
            "sink",
            format!("no connection named {connection:?} in node.yaml ({known}); the load refuses this stream"),
        ));
    }

    // select
    let selector = match Selector::new(&spec.select) {
        Ok(s) => s,
        Err(e) => {
            errors.push(error("select", e));
            return json!({"ok": false, "stream": spec.id, "errors": errors, "warnings": warnings, "select": null, "frame": null, "messages": []});
        }
    };
    let ids = selector.resolve(inp.catalog);
    if ids.is_empty() && selector.events().is_empty() {
        warnings.push("the selection matches no tag (a stream with an empty selection loads and sends nothing)".into());
    }
    let paths: Vec<&str> = ids.iter().filter_map(|i| inp.catalog.get(*i)).map(|t| t.path.as_str()).collect();
    let select = json!({"matched": ids.len(), "paths": paths.iter().take(MAX_SAMPLES).collect::<Vec<_>>(),
                        "truncated": paths.len() > MAX_SAMPLES, "events": selector.events()});

    // frame
    let (frame_json, source): (Option<Json>, &str) = match &inp.supplied_frame {
        Some(f) => {
            if f.get("samples").and_then(Json::as_array).is_none() {
                errors.push(error("frame", "the supplied frame needs a \"samples\" array"));
                (None, "supplied")
            } else {
                (Some(f.clone()), "supplied")
            }
        }
        None => {
            let mut any_live = false;
            let mut samples: Vec<Sample> = Vec::new();
            for id in ids.iter().take(MAX_SAMPLES) {
                let Some(t) = inp.catalog.get(*id) else { continue };
                let live = (inp.live)(t);
                any_live |= live.is_some();
                let (value, quality, ts) = match &live {
                    Some(l) => (l.value.clone(), class_of(l), l.ts.clone().unwrap_or_else(|| iso(inp.now))),
                    None => (Json::Null, QualityClass::Bad, iso(inp.now)),
                };
                let keep = match selector.quality() {
                    QualityFilter::Any => true,
                    QualityFilter::Good => quality == QualityClass::Good,
                    QualityFilter::NotBad => quality != QualityClass::Bad,
                };
                if keep {
                    samples.push(Sample {
                        channel: t.channel.clone(),
                        device: t.device.clone(),
                        tag: t.tag.clone(),
                        path: t.path.clone(),
                        dtype: t.dtype.clone(),
                        value,
                        quality: quality.as_str(),
                        ts,
                        unit: t.unit.clone(),
                        prev: None,
                    });
                }
            }
            let kind = first_kind(&spec.trigger);
            if let Some((name, include_values)) = first_event(&spec.trigger) {
                if !include_values {
                    samples.clear();
                }
                let device = samples.first().map(|s| format!("{}/{}", s.channel, s.device)).unwrap_or_default();
                samples.insert(
                    0,
                    Sample {
                        channel: String::new(),
                        device: String::new(),
                        tag: name.to_string(),
                        path: format!("event:{name}"),
                        dtype: "event".into(),
                        value: json!({"device": device, "old": "up", "new": "down"}),
                        quality: "good",
                        ts: iso(inp.now),
                        unit: None,
                        prev: None,
                    },
                );
            }
            let lists_changes = matches!(kind, "on_change" | "quality_change" | "batch");
            let changed = if lists_changes { samples.iter().map(|s| s.path.clone()).collect() } else { Vec::new() };
            if samples.is_empty() {
                warnings
                    .push("no sample to show: the selection is empty or the quality filter removed every tag".into());
            }
            if !any_live && !ids.is_empty() {
                warnings.push("no live value (the node does not poll these tags yet, or this is a synthetic preview): values are null and quality bad; supply a frame to preview with real values".into());
            }
            let f = Frame { trigger: kind, at: inp.now, resync: false, stream: spec.id.clone(), samples, changed };
            (Some(f.to_json()), if any_live { "live" } else { "synthetic" })
        }
    };

    // shape
    let mut messages: Vec<Json> = Vec::new();
    let mut skipped = false;
    if let Some(frame) = &frame_json {
        let json_template = matches!(&spec.shape, ShapeSpec::Template { content_type: ContentType::Json, .. });
        let built = match &spec.shape {
            ShapeSpec::Preset { .. } => {
                errors.push(error("shape", "a preset cannot be previewed"));
                None
            }
            shape => match Shaper::build(shape, &spec.sink, inp.limits) {
                Err(e) => {
                    errors.push(located("shape", &e));
                    None
                }
                Ok(s) => Some(s),
            },
        };
        if let Some(shaper) = built {
            let level = if shaper.is_jq() { "jq" } else { "template" };
            match shaper.shape(frame) {
                Err(e) => errors.push(located("shape", &e)),
                Ok(out) => {
                    warnings.extend(out.warnings.iter().map(|w| format!("{level}: {w}")));
                    skipped = out.messages.is_empty();
                    for m in out.messages {
                        let bytes = m.payload.len();
                        let shown = &m.payload[..bytes.min(MAX_PAYLOAD_SHOWN)];
                        let (text, enc) = match std::str::from_utf8(shown) {
                            Ok(t) => (t.to_string(), "utf8"),
                            Err(_) => (String::from_utf8_lossy(shown).into_owned(), "lossy"),
                        };
                        messages.push(json!({"topic": m.topic, "key": m.record_key, "content_type": m.content_type, "bytes": bytes,
                                             "payload": text, "payload_encoding": enc, "truncated": bytes > MAX_PAYLOAD_SHOWN}));
                    }
                    if json_template {
                        if let Some(m) = messages.first() {
                            if serde_json::from_str::<Json>(m["payload"].as_str().unwrap_or("")).is_err()
                                && !m["truncated"].as_bool().unwrap_or(false)
                            {
                                warnings.push("the payload is not valid JSON although the content type is json".into());
                            }
                        }
                    }
                }
            }
        }
    }

    json!({"ok": errors.is_empty(), "stream": spec.id, "select": select, "frame": frame_json, "frame_source": source,
           "messages": messages, "skipped": skipped, "warnings": warnings, "errors": errors})
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn catalog() -> Catalog {
        let mut c = Catalog::new();
        for (tag, dtype, unit) in
            [("FLOW_1", "float32", Some("m3/h")), ("FLOW_2", "float32", None), ("RUN", "bool", None)]
        {
            c.add(CatalogTag {
                channel: "Plant A".into(),
                device_id: "Plant A/PLC1".into(),
                device: "PLC1".into(),
                tag: tag.into(),
                path: format!("Plant A/PLC1/{tag}"),
                dtype: dtype.into(),
                unit: unit.map(String::from),
                system: false,
            });
        }
        c
    }

    fn spec(v: Json) -> StreamSpec {
        serde_json::from_value(v).unwrap()
    }

    fn good() -> Json {
        json!({"id": "s1", "select": {"include": ["Plant A/**"]}, "trigger": {"kind": "on_change"},
               "shape": {"kind": "template", "content_type": "json",
                         "template": "{\"site\":\"{{channel}}\",\"data\":{ {{#each samples}}\"{{tag | slug}}\":{{value | round 1 | json}}{{#unless @last}},{{/unless}}{{/each}} }}"},
               "sink": {"type": "mqtt", "connection": "historian", "topic": "plant/{{device | slug}}/data"}})
    }

    fn run(spec_json: Json, frame: Option<Json>, live: bool) -> Json {
        let c = catalog();
        let s = spec(spec_json);
        let conns = vec!["historian".to_string()];
        let now = Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap();
        let lv = |t: &CatalogTag| {
            live.then(|| LiveValue {
                value: if t.dtype == "bool" { json!(true) } else { json!(12.34 + t.tag.len() as f64) },
                quality: "good".into(),
                ts: Some("2026-12-01T09:59:59.000Z".into()),
            })
        };
        preview(&PreviewInput {
            spec: &s,
            catalog: &c,
            connections: &conns,
            supplied_frame: frame,
            live: &lv,
            now,
            limits: ShapeLimits::default(),
        })
    }

    #[test]
    fn a_kafka_stream_shows_its_topic_and_the_key_it_would_produce_with() {
        let mut v = good();
        v["sink"] = json!({"type": "kafka", "connection": "historian", "topic": "plant.{{device | slug}}"});
        let out = run(v, None, true);
        assert_eq!(out["ok"], json!(true), "{out}");
        let m = &out["messages"][0];
        assert_eq!((m["topic"].clone(), m["key"].clone()), (json!("plant.plc1"), json!("Plant A/PLC1")));
        let mut v = good();
        v["sink"] = json!({"type": "nats", "connection": "historian", "subject": "plant.{{device | slug}}.data"});
        let out = run(v, None, true);
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["messages"][0]["topic"], json!("plant.plc1.data"));
        assert_eq!(out["messages"][0]["key"], json!(null));
        // a subject that a tag could make a wildcard is an error of the shape stage, with the field named
        let mut v = good();
        v["sink"] = json!({"type": "nats", "connection": "historian", "subject": "plant.{{tag}}"});
        let frame = json!({"trigger": "on_change", "at": "2026-12-01T10:00:00.000Z", "resync": false, "stream": "s1",
            "samples": [{"channel": "Plant A", "device": "PLC1", "tag": "*", "path": "Plant A/PLC1/*", "dtype": "float32",
                         "value": 1.0, "quality": "good", "ts": "2026-12-01T10:00:00.000Z"}], "changed": []});
        let out = run(v, Some(frame), false);
        assert_eq!(out["ok"], json!(false));
        assert!(out["errors"][0]["message"].as_str().unwrap().contains("sink.subject"), "{out}");
    }

    #[test]
    fn a_good_stream_with_live_values() {
        let out = run(good(), None, true);
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["frame_source"], "live");
        assert_eq!(out["select"]["matched"], 3);
        assert_eq!(out["frame"]["trigger"], "on_change");
        assert_eq!(out["frame"]["samples"].as_array().unwrap().len(), 3);
        assert_eq!(out["frame"]["changed"].as_array().unwrap().len(), 3);
        let m = &out["messages"][0];
        assert_eq!(m["topic"], "plant/plc1/data");
        assert_eq!(m["content_type"], "application/json");
        let payload: Json = serde_json::from_str(m["payload"].as_str().unwrap()).unwrap();
        assert_eq!(payload["site"], "Plant A");
        assert_eq!(payload["data"]["flow_1"], json!(18.3));
        assert_eq!(payload["data"]["run"], json!(true));
        assert!(out["warnings"].as_array().unwrap().is_empty(), "{out}");
    }

    #[test]
    fn without_live_values_the_frame_is_synthetic_and_says_so() {
        let out = run(good(), None, false);
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["frame_source"], "synthetic");
        assert_eq!(out["frame"]["samples"][0]["quality"], "bad");
        assert!(out["warnings"][0].as_str().unwrap().contains("no live value"));
        assert!(out["messages"][0]["payload"].as_str().unwrap().contains("\"flow_1\":null"));
    }

    #[test]
    fn a_supplied_frame_is_used_as_it_is() {
        let frame = json!({"trigger": "on_change", "at": "2026-12-01T10:00:00.250Z", "resync": false, "stream": "s1", "changed": [],
            "samples": [{"channel": "X", "device": "Y", "tag": "Z", "path": "X/Y/Z", "dtype": "float32", "value": 1.26, "quality": "good", "ts": "t"}]});
        let out = run(good(), Some(frame), true);
        assert_eq!((out["frame_source"].clone(), out["select"]["matched"].clone()), (json!("supplied"), json!(3)));
        assert_eq!(out["messages"][0]["payload"], "{\"site\":\"X\",\"data\":{ \"z\":1.3 }}");
        let bad = run(good(), Some(json!({"nope": 1})), true);
        assert_eq!((bad["ok"].clone(), bad["errors"][0]["stage"].clone()), (json!(false), json!("frame")));
    }

    #[test]
    fn errors_are_located_by_stage() {
        // a template mistake: line, column and the stage
        let mut s = good();
        s["shape"]["template"] = json!("ok\n  {{value | nosuch}}");
        let out = run(s, None, true);
        assert_eq!(out["ok"], json!(false));
        let e = &out["errors"][0];
        assert_eq!(
            (e["stage"].clone(), e["line"].clone(), e["col"].clone()),
            (json!("shape"), json!(2), json!(13)),
            "{e}"
        );
        assert!(e["message"].as_str().unwrap().contains("unknown filter"), "{e}");
        assert_eq!(out["frame"]["trigger"], "on_change", "the earlier stages are still reported");
        // a render mistake with a real frame
        let mut s = good();
        s["shape"]["template"] = json!("{{channel | scale 2 0}}");
        assert!(run(s, None, true)["errors"][0]["message"].as_str().unwrap().contains("scale needs a number"));
        // a bad spec stops at the spec
        let mut s = good();
        s["trigger"] = json!({"kind": "interval", "every_ms": 10});
        let out = run(s, None, true);
        assert_eq!(out["errors"][0]["stage"], "spec");
        assert!(out["errors"][0]["message"].as_str().unwrap().contains("below the floor"));
        assert!(out["frame"].is_null());
        // a connection the node does not have: reported, the payload is still shown
        let mut s = good();
        s["sink"]["connection"] = json!("nowhere");
        let out = run(s, None, true);
        assert_eq!(out["errors"][0]["stage"], "sink");
        assert!(out["errors"][0]["message"].as_str().unwrap().contains("known: historian"));
        assert!(!out["messages"].as_array().unwrap().is_empty());
        // a topic a tag name would poison
        let mut s = good();
        s["sink"]["topic"] = json!("plant/{{value}}");
        s["select"]["include"] = json!(["Plant A/PLC1/RUN"]);
        let out = run(s, Some(json!({"samples": [{"channel": "a", "device": "b", "tag": "c", "value": "x/+"}]})), true);
        assert!(out["errors"][0]["message"].as_str().unwrap().contains("sink.topic"), "{out}");
    }

    #[test]
    fn a_jq_shape_previews_like_a_template_and_reports_its_errors_by_line() {
        let mut s = good();
        s["shape"] = json!({"kind": "jq", "program": "{n: (.samples | length), first: .samples[0].tag}"});
        let out = run(s, None, true);
        assert_eq!(out["ok"], json!(true), "{out}");
        let m = &out["messages"][0];
        assert_eq!(m["content_type"], "application/json");
        assert!(m["payload"].as_str().unwrap().starts_with("{\"n\":"), "{m}");
        assert_eq!(m["topic"], "plant/plc1/data");
        // a program that does not compile says where
        let mut s = good();
        s["shape"] = json!({"kind": "jq", "program": "{a: 1}\n| .samples["});
        let out = run(s, None, true);
        assert_eq!(out["errors"][0]["stage"], "shape");
        assert_eq!(
            (out["errors"][0]["line"].clone(), out["errors"][0]["col"].clone().is_number()),
            (json!(2), true),
            "{out}"
        );
        assert!(out["messages"].as_array().unwrap().is_empty());
    }

    #[test]
    fn a_script_shape_previews_and_a_broken_one_reports_its_error() {
        let mut s = good();
        s["shape"] = json!({"kind": "script", "source": "export default (frame) => ({n: frame.samples.length})"});
        let out = run(s, None, true);
        assert_eq!(out["ok"], json!(true), "{out}");
        assert!(out["messages"][0]["payload"].as_str().unwrap().starts_with("{\"n\":"), "{out}");
        assert_eq!(out["messages"][0]["topic"], "plant/plc1/data");
        let mut s = good();
        s["shape"] = json!({"kind": "script", "source": "x"});
        let out = run(s, None, true);
        assert_eq!(out["errors"][0]["stage"], "shape");
        assert!(out["errors"][0]["message"].as_str().unwrap().contains("script"));
        assert!(out["messages"].as_array().unwrap().is_empty());
    }

    #[test]
    fn trigger_kinds_make_their_own_frames() {
        let mut s = good();
        s["trigger"] = json!({"kind": "interval", "every_ms": 1000});
        let out = run(s, None, true);
        assert_eq!((out["frame"]["trigger"].clone(), out["frame"]["changed"].clone()), (json!("interval"), json!([])));
        let mut s = good();
        s["trigger"] = json!({"kind": "event", "events": ["device_status_changed"]});
        s["shape"]["template"] = json!("{{#each samples}}{{tag}} {{value.new}}{{/each}}");
        let out = run(s, None, true);
        assert_eq!(
            out["frame"]["samples"].as_array().unwrap().len(),
            1,
            "an event without include_values has only the event"
        );
        assert_eq!(out["frame"]["samples"][0]["dtype"], "event");
        let mut s = good();
        s["trigger"] =
            json!({"kind": "any_of", "triggers": [{"kind": "interval", "every_ms": 1000}, {"kind": "on_change"}]});
        assert_eq!(run(s, None, true)["frame"]["trigger"], "interval");
    }

    #[test]
    fn quality_filter_and_empty_selection_and_skipping() {
        let mut s = good();
        s["select"]["quality"] = json!("good");
        let out = run(s, None, false);
        assert_eq!(out["frame"]["samples"].as_array().unwrap().len(), 0);
        assert!(out["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap().contains("no sample to show")));
        let mut s = good();
        s["select"]["include"] = json!(["Nowhere/**"]);
        let out = run(s, None, true);
        assert_eq!(out["select"]["matched"], 0);
        assert!(out["warnings"][0].as_str().unwrap().contains("matches no tag"));
        // a template that renders nothing is "skipped"
        let mut s = good();
        s["shape"]["template"] = json!("{{#if quality == \"nope\"}}x{{/if}}");
        let out = run(s, None, true);
        assert_eq!((out["skipped"].clone(), out["messages"].clone()), (json!(true), json!([])));
        assert_eq!(out["ok"], json!(true));
    }

    #[test]
    fn invalid_json_content_is_a_warning() {
        let mut s = good();
        s["shape"]["template"] = json!("{\"a\": {{channel}}}");
        let out = run(s, None, true);
        assert!(
            out["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap().contains("not valid JSON")),
            "{out}"
        );
    }
}
