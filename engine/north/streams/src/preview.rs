//! The dry run behind the editor's preview (RFC 0006 §11, `POST /api/v1/streams/_preview`): a stream spec and,
//! optionally, a sample frame go in; what the stream *would* send comes out, stage by stage, with every error
//! located. Nothing is sent, nothing is stored, no sink is touched: this is the same select, frame and shape code the
//! running stream uses, so a preview that shows a payload is a payload the stream produces.
//!
//! Stages: `spec` (the load rules), `sink` (the node's connections), `select`, `frame`, `shape`, `row` (what a SQL sink
//! gives the database: each parameter of the statement, taken from the message by the code the sender uses). A failing
//! stage stops the ones after it that need its result; the earlier ones are still reported.

use opentag_core::config::streams::{
    ContentType, QualityFilter, ShapeSpec, SinkSpec, StreamSpec, TriggerSpec, STREAM_EVENTS,
};
use opentag_core::time::Timestamp;
use serde_json::{json, Value as Json};

use crate::catalog::{Catalog, CatalogTag, Selector};
use crate::frame::{iso, Frame, QualityClass, Sample};
use crate::shape::{Message, ShapeError, ShapeLimits, Shaper};
use crate::table::{bind, resolved_sink, Own};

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
    /// The node's connections: the name and the type (`mqtt`, `postgres`, ...) of each.
    pub connections: &'a [(String, String)],
    /// A frame the editor supplies (a captured one, or hand-made): used as it is.
    pub supplied_frame: Option<Json>,
    pub live: &'a dyn Fn(&CatalogTag) -> Option<LiveValue>,
    pub now: Timestamp,
    /// The node's `streams.script` limits.
    pub limits: ShapeLimits,
    /// The project directory, where a script `file` is read from (`None`: such a shape cannot be previewed).
    pub project_dir: Option<&'a std::path::Path>,
}

/// How many samples a preview frame holds at most.
pub const MAX_SAMPLES: usize = 200;
/// How much of a payload the answer carries.
pub const MAX_PAYLOAD_SHOWN: usize = 64 * 1024;
/// How much of one value of a row the answer carries, in characters.
const MAX_VALUE_SHOWN: usize = 200;
/// What the key of a message starts with in a preview: the real one ends in the number the outbox gives it.
const PREVIEW_KEY: &str = "preview";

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

/// The row a SQL sink gives the database for one message: `{name, value}` for each parameter, in order; `null` is NULL.
fn row_of(m: &Message, spec: &StreamSpec, at: &str, names: &[String]) -> Result<Json, String> {
    let key = m.key.clone().unwrap_or_else(|| format!("{}:{PREVIEW_KEY}:1", spec.id));
    let values = bind(&m.payload, Own { key: &key, stream: &spec.id, at }, names)?;
    let shown = |v: String| match v.char_indices().nth(MAX_VALUE_SHOWN) {
        Some((i, _)) => format!("{}...", &v[..i]),
        None => v,
    };
    Ok(names.iter().zip(values).map(|(n, v)| json!({"name": n, "value": v.map(shown)})).collect())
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
    let connection_kind = inp.connections.iter().find(|(n, _)| n == connection).map(|(_, k)| k.as_str());
    if let Some(kind) = connection_kind.filter(|k| !spec.sink.accepts(k)) {
        errors.push(error(
            "sink",
            format!(
                "{connection:?} is a {kind} connection, the sink is {}; the load refuses this stream",
                spec.sink.kind()
            ),
        ));
    }
    if connection_kind.is_none() {
        let known = if inp.connections.is_empty() {
            "the node has none".to_string()
        } else {
            let names: Vec<&str> = inp.connections.iter().map(|(n, _)| n.as_str()).collect();
            format!("known: {}", names.join(", "))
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
    for tag in crate::engine::unknown_field_tags(&spec.shape, &ids, inp.catalog) {
        errors.push(error(
            "select",
            format!("no tag {tag:?} among the tags of this stream: its fields would always be empty"),
        ));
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
            // the tags the fields of a snapshot name come first: a long selection is cut, its row is not
            let mut order = ids.clone();
            if let ShapeSpec::Fields { fields, .. } = &spec.shape {
                let named: std::collections::HashSet<&str> = fields.iter().filter_map(|f| f.tag.as_deref()).collect();
                order.sort_by_key(|i| !inp.catalog.get(*i).is_some_and(|t| named.contains(t.path.as_str())));
            }
            // a frame of one device: the first one is shown
            if spec.trigger.per_device() {
                let device_of = |i: &usize| inp.catalog.get(*i).map(|t| t.device_id.as_str());
                let first = order.first().and_then(device_of);
                order.retain(|i| device_of(i) == first);
            }
            for id in order.iter().take(MAX_SAMPLES) {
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
    // what a SQL sink runs: a table's statement is written here as the sender gets it
    let sql = match resolved_sink(spec, connection_kind.unwrap_or_default()) {
        SinkSpec::Sql(sql) => sql.statement.map(|statement| (statement, sql.params)),
        _ => None,
    };
    if let Some(frame) = &frame_json {
        let json_template = matches!(&spec.shape, ShapeSpec::Template { content_type: ContentType::Json, .. });
        let built = match &spec.shape {
            ShapeSpec::Preset { .. } => {
                errors.push(error("shape", "a preset cannot be previewed"));
                None
            }
            shape => match Shaper::build_in(
                shape,
                &spec.sink,
                inp.limits,
                &crate::script_state::ScriptEnv {
                    project_dir: inp.project_dir.map(std::path::Path::to_path_buf),
                    ..Default::default()
                },
                "",
            ) {
                Err(e) => {
                    errors.push(located("shape", &e));
                    None
                }
                Ok(s) => Some(s),
            },
        };
        if let Some(shaper) = built {
            let level = match &spec.shape {
                ShapeSpec::Jq { .. } => "jq",
                ShapeSpec::Fields { .. } => "fields",
                _ => "template",
            };
            let at = frame.get("at").and_then(Json::as_str).map_or_else(|| iso(inp.now), String::from);
            match shaper.shape(frame) {
                Err(e) => errors.push(located("shape", &e)),
                Ok(out) => {
                    warnings.extend(out.warnings.iter().map(|w| format!("{level}: {w}")));
                    warnings.extend(out.misfits.iter().map(|w| format!("{level}: {w}")));
                    skipped = out.messages.is_empty();
                    let mut unfit: Vec<String> = Vec::new();
                    for m in out.messages {
                        let row = sql.as_ref().map(|(_, names)| row_of(&m, spec, &at, names));
                        let bytes = m.payload.len();
                        let shown = &m.payload[..bytes.min(MAX_PAYLOAD_SHOWN)];
                        let (text, enc) = match std::str::from_utf8(shown) {
                            Ok(t) => (t.to_string(), "utf8"),
                            Err(_) => (String::from_utf8_lossy(shown).into_owned(), "lossy"),
                        };
                        let mut shown = json!({"topic": m.topic, "key": m.record_key, "content_type": m.content_type, "bytes": bytes,
                                               "payload": text, "payload_encoding": enc, "truncated": bytes > MAX_PAYLOAD_SHOWN});
                        match row {
                            Some(Ok(row)) => shown["row"] = row,
                            Some(Err(why)) if !unfit.contains(&why) => unfit.push(why),
                            _ => {}
                        }
                        messages.push(shown);
                    }
                    // the database would never see such a message: it becomes a dead letter
                    errors.extend(unfit.iter().map(|why| error("row", format!("{why}; the message would be refused"))));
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

    let mut out = json!({"ok": errors.is_empty(), "stream": spec.id, "select": select, "frame": frame_json,
                         "frame_source": source, "messages": messages, "skipped": skipped, "warnings": warnings,
                         "errors": errors});
    if let Some((statement, _)) = sql {
        out["statement"] = json!(statement);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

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
                stored: None,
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
        let conns = [
            ("historian", "mqtt"),
            ("bus", "kafka"),
            ("nats", "nats"),
            ("pg", "postgres"),
            ("my", "mysql"),
            ("ms", "sqlserver"),
        ]
        .map(|(n, k)| (n.to_string(), k.to_string()));
        let now = Timestamp::utc(2026, 12, 1, 10, 0, 0).unwrap();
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
            project_dir: None,
        })
    }

    #[test]
    fn a_kafka_stream_shows_its_topic_and_the_key_it_would_produce_with() {
        let mut v = good();
        v["sink"] = json!({"type": "kafka", "connection": "bus", "topic": "plant.{{device | slug}}"});
        let out = run(v, None, true);
        assert_eq!(out["ok"], json!(true), "{out}");
        let m = &out["messages"][0];
        assert_eq!((m["topic"].clone(), m["key"].clone()), (json!("plant.plc1"), json!("Plant A/PLC1")));
        let mut v = good();
        v["sink"] = json!({"type": "nats", "connection": "nats", "subject": "plant.{{device | slug}}.data"});
        let out = run(v, None, true);
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["messages"][0]["topic"], json!("plant.plc1.data"));
        assert_eq!(out["messages"][0]["key"], json!(null));
        // a subject that a tag could make a wildcard is an error of the shape stage, with the field named
        let mut v = good();
        v["sink"] = json!({"type": "nats", "connection": "nats", "subject": "plant.{{tag}}"});
        let frame = json!({"trigger": "on_change", "at": "2026-12-01T10:00:00.000Z", "resync": false, "stream": "s1",
            "samples": [{"channel": "Plant A", "device": "PLC1", "tag": "*", "path": "Plant A/PLC1/*", "dtype": "float32",
                         "value": 1.0, "quality": "good", "ts": "2026-12-01T10:00:00.000Z"}], "changed": []});
        let out = run(v, Some(frame), false);
        assert_eq!(out["ok"], json!(false));
        assert!(out["errors"][0]["message"].as_str().unwrap().contains("sink.subject"), "{out}");
    }

    fn to_database(connection: &str, shape: Json, sink: Json) -> Json {
        let mut v = good();
        v["shape"] = shape;
        v["sink"] = sink;
        v["sink"]["type"] = json!("sql");
        v["sink"]["connection"] = json!(connection);
        v
    }

    #[test]
    fn a_table_shows_its_statement_and_the_exact_row_for_each_database() {
        let shape = json!({"kind": "fields", "fields": [
            {"name": "ts", "source": "time"}, {"name": "tag", "source": "tag"},
            {"name": "value", "source": "value", "type": "number", "round": 1}]});
        let sink = json!({"table": "readings", "key_column": "k"});
        for (connection, says) in [("pg", "ON CONFLICT (\"k\")"), ("my", "ON DUPLICATE KEY"), ("ms", "NOT EXISTS")] {
            let out = run(to_database(connection, shape.clone(), sink.clone()), None, true);
            assert_eq!(out["ok"], json!(true), "{out}");
            assert!(out["statement"].as_str().unwrap().contains(says), "{out}");
            assert_eq!(out["messages"].as_array().unwrap().len(), 3, "one row per tag");
            assert_eq!(
                out["messages"][0]["row"],
                json!([{"name": "_uid", "value": "s1:preview:1@2026-12-01T10:00:00.000Z"},
                       {"name": "ts", "value": "2026-12-01T09:59:59.000Z"}, {"name": "tag", "value": "FLOW_1"},
                       {"name": "value", "value": "18.3"}])
            );
        }
        // without live values the row has NULLs, not a mistake
        let out = run(to_database("pg", shape, sink), None, false);
        assert_eq!((out["ok"].clone(), out["messages"][0]["row"][3]["value"].clone()), (json!(true), Json::Null));
    }

    #[test]
    fn a_statement_that_names_a_field_the_message_does_not_have_is_an_error_before_it_is_saved() {
        let shape = json!({"kind": "template", "template": "{\"level\":{{value | json}}}"});
        let stmt =
            |p: &str| json!({"statement": "INSERT INTO t (k, v) VALUES ($1, $2::float8)", "params": ["_key", p]});
        let out = run(to_database("pg", shape.clone(), stmt("level")), None, true);
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["messages"][0]["row"][1], json!({"name": "level", "value": "18.34"}));
        let out = run(to_database("pg", shape.clone(), stmt("levle")), None, true);
        assert_eq!((out["ok"].clone(), out["errors"][0]["stage"].clone()), (json!(false), json!("row")), "{out}");
        assert!(out["errors"][0]["message"].as_str().unwrap().contains("no field \"levle\""), "{out}");
        assert!(out["messages"][0].get("row").is_none() && out["messages"][0]["payload"].is_string());
        // the same when the connection is not there yet, and for a shape that is no JSON object
        let out = run(to_database("nowhere", shape, stmt("levle")), None, true);
        assert_eq!(out["errors"].as_array().unwrap().len(), 2, "{out}");
        let out = run(to_database("pg", json!({"kind": "jq", "program": "[1]"}), stmt("level")), None, true);
        assert!(out["errors"][0]["message"].as_str().unwrap().contains("not a JSON object"), "{out}");
    }

    #[test]
    fn a_connection_of_another_type_is_an_error_of_the_sink() {
        let mut v = good();
        v["sink"]["connection"] = json!("pg");
        let out = run(v, None, true);
        assert_eq!(out["errors"][0]["stage"], "sink");
        assert!(out["errors"][0]["message"].as_str().unwrap().contains("is a postgres connection"), "{out}");
    }

    #[test]
    fn fields_say_what_does_not_fit_and_which_tag_is_not_there() {
        let mut v = good();
        v["select"]["include"] = json!(["Plant A/PLC1/*"]);
        v["trigger"] = json!({"kind": "interval", "every_ms": 1000});
        v["shape"] = json!({"kind": "fields", "rows": "snapshot", "fields": [
            {"name": "run", "source": "value", "tag": "Plant A/PLC1/RUN", "type": "time"},
            {"name": "flow", "source": "value", "tag": "Plant A/PLC1/FLOW_1"}]});
        let out = run(v.clone(), None, true);
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["messages"][0]["payload"], "{\"run\":null,\"flow\":18.34}");
        assert!(out["warnings"][0].as_str().unwrap().starts_with("fields: field \"run\" of Plant A/PLC1/RUN"), "{out}");
        // the pattern takes the name, but there is no such tag
        v["shape"]["fields"][1]["tag"] = json!("Plant A/PLC1/FLOW_9");
        let out = run(v, None, true);
        assert_eq!((out["ok"].clone(), out["errors"][0]["stage"].clone()), (json!(false), json!("select")));
        assert!(out["errors"][0]["message"].as_str().unwrap().contains("FLOW_9"), "{out}");
    }

    #[test]
    fn a_snapshot_shows_its_tags_however_many_the_stream_selects() {
        let mut c = Catalog::new();
        for i in 0..MAX_SAMPLES + 50 {
            c.add(CatalogTag {
                channel: "C".into(),
                device_id: "C/D".into(),
                device: "D".into(),
                tag: format!("T{i}"),
                path: format!("C/D/T{i}"),
                dtype: "int32".into(),
                unit: None,
                system: false,
                stored: None,
            });
        }
        let last = format!("C/D/T{}", MAX_SAMPLES + 49);
        let s = spec(
            json!({"id": "s", "select": {"include": ["C/D/*"]}, "trigger": {"kind": "interval", "every_ms": 1000},
            "shape": {"kind": "fields", "rows": "snapshot", "fields": [{"name": "v", "source": "value", "tag": last}]},
            "sink": {"type": "mqtt", "connection": "b", "topic": "t"}}),
        );
        let live = |_: &CatalogTag| Some(LiveValue { value: json!(7), quality: "good".into(), ts: None });
        let out = preview(&PreviewInput {
            spec: &s,
            catalog: &c,
            connections: &[("b".to_string(), "mqtt".to_string())],
            project_dir: None,
            supplied_frame: None,
            live: &live,
            now: Timestamp::utc(2026, 12, 1, 10, 0, 0).unwrap(),
            limits: ShapeLimits::default(),
        });
        assert_eq!(out["messages"][0]["payload"], "{\"v\":7}", "{}", out["errors"]);
        assert_eq!(out["frame"]["samples"].as_array().unwrap().len(), MAX_SAMPLES);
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
