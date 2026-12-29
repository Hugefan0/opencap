//! The `fields` shape of an output stream (D-683): a list of named fields instead of a program. Each field says where its
//! value comes from (the tag's value, its time, a fixed text), its type, and an optional unit conversion and rounding. One
//! row is one tag's reading (`per_tag`) or one frame (`snapshot`, whose fields name their tags).
//!
//! It is the shape a database table needs: the names and the types of the fields are the columns, so OpenTag can write the
//! INSERT itself (`sink.table`, D-684). This is the model and its rules; the shaping is in `opentag-streams` (`fields`).

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::select::SelectSpec;
use super::shape::ContentType;
use super::sink::{SinkSpec, SqlSink};
use super::trigger::{FramePer, TriggerSpec};
use crate::config::alarms::split_tag_path;
use crate::config::logger::is_ident;
use crate::config::references::entry_selects;
use crate::time::Timestamp;

/// Fields of one shape. A preview shows at most as many samples, so every tag of a snapshot is in it.
pub const MAX_FIELDS: usize = 200;
/// What a parameter of a SQL sink takes from the message itself, never from a field.
pub const MESSAGE_NAMES: [&str; 4] = ["_key", "_uid", "_stream", "_at"];

/// What one row is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldRows {
    /// One row (one message) for each reading in the frame.
    #[default]
    PerTag,
    /// One row for the frame: each field names the tag it reads.
    Snapshot,
}

/// Where a field's value comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldSource {
    /// The reading's value.
    Value,
    /// When the value was read (the source time of the reading).
    Time,
    /// `good`, `uncertain` or `bad`; as an integer the OPC code 192, 64 or 0.
    Quality,
    /// The tag's unit.
    Unit,
    /// The tag's name.
    Tag,
    /// `Channel/Device/Tag`.
    Path,
    Channel,
    Device,
    /// When the stream made the row (the frame's time).
    At,
    /// The stream's id.
    Stream,
    /// The text in `value`, the same in every row.
    Fixed,
}

impl FieldSource {
    pub fn as_str(self) -> &'static str {
        match self {
            FieldSource::Value => "value",
            FieldSource::Time => "time",
            FieldSource::Quality => "quality",
            FieldSource::Unit => "unit",
            FieldSource::Tag => "tag",
            FieldSource::Path => "path",
            FieldSource::Channel => "channel",
            FieldSource::Device => "device",
            FieldSource::At => "at",
            FieldSource::Stream => "stream",
            FieldSource::Fixed => "fixed",
        }
    }

    /// Does the source need no reading (it is the same whatever the tag)?
    pub fn of_the_row(self) -> bool {
        matches!(self, FieldSource::At | FieldSource::Stream | FieldSource::Fixed)
    }
}

/// The type a field's value is made into. What cannot be made into it is `null`, and counted as an error of the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldType {
    Number,
    Integer,
    Boolean,
    Text,
    /// ISO 8601 in UTC with milliseconds.
    Time,
}

impl FieldType {
    pub fn as_str(self) -> &'static str {
        match self {
            FieldType::Number => "number",
            FieldType::Integer => "integer",
            FieldType::Boolean => "boolean",
            FieldType::Text => "text",
            FieldType::Time => "time",
        }
    }
}

/// A conversion of the fixed unit table (the `unit` filter of a template).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitConvert {
    pub from: String,
    pub to: String,
}

/// One field of a row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldSpec {
    /// The key in the JSON object, and the column of a table.
    pub name: String,
    pub source: FieldSource,
    /// `snapshot` only: the tag `Channel/Device/Tag` the field reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// `fixed` only: the text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Without it a time is `time`, a name is `text`, and a value stays as the tag has it.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<FieldType>,
    /// Applied before `round`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub convert: Option<UnitConvert>,
    /// Decimals to round to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round: Option<i64>,
}

impl FieldSpec {
    /// The type of the field, named or by its source. `None`: a value as the tag has it.
    pub fn effective_type(&self) -> Option<FieldType> {
        self.kind.or(match self.source {
            FieldSource::Value => None,
            FieldSource::Time | FieldSource::At => Some(FieldType::Time),
            _ => Some(FieldType::Text),
        })
    }
}

fn list(types: &[FieldType]) -> String {
    types.iter().map(|t| t.as_str()).collect::<Vec<_>>().join(", ")
}

/// Can the text of a `fixed` field be made into its type?
fn fixed_fits(text: &str, kind: FieldType) -> bool {
    match kind {
        FieldType::Text => true,
        FieldType::Number => text.trim().parse::<f64>().is_ok_and(f64::is_finite),
        FieldType::Integer => text.trim().parse::<i64>().is_ok() || text.trim().parse::<u64>().is_ok(),
        FieldType::Boolean => matches!(text.trim(), "true" | "false" | "1" | "0"),
        FieldType::Time => Timestamp::parse(text.trim()).is_ok(),
    }
}

/// The rules of the shape alone. `path` ends in `.shape`.
pub(super) fn check_fields(
    path: &str,
    rows: FieldRows,
    content_type: ContentType,
    fields: &[FieldSpec],
) -> Result<(), String> {
    if content_type == ContentType::Text {
        return Err(format!("{path}.content_type: fields are written as json or csv"));
    }
    if fields.is_empty() || fields.len() > MAX_FIELDS {
        return Err(format!("{path}.fields: must be 1 to {MAX_FIELDS} fields (got {})", fields.len()));
    }
    let mut seen = HashSet::new();
    for (i, f) in fields.iter().enumerate() {
        let at = format!("{path}.fields[{i}]");
        let name = &f.name;
        if name.is_empty() || name.trim() != name || name.chars().count() > 64 || name.chars().any(char::is_control) {
            return Err(format!(
                "{at}.name: must be 1 to 64 printable characters without a space at either end (got {name:?})"
            ));
        }
        if !seen.insert(name.as_str()) {
            return Err(format!("{at}.name: {name:?} is the name of another field"));
        }
        let src = f.source;
        match (rows, &f.tag) {
            (FieldRows::PerTag, Some(_)) => {
                return Err(format!("{at}.tag: only with rows: snapshot (with per_tag each reading is a row)"));
            }
            (FieldRows::Snapshot, None) if !src.of_the_row() => {
                return Err(format!("{at}.tag: a snapshot needs the tag this field reads (Channel/Device/Tag)"));
            }
            (FieldRows::Snapshot, Some(_)) if src.of_the_row() => {
                return Err(format!("{at}.tag: a field from {} reads no tag", src.as_str()));
            }
            (FieldRows::Snapshot, Some(t)) if split_tag_path(t).is_none() || t.contains(['*', '?']) => {
                return Err(format!("{at}.tag: must be one tag Channel/Device/Tag, not a pattern (got {t:?})"));
            }
            _ => {}
        }
        match (&f.value, src) {
            (None, FieldSource::Fixed) => return Err(format!("{at}.value: a fixed field needs its text")),
            (Some(v), FieldSource::Fixed) if v.len() > 512 || v.contains('\0') => {
                return Err(format!("{at}.value: at most 512 bytes"));
            }
            (Some(v), FieldSource::Fixed) => {
                let kind = f.effective_type().unwrap_or(FieldType::Text);
                if !fixed_fits(v, kind) {
                    return Err(format!("{at}.value: {v:?} is not a {}", kind.as_str()));
                }
            }
            (Some(_), _) => return Err(format!("{at}.value: only with source: fixed")),
            (None, _) => {}
        }
        if let Some(kind) = f.kind {
            use FieldType as T;
            let allowed: &[T] = match src {
                FieldSource::Value | FieldSource::Fixed => &[T::Number, T::Integer, T::Boolean, T::Text, T::Time],
                FieldSource::Time | FieldSource::At => &[T::Time, T::Integer, T::Text],
                FieldSource::Quality => &[T::Text, T::Integer],
                _ => &[T::Text],
            };
            if !allowed.contains(&kind) {
                return Err(format!(
                    "{at}.type: {} cannot be {} (it can be: {})",
                    src.as_str(),
                    kind.as_str(),
                    list(allowed)
                ));
            }
        }
        let is_number = src == FieldSource::Value && f.kind == Some(FieldType::Number);
        if f.convert.is_some() && !is_number {
            return Err(format!("{at}.convert: only for source: value with type: number"));
        }
        if let Some(r) = f.round {
            if !is_number {
                return Err(format!("{at}.round: only for source: value with type: number"));
            }
            if !(0..=15).contains(&r) {
                return Err(format!("{at}.round: must be between 0 and 15 (got {r})"));
            }
        }
    }
    Ok(())
}

/// Does every frame of this trigger hold all the tags the stream selects?
fn whole_selection(t: &TriggerSpec) -> bool {
    match t {
        TriggerSpec::Interval { per, .. } => *per == FramePer::Stream,
        TriggerSpec::Event { include_values, .. } => *include_values,
        TriggerSpec::AnyOf { triggers } => triggers.iter().all(whole_selection),
        TriggerSpec::OnChange { .. } | TriggerSpec::QualityChange { .. } | TriggerSpec::Batch { .. } => false,
    }
}

/// Does the stream select the tag? A system tag that comes with `select.system` is not judged here.
fn selected(select: &SelectSpec, path: &str) -> bool {
    let Some((device, tag)) = split_tag_path(path) else { return false };
    (select.system && tag.starts_with('_'))
        || (select.include.iter().any(|e| entry_selects(e, device, tag))
            && !select.exclude.iter().any(|e| entry_selects(e, device, tag)))
}

/// The rules between a `fields` shape and the rest of its stream. `path` is `streams[i] (id)`.
pub(super) fn check_fields_in_stream(
    path: &str,
    select: &SelectSpec,
    trigger: &TriggerSpec,
    rows: FieldRows,
    content_type: ContentType,
    fields: &[FieldSpec],
    sink: &SinkSpec,
) -> Result<(), String> {
    if rows == FieldRows::Snapshot {
        if !whole_selection(trigger) {
            return Err(format!(
                "{path}.shape.rows: a snapshot needs a trigger that brings every selected tag each time: interval (not per device), or event with include_values (a value change brings only the tags that changed, the others would be empty)"
            ));
        }
        for (i, f) in fields.iter().enumerate() {
            if let Some(t) = f.tag.as_deref().filter(|t| !selected(select, t)) {
                return Err(format!(
                    "{path}.shape.fields[{i}].tag: {t:?} is not one of the tags this stream selects; add it to select.include"
                ));
            }
        }
    }
    let SinkSpec::Sql(SqlSink { table, key_column, .. }) = sink else { return Ok(()) };
    if content_type != ContentType::Json {
        return Err(format!("{path}.shape.content_type: a database takes json fields"));
    }
    for (i, f) in fields.iter().enumerate() {
        let at = format!("{path}.shape.fields[{i}]");
        if !is_ident(&f.name) {
            return Err(format!(
                "{at}.name: {:?} is not a column name: letters, digits and _, not a digit first, at most 63",
                f.name
            ));
        }
        if MESSAGE_NAMES.contains(&f.name.as_str()) {
            return Err(format!("{at}.name: {:?} is a name of the message itself; choose another", f.name));
        }
        if table.is_none() {
            continue;
        }
        if f.effective_type().is_none() {
            return Err(format!("{at}.type: a table needs the type of its column"));
        }
        // column names are compared without regard to case (MySQL and SQL Server do)
        if let Some(j) = fields[..i].iter().position(|o| o.name.eq_ignore_ascii_case(&f.name)) {
            return Err(format!("{at}.name: {:?} and field {} would be the same column", f.name, j + 1));
        }
        if key_column.as_ref().is_some_and(|k| k.eq_ignore_ascii_case(&f.name)) {
            return Err(format!("{at}.name: {:?} is the key column, which OpenTag fills itself", f.name));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value as Json};

    use super::super::StreamSpec;

    fn per_tag() -> Json {
        json!({"id": "s", "select": {"include": ["Plant A/PLC1/*"]}, "trigger": {"kind": "on_change"},
               "shape": {"kind": "fields", "fields": [
                   {"name": "ts", "source": "time"},
                   {"name": "tag", "source": "path"},
                   {"name": "value", "source": "value", "type": "number", "round": 2,
                    "convert": {"from": "degC", "to": "degF"}},
                   {"name": "site", "source": "fixed", "value": "Plant A"}]},
               "sink": {"type": "sql", "connection": "db", "table": "plant.readings", "key_column": "msg_key"}})
    }

    fn snapshot() -> Json {
        json!({"id": "s", "select": {"include": ["Plant A/PLC1/*"], "exclude": ["Plant A/PLC1/X*"]},
               "trigger": {"kind": "interval", "every_ms": 1000},
               "shape": {"kind": "fields", "rows": "snapshot", "fields": [
                   {"name": "at", "source": "at"},
                   {"name": "level", "source": "value", "tag": "Plant A/PLC1/LEVEL", "type": "number"},
                   {"name": "level_q", "source": "quality", "tag": "Plant A/PLC1/LEVEL", "type": "integer"}]},
               "sink": {"type": "sql", "connection": "db", "table": "levels"}})
    }

    fn check(v: Json) -> Result<(), String> {
        serde_json::from_value::<StreamSpec>(v).map_err(|e| e.to_string())?.validate("streams[0]")
    }

    fn with(mut v: Json, pointer: &str, to: Json) -> Json {
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        match v.pointer_mut(parent).unwrap() {
            Json::Array(a) => a[key.parse::<usize>().unwrap()] = to,
            o => o[key] = to,
        }
        v
    }

    fn refused(v: Json, place: &str, says: &str) {
        let e = check(v).expect_err(says);
        assert!(e.starts_with(&format!("streams[0] (s){place}: ")) && e.contains(says), "{e}");
    }

    #[test]
    fn a_row_per_tag_and_a_snapshot_into_a_table_are_accepted() {
        check(per_tag()).unwrap();
        check(snapshot()).unwrap();
        // what is written again is what was read: no key appears that nobody set
        let s: StreamSpec = serde_json::from_value(per_tag()).unwrap();
        let back = serde_json::to_value(&s).unwrap();
        assert_eq!(back["sink"], per_tag()["sink"]);
        assert_eq!(back["shape"]["fields"], per_tag()["shape"]["fields"]);
        // the same fields as a CSV line for a file, with names a database would not take
        let mut v = with(per_tag(), "/sink", json!({"type": "file", "connection": "f", "path": "a.csv"}));
        v["shape"]["content_type"] = json!("csv");
        v["shape"]["fields"][2]["name"] = json!("Flow (m3/h)");
        check(v).unwrap();
    }

    #[test]
    fn a_table_and_a_statement_exclude_each_other() {
        let mut v = with(per_tag(), "/sink", json!({"type": "sql", "connection": "db"}));
        refused(v.clone(), ".sink.statement", "needs a table or an SQL statement");
        v["sink"] = json!({"type": "sql", "connection": "db", "table": "t", "statement": "SELECT 1"});
        refused(v.clone(), ".sink.table", "not both");
        v["sink"] = json!({"type": "sql", "connection": "db", "table": "t", "params": ["a"]});
        refused(v.clone(), ".sink.params", "only with a statement");
        v["sink"] = json!({"type": "sql", "connection": "db", "statement": "SELECT 1", "key_column": "k"});
        refused(v.clone(), ".sink.key_column", "only with a table");
        for bad in ["", "a b", "a.b.c", "1a", "t;drop", "t\"", "a."] {
            v["sink"] = json!({"type": "sql", "connection": "db", "table": bad});
            refused(v.clone(), ".sink.table", "schema.table");
        }
        v["sink"] = json!({"type": "sql", "connection": "db", "table": "t", "key_column": "a`b"});
        refused(v, ".sink.key_column", "not a column name");
        // the columns come from the fields: no other shape can feed a table
        let v = with(per_tag(), "/shape", json!({"kind": "jq", "program": "."}));
        refused(v, ".sink.table", "shape of kind fields");
        // fields with a hand-written statement are fine
        let v = with(
            per_tag(),
            "/sink",
            json!({"type": "sql", "connection": "db", "statement": "INSERT INTO t VALUES ($1)", "params": ["value"]}),
        );
        check(v).unwrap();
    }

    #[test]
    fn a_column_has_a_name_a_database_takes_and_a_type() {
        refused(with(per_tag(), "/shape/fields/1/name", json!("tag name")), ".shape.fields[1].name", "column name");
        refused(with(per_tag(), "/shape/fields/1/name", json!("_at")), ".shape.fields[1].name", "message itself");
        refused(with(per_tag(), "/shape/fields/1/name", json!("TS")), ".shape.fields[1].name", "same column");
        refused(with(per_tag(), "/shape/fields/1/name", json!("MSG_KEY")), ".shape.fields[1].name", "key column");
        refused(with(per_tag(), "/shape/fields/1/name", json!("ts")), ".shape.fields[1].name", "another field");
        refused(with(per_tag(), "/shape/content_type", json!("csv")), ".shape.content_type", "json");
        let mut v = per_tag();
        v["shape"]["fields"][2] = json!({"name": "value", "source": "value"});
        refused(v.clone(), ".shape.fields[2].type", "type of its column");
        // without a table a value may stay as it is
        v["sink"] = json!({"type": "mqtt", "connection": "b", "topic": "t"});
        check(v).unwrap();
    }

    #[test]
    fn a_field_takes_only_what_its_source_can_give() {
        let f = |f: Json| with(per_tag(), "/shape/fields/3", f);
        let at = |k: &str| format!(".shape.fields[3].{k}");
        refused(f(json!({"name": "x", "source": "tag", "type": "number"})), &at("type"), "can be: text");
        refused(f(json!({"name": "x", "source": "time", "type": "boolean"})), &at("type"), "time, integer, text");
        refused(f(json!({"name": "x", "source": "fixed"})), &at("value"), "needs its text");
        refused(f(json!({"name": "x", "source": "tag", "value": "a"})), &at("value"), "only with source: fixed");
        refused(f(json!({"name": "x", "source": "fixed", "value": "ten", "type": "number"})), &at("value"), "number");
        refused(f(json!({"name": "x", "source": "value", "type": "text", "round": 1})), &at("round"), "number");
        refused(f(json!({"name": "x", "source": "value", "type": "number", "round": 16})), &at("round"), "15");
        let conv = json!({"from": "bar", "to": "kPa"});
        refused(
            f(json!({"name": "x", "source": "value", "type": "integer", "convert": conv})),
            &at("convert"),
            "number",
        );
        refused(f(json!({"name": "x", "source": "value", "type": "text", "tag": "A/B/C"})), &at("tag"), "snapshot");
        refused(f(json!({"name": " x", "source": "tag"})), &at("name"), "either end");
        assert!(check(f(json!({"name": "x", "source": "nope"}))).unwrap_err().contains("unknown variant"));
        assert!(check(f(json!({"name": "x", "source": "tag", "nope": 1}))).unwrap_err().contains("unknown field"));
        for (kind, text) in [("number", "1.5"), ("integer", "7"), ("boolean", "true"), ("time", "2026-12-01T10:00:00Z")]
        {
            check(f(json!({"name": "x", "source": "fixed", "value": text, "type": kind}))).unwrap();
        }
        refused(with(per_tag(), "/shape/fields", json!([])), ".shape.fields", "1 to 200");
        refused(with(per_tag(), "/shape/content_type", json!("text")), ".shape.content_type", "json or csv");
    }

    #[test]
    fn a_snapshot_needs_the_whole_selection_and_tags_the_stream_selects() {
        for t in [
            json!({"kind": "on_change"}),
            json!({"kind": "quality_change"}),
            json!({"kind": "batch", "window_ms": 1000}),
            json!({"kind": "event", "events": ["device_status_changed"]}),
            json!({"kind": "any_of", "triggers": [{"kind": "interval", "every_ms": 1000}, {"kind": "on_change"}]}),
        ] {
            refused(with(snapshot(), "/trigger", t), ".shape.rows", "every selected tag");
        }
        let ev = json!({"kind": "event", "events": ["device_status_changed"], "include_values": true});
        check(with(snapshot(), "/trigger", ev)).unwrap();
        let tag = |t: Json| with(snapshot(), "/shape/fields/1/tag", t);
        refused(tag(json!("Plant A/PLC2/LEVEL")), ".shape.fields[1].tag", "add it to select.include");
        refused(tag(json!("Plant A/PLC1/X1")), ".shape.fields[1].tag", "add it to select.include");
        refused(tag(json!("Plant A/PLC1/*")), ".shape.fields[1].tag", "not a pattern");
        refused(tag(json!(null)), ".shape.fields[1].tag", "needs the tag");
        refused(with(snapshot(), "/shape/fields/0/tag", json!("Plant A/PLC1/L")), ".shape.fields[0].tag", "no tag");
        // `system` brings tags no pattern names
        let sys = with(snapshot(), "/select/system", json!(true));
        check(with(sys, "/shape/fields/1/tag", json!("Plant A/PLC1/_System._Error"))).unwrap();
    }
}
