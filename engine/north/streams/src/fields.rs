//! The `fields` shape (D-683): named, typed fields instead of a program. A frame in, one message per reading (`per_tag`)
//! or one for the frame (`snapshot`) out, each a JSON object or a CSV line with the fields in their order.
//!
//! What cannot be made into the type of its field is `null` (an empty CSV field), never a guess, and never the end of the
//! row: one text tag among a hundred numbers must not cost the other ninety-nine. It is not silent either: every such value
//! is in [`Shaped::misfits`], which the running stream counts as an error and shows as its last error, and the preview shows.

use std::collections::HashMap;

use opentag_core::config::streams::{ContentType, FieldRows, FieldSource, FieldSpec, FieldType};
use opentag_core::text;
use opentag_core::time::Timestamp;
use serde_json::{json, Map, Number, Value as Json};

use crate::frame::iso;
use crate::shape::{Message, ShapeError, ShapeLimits, Shaped, Target, TargetKind};
use crate::units;

/// How many misfits of one frame are described (all of them are `null`).
const MISFITS_SHOWN: usize = 5;

#[derive(Debug)]
pub struct FieldsShaper {
    rows: FieldRows,
    csv: bool,
    fields: Vec<FieldSpec>,
    target: Option<Target>,
    output_max: usize,
}

/// `null` and what was wrong with the value, for a value that does not fit.
type Cell = Result<Json, String>;

fn shown(v: &Json) -> String {
    let t = v.to_string();
    if t.chars().count() > 40 {
        format!("{}...", t.chars().take(40).collect::<String>())
    } else {
        t
    }
}

fn float(x: f64) -> Option<Json> {
    Number::from_f64(x).map(Json::Number)
}

fn as_f64(v: &Json) -> Option<f64> {
    match v {
        Json::Number(n) => n.as_f64(),
        Json::Bool(b) => Some(f64::from(u8::from(*b))),
        Json::String(s) => s.trim().parse().ok().filter(|x: &f64| x.is_finite()),
        _ => None,
    }
}

fn as_time(v: &Json) -> Option<Timestamp> {
    Timestamp::parse(v.as_str()?.trim()).ok()
}

/// A value as a whole number: a number is rounded to the nearest, 64-bit integers stay exact.
fn as_integer(v: &Json) -> Option<Json> {
    match v {
        Json::Number(n) if n.is_i64() || n.is_u64() => return Some(v.clone()),
        Json::String(s) => {
            let s = s.trim();
            if let Ok(n) = s.parse::<i64>().map(Number::from).or_else(|_| s.parse::<u64>().map(Number::from)) {
                return Some(Json::Number(n));
            }
        }
        _ => {}
    }
    let x = as_f64(v)?.round();
    // the largest whole numbers an f64 can say below the limits of i64
    (x.abs() < 9_223_372_036_854_775_808.0).then(|| json!(x as i64))
}

fn as_boolean(v: &Json) -> Option<Json> {
    match v {
        Json::Bool(_) => Some(v.clone()),
        Json::Number(n) => n.as_f64().map(|x| json!(x != 0.0)),
        Json::String(s) => match s.trim() {
            "1" => Some(json!(true)),
            "0" => Some(json!(false)),
            t if t.eq_ignore_ascii_case("true") => Some(json!(true)),
            t if t.eq_ignore_ascii_case("false") => Some(json!(false)),
            _ => None,
        },
        _ => None,
    }
}

/// `v` as `kind`. `null` stays `null`: no value is not a wrong value.
fn cast(v: &Json, kind: Option<FieldType>) -> Cell {
    let Some(kind) = kind else { return Ok(v.clone()) };
    if v.is_null() {
        return Ok(Json::Null);
    }
    let out = match kind {
        FieldType::Text => Some(match v {
            Json::String(_) => v.clone(),
            other => json!(other.to_string()),
        }),
        FieldType::Number => match v {
            Json::Number(_) => Some(v.clone()),
            other => as_f64(other).and_then(float),
        },
        FieldType::Integer => as_integer(v),
        FieldType::Boolean => as_boolean(v),
        FieldType::Time => as_time(v).map(|t| json!(iso(t))),
    };
    out.ok_or_else(|| {
        let what = match kind {
            FieldType::Number => "a number",
            FieldType::Integer => "a whole number",
            FieldType::Boolean => "true or false",
            FieldType::Time => "a time",
            FieldType::Text => "a text",
        };
        format!("{} is not {what}", shown(v))
    })
}

/// A text that is missing or empty (the channel of an event, a tag without a unit) is no text.
fn name(sample: &Json, key: &str) -> Json {
    match sample.get(key) {
        Some(Json::String(s)) if !s.is_empty() => json!(s),
        _ => Json::Null,
    }
}

/// A time as the field wants it: ISO text, or milliseconds since 1970 for an integer.
fn time(v: &Json, kind: Option<FieldType>) -> Cell {
    match (kind, as_time(v)) {
        (Some(FieldType::Integer), Some(t)) => Ok(json!(t.unix_millis())),
        _ => cast(v, kind),
    }
}

impl FieldsShaper {
    pub fn new(
        rows: FieldRows,
        content_type: ContentType,
        fields: &[FieldSpec],
        kind: TargetKind,
        target: Option<&str>,
        limits: ShapeLimits,
    ) -> Result<FieldsShaper, ShapeError> {
        for (i, f) in fields.iter().enumerate() {
            if let Some(c) = f.convert.as_ref().filter(|c| !units::known_pair(&c.from, &c.to)) {
                return Err(ShapeError::Compile(format!(
                    "field {} ({}): there is no conversion from {:?} to {:?}",
                    i + 1,
                    f.name,
                    c.from,
                    c.to
                )));
            }
        }
        Ok(FieldsShaper {
            rows,
            csv: content_type == ContentType::Csv,
            fields: fields.to_vec(),
            target: target.map(|t| Target::new(kind, t)).transpose()?,
            output_max: limits.output_max_bytes,
        })
    }

    fn cell(f: &FieldSpec, frame: &Json, sample: Option<&Json>) -> Cell {
        let kind = f.effective_type();
        let of = |key: &str| sample.map_or(Json::Null, |s| name(s, key));
        match f.source {
            FieldSource::At => time(&frame["at"], kind),
            FieldSource::Stream => Ok(frame["stream"].clone()),
            FieldSource::Fixed => cast(&json!(f.value.as_deref().unwrap_or_default()), kind),
            FieldSource::Time => time(&of("ts"), kind),
            FieldSource::Quality => Ok(match (of("quality").as_str(), kind) {
                (None, _) => Json::Null,
                (Some(q), Some(FieldType::Integer)) => json!(match q {
                    "good" => 192,
                    "uncertain" => 64,
                    _ => 0,
                }),
                (Some(q), _) => json!(q),
            }),
            FieldSource::Unit => Ok(of("unit")),
            FieldSource::Tag => Ok(of("tag")),
            FieldSource::Path => Ok(of("path")),
            FieldSource::Channel => Ok(of("channel")),
            FieldSource::Device => Ok(of("device")),
            FieldSource::Value => {
                let v = cast(sample.and_then(|s| s.get("value")).unwrap_or(&Json::Null), kind)?;
                // both steps only follow a number (the rules of the shape); an integer that needs neither stays exact
                let Some(mut x) = v.as_f64().filter(|_| f.convert.is_some() || f.round.is_some()) else {
                    return Ok(v);
                };
                if let Some(c) = &f.convert {
                    x = units::convert(x, &c.from, &c.to)?;
                }
                if let Some(d) = f.round.and_then(|r| i32::try_from(r).ok()) {
                    let p = 10f64.powi(d);
                    let r = (x * p).round() / p;
                    // a value too large to scale has no decimals to round
                    x = if r.is_finite() { r } else { x };
                }
                float(x).ok_or_else(|| format!("{} has no finite result", shown(&v)))
            }
        }
    }

    fn row(&self, frame: &Json, find: &dyn Fn(&FieldSpec) -> Option<Json>, out: &mut Shaped) -> Vec<Json> {
        self.fields
            .iter()
            .map(|f| {
                let sample = find(f);
                Self::cell(f, frame, sample.as_ref()).unwrap_or_else(|why| {
                    if out.misfits.len() < MISFITS_SHOWN {
                        let of = sample.as_ref().and_then(|s| s["path"].as_str()).unwrap_or("the frame");
                        out.misfits.push(format!("field {:?} of {of}: {why}, written as null", f.name));
                    }
                    Json::Null
                })
            })
            .collect()
    }

    fn payload(&self, row: Vec<Json>) -> Result<Vec<u8>, ShapeError> {
        let text = if self.csv {
            row.iter().map(csv_field).collect::<Vec<_>>().join(",")
        } else {
            let o: Map<String, Json> = self.fields.iter().map(|f| f.name.clone()).zip(row).collect();
            Json::Object(o).to_string()
        };
        if text.len() > self.output_max {
            return Err(ShapeError::Render(format!(
                "the row has {} bytes, more than the node's output_max_bytes ({})",
                text.len(),
                self.output_max
            )));
        }
        Ok(text.into_bytes())
    }

    fn message(&self, frame: &Json, row: Vec<Json>, key: Option<&Target>, out: &mut Shaped) -> Result<(), ShapeError> {
        let mut render = |t: Option<&Target>| -> Result<Option<String>, ShapeError> {
            let Some(t) = t else { return Ok(None) };
            let (text, warnings) = t.render(frame)?;
            out.warnings.extend(warnings);
            Ok(Some(text))
        };
        let topic = render(self.target.as_ref())?;
        let record_key = render(key)?.filter(|k| !k.is_empty());
        let content_type = Some(if self.csv { "text/csv" } else { "application/json" }.to_string());
        out.messages.push(Message {
            payload: self.payload(row)?,
            topic,
            content_type,
            record_key,
            ..Default::default()
        });
        Ok(())
    }

    /// Shape one frame. `key` is the rule of a Kafka sink's record key: like the topic it is rendered for each row, so a row
    /// is sent under its own device and tag. The number of rows is bounded by the readings of the frame, so the limit on
    /// the messages of a program does not apply (a frame of 5 000 tags is 5 000 rows).
    pub fn shape(&self, frame: &Json, key: Option<&Target>) -> Result<Shaped, ShapeError> {
        let samples: &[Json] = frame["samples"].as_array().map_or(&[], Vec::as_slice);
        let mut out = Shaped::default();
        match self.rows {
            FieldRows::Snapshot => {
                let by_path: HashMap<&str, &Json> =
                    samples.iter().filter_map(|s| Some((s["path"].as_str()?, s))).collect();
                let find = |f: &FieldSpec| f.tag.as_deref().and_then(|t| by_path.get(t)).map(|s| (*s).clone());
                let row = self.row(frame, &find, &mut out);
                self.message(frame, row, key, &mut out)?;
            }
            FieldRows::PerTag => {
                // an event that brings the tags' values is the reason of the rows, not a row; alone it is the row
                let is_event = |s: &&Json| s["dtype"] == json!("event");
                let tags: Vec<&Json> = samples.iter().filter(|s| !is_event(s)).collect();
                let rows = if tags.is_empty() { samples.iter().collect() } else { tags };
                for s in rows {
                    let row = self.row(frame, &|_| Some(s.clone()), &mut out);
                    let one = json!({"trigger": frame["trigger"], "at": frame["at"], "resync": frame["resync"],
                                     "stream": frame["stream"], "samples": [s], "changed": [s["path"]]});
                    self.message(&one, row, key, &mut out)?;
                }
            }
        }
        out.warnings.sort();
        out.warnings.dedup();
        Ok(out)
    }
}

/// One field of a CSV line (RFC 4180): quoted when it holds a comma, a quote or a line break; `null` is empty.
fn csv_field(v: &Json) -> String {
    let text = match v {
        Json::Null => String::new(),
        Json::String(s) => s.clone(),
        other => other.to_string(),
    };
    text::csv_field(&text).into_owned()
}

/// The names of the fields as the first line of a CSV file.
pub fn csv_header(fields: &[FieldSpec]) -> String {
    fields.iter().map(|f| text::csv_field(&f.name)).collect::<Vec<_>>().join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shape::Shaper;
    use opentag_core::config::streams::{ShapeSpec, SinkSpec};

    fn sample(device: &str, tag: &str, value: Json, quality: &str) -> Json {
        json!({"channel": "Plant A", "device": device, "tag": tag, "path": format!("Plant A/{device}/{tag}"),
               "dtype": "float32", "value": value, "quality": quality, "ts": "2026-12-01T10:00:00.200Z", "unit": "degC"})
    }

    fn frame(samples: Json) -> Json {
        json!({"trigger": "interval", "at": "2026-12-01T10:00:00.250Z", "resync": false, "stream": "s1",
               "samples": samples, "changed": []})
    }

    fn mqtt() -> Json {
        json!({"type": "mqtt", "connection": "b", "topic": "p/{{device | slug}}/{{tag | slug}}"})
    }

    fn shape(shape: Json, sink: Json, frame: &Json) -> Result<Shaped, ShapeError> {
        let mut spec = shape;
        spec["kind"] = json!("fields");
        let shape: ShapeSpec = serde_json::from_value(spec).unwrap();
        let sink: SinkSpec = serde_json::from_value(sink).unwrap();
        Shaper::build(&shape, &sink, ShapeLimits::default())?.shape(frame)
    }

    fn texts(s: &Shaped) -> Vec<String> {
        s.messages.iter().map(|m| String::from_utf8(m.payload.clone()).unwrap()).collect()
    }

    /// One `value` field of a type, for one value: what it becomes and whether it was a misfit.
    fn typed(value: Json, field: Json) -> (Json, usize) {
        let mut f = json!({"name": "v", "source": "value"});
        for (k, v) in field.as_object().unwrap() {
            f[k] = v.clone();
        }
        let s = shape(json!({"fields": [f]}), mqtt(), &frame(json!([sample("PLC1", "T", value, "good")]))).unwrap();
        let row: Json = serde_json::from_str(&texts(&s)[0]).unwrap();
        (row["v"].clone(), s.misfits.len())
    }

    #[test]
    fn a_row_per_reading_has_the_fields_in_their_order_and_its_own_topic() {
        let fr = frame(json!([sample("PLC1", "TEMP", json!(20.0), "good"), sample("PLC2", "RUN", json!(true), "bad")]));
        let spec = json!({"fields": [
            {"name": "ts", "source": "time"}, {"name": "made", "source": "at", "type": "integer"},
            {"name": "path", "source": "path"}, {"name": "value", "source": "value"},
            {"name": "q", "source": "quality"}, {"name": "code", "source": "quality", "type": "integer"},
            {"name": "unit", "source": "unit"}, {"name": "ch", "source": "channel"}, {"name": "dev", "source": "device"},
            {"name": "tag", "source": "tag"}, {"name": "id", "source": "stream"},
            {"name": "line", "source": "fixed", "value": "3", "type": "integer"}]});
        let s = shape(spec, mqtt(), &fr).unwrap();
        assert_eq!(
            texts(&s),
            vec![
                r#"{"ts":"2026-12-01T10:00:00.200Z","made":1796119200250,"path":"Plant A/PLC1/TEMP","value":20.0,"q":"good","code":192,"unit":"degC","ch":"Plant A","dev":"PLC1","tag":"TEMP","id":"s1","line":3}"#,
                r#"{"ts":"2026-12-01T10:00:00.200Z","made":1796119200250,"path":"Plant A/PLC2/RUN","value":true,"q":"bad","code":0,"unit":"degC","ch":"Plant A","dev":"PLC2","tag":"RUN","id":"s1","line":3}"#,
            ]
        );
        let topics: Vec<_> = s.messages.iter().map(|m| m.topic.clone().unwrap()).collect();
        assert_eq!(topics, vec!["p/plc1/temp", "p/plc2/run"], "each row goes to the topic of its own tag");
        assert_eq!(s.messages[0].content_type.as_deref(), Some("application/json"));
        assert!(s.misfits.is_empty());
    }

    #[test]
    fn a_kafka_row_is_keyed_by_its_own_device() {
        let fr = frame(json!([sample("PLC1", "A", json!(1), "good"), sample("PLC2", "A", json!(2), "good")]));
        let sink = json!({"type": "kafka", "connection": "k", "topic": "t"});
        let s = shape(json!({"fields": [{"name": "v", "source": "value"}]}), sink, &fr).unwrap();
        let keys: Vec<_> = s.messages.iter().map(|m| m.record_key.clone().unwrap()).collect();
        assert_eq!(keys, vec!["Plant A/PLC1", "Plant A/PLC2"]);
    }

    #[test]
    fn a_snapshot_is_one_row_and_a_tag_that_is_not_in_the_frame_is_null() {
        let fr =
            frame(json!([sample("PLC1", "TEMP", json!(20.04), "good"), sample("PLC1", "RUN", json!(true), "good")]));
        let spec = |ct: &str| {
            json!({"rows": "snapshot", "content_type": ct, "fields": [
                {"name": "at", "source": "at"},
                {"name": "temp", "source": "value", "tag": "Plant A/PLC1/TEMP", "type": "number", "round": 1,
                 "convert": {"from": "degC", "to": "degF"}},
                {"name": "run", "source": "value", "tag": "Plant A/PLC1/RUN", "type": "integer"},
                {"name": "gone", "source": "value", "tag": "Plant A/PLC1/GONE", "type": "number"},
                {"name": "gone_q", "source": "quality", "tag": "Plant A/PLC1/GONE"}]})
        };
        let s = shape(spec("json"), json!({"type": "sql", "connection": "d", "table": "t"}), &fr).unwrap();
        assert_eq!(
            texts(&s),
            vec![r#"{"at":"2026-12-01T10:00:00.250Z","temp":68.1,"run":1,"gone":null,"gone_q":null}"#]
        );
        let s = shape(spec("csv"), json!({"type": "file", "connection": "f", "path": "a.csv"}), &fr).unwrap();
        assert_eq!(texts(&s), vec!["2026-12-01T10:00:00.250Z,68.1,1,,"]);
        assert_eq!((s.messages.len(), s.messages[0].content_type.as_deref()), (1, Some("text/csv")));
    }

    #[test]
    fn a_csv_field_is_quoted_when_it_must_be() {
        let mut one = sample("PLC1", "T", json!("a \"b\", c"), "good");
        one["tag"] = json!("two\nlines");
        let spec = json!({"content_type": "csv", "fields": [{"name": "v", "source": "value"},
            {"name": "t", "source": "tag"}, {"name": "n", "source": "fixed", "value": "plain text"}]});
        let sink = json!({"type": "file", "connection": "f", "path": "a.csv"});
        let s = shape(spec, sink, &frame(json!([one]))).unwrap();
        assert_eq!(texts(&s), vec!["\"a \"\"b\"\", c\",\"two\nlines\",plain text"]);
        let f = |n: &str| serde_json::from_value(json!({"name": n, "source": "tag"})).unwrap();
        assert_eq!(csv_header(&[f("ts"), f("Flow, total"), f("x")]), "ts,\"Flow, total\",x");
    }

    #[test]
    fn a_value_is_made_into_the_type_of_its_field_or_is_null_and_said() {
        let t = |k: &str| json!({"type": k});
        assert_eq!(typed(json!(1.26), t("number")), (json!(1.26), 0));
        assert_eq!(typed(json!(true), t("number")), (json!(1.0), 0));
        assert_eq!(typed(json!(" 2.5 "), t("number")), (json!(2.5), 0));
        assert_eq!(typed(json!("off"), t("number")), (Json::Null, 1));
        assert_eq!(typed(json!("inf"), t("number")), (Json::Null, 1));
        assert_eq!(typed(json!([1, 2]), t("number")), (Json::Null, 1));
        // 64-bit integers stay exact, as a number and as an integer
        let big = json!(9_007_199_254_740_993_i64);
        assert_eq!(typed(big.clone(), t("number")), (big.clone(), 0));
        assert_eq!(typed(big.clone(), t("integer")), (big, 0));
        assert_eq!(typed(json!(u64::MAX), t("integer")), (json!(u64::MAX), 0));
        assert_eq!(typed(json!("18446744073709551615"), t("integer")), (json!(u64::MAX), 0));
        assert_eq!(typed(json!(12.5), t("integer")), (json!(13), 0));
        assert_eq!(typed(json!(-0.4), t("integer")), (json!(0), 0));
        assert_eq!(typed(json!(1e30), t("integer")), (Json::Null, 1));
        assert_eq!(typed(json!(9_223_372_036_854_775_808.0), t("integer")), (Json::Null, 1));
        assert_eq!(typed(json!(0), t("boolean")), (json!(false), 0));
        assert_eq!(typed(json!("TRUE"), t("boolean")), (json!(true), 0));
        assert_eq!(typed(json!("maybe"), t("boolean")), (Json::Null, 1));
        assert_eq!(typed(json!(1.5), t("text")), (json!("1.5"), 0));
        assert_eq!(typed(json!({"a": 1}), t("text")), (json!("{\"a\":1}"), 0));
        assert_eq!(typed(json!("2026-12-01T12:00:00+02:00"), t("time")), (json!("2026-12-01T10:00:00.000Z"), 0));
        assert_eq!(typed(json!("noon"), t("time")), (Json::Null, 1));
        // no value is no error, whatever the type
        for k in ["number", "integer", "boolean", "text", "time"] {
            assert_eq!(typed(Json::Null, t(k)), (Json::Null, 0), "{k}");
        }
        assert_eq!(typed(json!([1, 2]), json!({})), (json!([1, 2]), 0));
    }

    #[test]
    fn conversion_comes_before_rounding() {
        let c = |from: &str, to: &str, round: i64| json!({"type": "number", "round": round, "convert": {"from": from, "to": to}});
        assert_eq!(typed(json!(20.04), c("degC", "degF", 1)), (json!(68.1), 0));
        assert_eq!(typed(json!(1), c("bar", "kPa", 0)), (json!(100.0), 0));
        assert_eq!(typed(json!(2.345), json!({"type": "number", "round": 0})), (json!(2.0), 0));
        assert_eq!(typed(json!(1e300), json!({"type": "number", "round": 15})), (json!(1e300), 0));
        let e = shape(
            json!({"fields": [{"name": "v", "source": "value", "type": "number", "convert": {"from": "bar", "to": "degC"}}]}),
            mqtt(),
            &frame(json!([])),
        )
        .unwrap_err();
        assert!(e.to_string().contains("field 1 (v)"), "{e}");
    }

    #[test]
    fn a_misfit_names_the_field_and_the_tag_and_the_rest_of_the_frame_goes_on() {
        let mut samples = vec![sample("PLC1", "OK", json!(1.0), "good")];
        samples.extend((0..8).map(|i| sample("PLC1", &format!("TXT{i}"), json!("idle"), "good")));
        let spec = json!({"fields": [{"name": "value", "source": "value", "type": "number"}]});
        let s = shape(spec, mqtt(), &frame(json!(samples))).unwrap();
        assert_eq!(s.messages.len(), 9);
        assert_eq!((texts(&s)[0].as_str(), texts(&s)[1].as_str()), ("{\"value\":1.0}", "{\"value\":null}"));
        assert_eq!(s.misfits.len(), MISFITS_SHOWN);
        assert_eq!(s.misfits[0], "field \"value\" of Plant A/PLC1/TXT0: \"idle\" is not a number, written as null");
    }

    #[test]
    fn an_event_is_a_row_only_when_it_comes_alone() {
        let ev = json!({"channel": "", "device": "", "tag": "device_status_changed", "path": "event:device_status_changed",
            "dtype": "event", "value": {"device": "Plant A/PLC1", "new": "down"}, "quality": "good", "ts": "2026-12-01T10:00:00.200Z"});
        let spec = json!({"fields": [{"name": "tag", "source": "tag"}, {"name": "dev", "source": "device"},
                                     {"name": "v", "source": "value", "type": "text"}]});
        let sink = json!({"type": "sql", "connection": "d", "table": "t"});
        let alone = shape(spec.clone(), sink.clone(), &frame(json!([ev]))).unwrap();
        assert_eq!(
            texts(&alone),
            vec![r#"{"tag":"device_status_changed","dev":null,"v":"{\"device\":\"Plant A/PLC1\",\"new\":\"down\"}"}"#]
        );
        let with = shape(spec, sink, &frame(json!([ev, sample("PLC1", "T", json!(1), "good")]))).unwrap();
        assert_eq!(texts(&with), vec![r#"{"tag":"T","dev":"PLC1","v":"1"}"#]);
    }

    #[test]
    fn more_rows_than_a_program_may_make_are_fine_and_one_row_has_the_size_limit() {
        let many: Vec<Json> = (0..2500).map(|i| sample("PLC1", &format!("T{i}"), json!(i), "good")).collect();
        let spec = json!({"fields": [{"name": "v", "source": "value"}]});
        assert_eq!(shape(spec.clone(), mqtt(), &frame(json!(many))).unwrap().messages.len(), 2500);
        let huge = sample("PLC1", "T", json!("x".repeat(2 << 20)), "good");
        let e = shape(spec, mqtt(), &frame(json!([huge]))).unwrap_err();
        assert!(e.to_string().contains("output_max_bytes"), "{e}");
    }

    #[test]
    fn a_tag_that_would_make_a_wildcard_topic_is_refused_as_with_a_template() {
        let sink = json!({"type": "mqtt", "connection": "b", "topic": "p/{{tag}}"});
        let spec = json!({"fields": [{"name": "v", "source": "value"}]});
        let e = shape(spec, sink, &frame(json!([sample("PLC1", "a/#", json!(1), "good")]))).unwrap_err();
        assert!(e.to_string().contains("sink.topic"), "{e}");
    }
}
