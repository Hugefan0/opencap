//! Output streams (RFC 0006): the `streams` of a project v2, and the `connections` and the `streams` section of its node. These
//! are the types and their rules; `opentag-streams` runs a stream and the engine sends what it makes.
//!
//! A stream is `select` (which tags) + `trigger` (when) + `shape` (how it looks) + `sink` (where) + `delivery`
//! (what happens when the sink is down). It names a **connection** of the node, never a host (RFC 0006 §6):
//! a project file cannot make the node send data to an address of its own choosing. Connections and limits are
//! per node and are not part of the project.
//!
//! Each part has a file with its types and a `check` of its own rules. Rules that need the whole stream are in
//! [`validate_streams`] (run with the project); rules that need the node (the connection exists and has the right type, the
//! limits) are in [`check_streams`] (run in `finalize_project`).

mod connection;
mod delivery;
mod duplicates;
mod fields;
mod node;
#[cfg(test)]
mod samples;
mod script_file;
mod select;
mod shape;
mod sink;
mod sql;
mod trigger;

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::models::PollerConfig;
pub use connection::*;
pub use delivery::*;
pub use duplicates::duplicate_topics;
pub use fields::{FieldRows, FieldSource, FieldSpec, FieldType, UnitConvert, MAX_FIELDS, MESSAGE_NAMES};
pub use node::*;
pub use script_file::*;
pub(crate) use select::check_pattern;
pub use select::*;
pub use shape::*;
pub use sink::*;
pub use sql::sql_placeholders;
pub use trigger::*;

/// One output stream of a project v2 (`streams[]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamSpec {
    /// A slug `[a-z0-9-]{1,40}`, unique; used in the outbox file name, the metrics and the idempotency key.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default = "d_true")]
    pub enabled: bool,
    pub select: SelectSpec,
    pub trigger: TriggerSpec,
    pub shape: ShapeSpec,
    pub sink: SinkSpec,
    #[serde(default)]
    pub delivery: DeliverySpec,
}

impl StreamSpec {
    /// The rules that need only this stream. `path` is `streams[<i>]` for the message.
    pub fn validate(&self, path: &str) -> Result<(), String> {
        let at = format!("{path} ({})", self.id);
        if !is_slug(&self.id, 40) {
            let hint = if self.id.starts_with('_') {
                " (ids starting with '_' are reserved for the built-in presets)"
            } else {
                ""
            };
            return Err(format!("{path}.id: {:?} must be a slug of 1 to 40 characters [a-z0-9-]{hint}", self.id));
        }
        if let Some(n) = &self.name {
            if n.trim().is_empty() || n.chars().count() > 120 || n.chars().any(|c| c.is_control()) {
                return Err(format!("{at}.name: must be 1 to 120 printable characters"));
            }
        }
        self.select.check(&format!("{at}.select"))?;
        self.trigger.check(&format!("{at}.trigger"))?;
        self.shape.check(&format!("{at}.shape"))?;
        self.sink.check(&format!("{at}.sink"))?;
        match &self.shape {
            ShapeSpec::Fields { rows, content_type, fields } => {
                fields::check_fields_in_stream(
                    &at,
                    &self.select,
                    &self.trigger,
                    *rows,
                    *content_type,
                    fields,
                    &self.sink,
                )?;
            }
            _ if matches!(&self.sink, SinkSpec::Sql(sink) if sink.table.is_some()) => {
                return Err(format!(
                    "{at}.sink.table: needs a shape of kind fields (its fields are the columns); with another shape write the statement"
                ));
            }
            _ => {}
        }
        if !self.delivery.durable && self.sink.kind() != "mqtt" {
            return Err(format!(
                "{at}.delivery.durable: false (a memory queue) is only for an mqtt sink; an {} sink always queues in its outbox",
                self.sink.kind()
            ));
        }
        self.delivery.check(&format!("{at}.delivery"))
    }
}

/// The project-only rules of the `streams` list: each stream, and unique ids.
pub fn validate_streams(streams: &[StreamSpec]) -> Result<(), String> {
    let mut seen = HashSet::new();
    for (i, s) in streams.iter().enumerate() {
        s.validate(&format!("streams[{i}]"))?;
        if !seen.insert(s.id.as_str()) {
            return Err(format!("streams[{i}].id: {:?} is used by another stream", s.id));
        }
    }
    Ok(())
}

/// The rules that need the node: the connection of each sink exists and has the type of the sink, the number of
/// streams is within `streams.max_streams`. Returns warnings: one per enabled stream while the node's `streams.enabled` is
/// false (none of them runs).
pub fn check_streams(streams: &[StreamSpec], node: &PollerConfig) -> Result<Vec<String>, String> {
    if streams.len() as i64 > node.streams.max_streams {
        return Err(format!(
            "streams: {} streams, more than the node's streams.max_streams ({})",
            streams.len(),
            node.streams.max_streams
        ));
    }
    for (i, s) in streams.iter().enumerate() {
        let at = format!("streams[{i}] ({}).sink.connection", s.id);
        let name = s.sink.connection();
        let Some(connection) = node.connections.get(name) else {
            let known: Vec<&str> = node.connections.keys().map(String::as_str).collect();
            let known =
                if known.is_empty() { "the node has none".to_string() } else { format!("known: {}", known.join(", ")) };
            return Err(format!("{at}: no connection named {name:?} in node.yaml ({known})"));
        };
        if !s.sink.accepts(connection.kind()) {
            return Err(format!("{at}: {name:?} is a {} connection, the sink is {}", connection.kind(), s.sink.kind()));
        }
    }
    if node.streams.enabled {
        return Ok(Vec::new());
    }
    let idle = |s: &StreamSpec| format!("stream {}: loaded, but streams.enabled is false in node.yaml", s.id);
    Ok(streams.iter().filter(|s| s.enabled).map(idle).collect())
}

// ------------------------------------------------------------------------------------- what the parts have in common

fn d_true() -> bool {
    true
}

fn range(path: &str, v: i64, lo: i64, hi: i64) -> Result<(), String> {
    if v < lo || v > hi {
        return Err(format!("{path}: must be between {lo} and {hi} (got {v})"));
    }
    Ok(())
}

pub(crate) fn is_slug(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
}

pub(crate) fn is_env_name(s: &str) -> bool {
    let mut b = s.bytes();
    matches!(b.next(), Some(c) if c.is_ascii_alphabetic() || c == b'_')
        && s.len() <= 128
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::samples::{good, problem, stream, with};
    use super::*;

    #[test]
    fn the_rfc_example_is_valid_and_round_trips() {
        let s = stream(good()).unwrap();
        s.validate("streams[0]").unwrap();
        assert_eq!(s.delivery, DeliverySpec::default());
        assert!(s.enabled);
        let back = serde_json::to_value(&s).unwrap();
        assert_eq!(stream(back.clone()).unwrap(), s);
        // defaults are written out for delivery, left out for the optional parts
        assert!(back["select"].get("system").is_none());
    }

    #[test]
    fn ids_are_slugs_and_underscore_is_reserved() {
        for bad in ["", "A", "a b", "a_b", "_json", "-a", &"x".repeat(41)] {
            assert!(problem(with(&["id"], json!(bad))).contains("slug"), "{bad}");
        }
        assert!(problem(with(&["id"], json!("_iot"))).contains("reserved"));
        for ok in ["a", "plant-a-1", &"x".repeat(40)] {
            stream(with(&["id"], json!(ok))).unwrap().validate("s").unwrap();
        }
    }

    #[test]
    fn duplicate_ids_are_refused() {
        let a = stream(good()).unwrap();
        let e = validate_streams(&[a.clone(), a]).unwrap_err();
        assert!(e.contains("streams[1].id") && e.contains("another stream"), "{e}");
    }

    #[test]
    fn no_credentials_or_hosts_in_a_stream() {
        // a stream names a connection; every struct refuses unknown keys, so a password, a token or a host cannot appear
        for (path, key) in
            [(vec!["sink"], "password"), (vec!["sink"], "host"), (vec!["sink"], "url"), (vec!["select"], "token")]
        {
            let mut v = good();
            let mut cur = &mut v;
            for k in &path {
                cur = &mut cur[*k];
            }
            cur[key] = json!("x");
            assert!(problem(v).contains("unknown field"), "{key}");
        }
    }

    #[test]
    fn only_an_mqtt_sink_can_run_from_memory_only() {
        for sink in [
            json!({"type": "kafka", "connection": "bus", "topic": "t"}),
            json!({"type": "nats", "connection": "bus", "subject": "s"}),
            json!({"type": "file", "connection": "e", "path": "a"}),
        ] {
            let mut stream = good();
            stream["sink"] = sink;
            stream["delivery"] = json!({"durable": false});
            let e = problem(stream);
            assert!(e.contains("memory queue") && e.contains("only for an mqtt sink"), "{e}");
        }
    }

    #[test]
    fn a_stream_of_each_new_sink_loads_with_its_connection_and_only_with_its_own_kind() {
        let mut node = PollerConfig::default();
        node.connections.insert(
            "k".into(),
            serde_json::from_value(json!({"type": "kafka", "brokers": ["kafka.example:9092"]})).unwrap(),
        );
        node.connections.insert(
            "n".into(),
            serde_json::from_value(json!({"type": "nats", "servers": ["nats://nats.example"]})).unwrap(),
        );
        node.connections
            .insert("m".into(), serde_json::from_value(json!({"type": "mqtt", "host": "mqtt.example"})).unwrap());
        let stream = |sink: serde_json::Value| {
            let mut s = good();
            s["sink"] = sink;
            super::samples::stream(s).unwrap()
        };
        let k = stream(json!({"type": "kafka", "connection": "k", "topic": "t"}));
        let n = stream(json!({"type": "nats", "connection": "n", "subject": "a.b"}));
        validate_streams(std::slice::from_ref(&k)).unwrap();
        validate_streams(std::slice::from_ref(&n)).unwrap();
        check_streams(&[k.clone(), n.clone()], &node).unwrap();
        // a kafka sink on a nats connection, a nats sink on a kafka connection, and either on an mqtt one
        for (sink, wrong) in [
            (json!({"type": "kafka", "connection": "n", "topic": "t"}), "n"),
            (json!({"type": "nats", "connection": "k", "subject": "a.b"}), "k"),
            (json!({"type": "kafka", "connection": "m", "topic": "t"}), "m"),
            (json!({"type": "mqtt", "connection": "k", "topic": "t"}), "k"),
        ] {
            let e = check_streams(&[stream(sink)], &node).unwrap_err();
            assert!(e.contains(&format!("{wrong:?} is a")), "{e}");
        }
    }

    #[test]
    fn a_sink_needs_a_connection_of_its_own_type() {
        let mut j = good();
        j["sink"] = json!({"type": "http", "connection": "historian", "path": "x"});
        let s = stream(j).unwrap();
        let mut node = PollerConfig::default();
        node.connections
            .insert("historian".into(), serde_json::from_value(json!({"type": "mqtt", "host": "h"})).unwrap());
        let e = check_streams(std::slice::from_ref(&s), &node).unwrap_err();
        assert!(e.contains("is a mqtt connection, the sink is http"), "{e}");
    }

    #[test]
    fn cross_checks_against_the_node() {
        let s = stream(good()).unwrap();
        let mut node = PollerConfig::default();
        let e = check_streams(std::slice::from_ref(&s), &node).unwrap_err();
        assert!(e.contains("no connection named \"historian\"") && e.contains("the node has none"), "{e}");
        node.connections.insert(
            "historian".into(),
            serde_json::from_value(json!({"type": "mqtt", "host": "192.0.2.30", "port": 8883, "tls": true})).unwrap(),
        );
        let w = check_streams(std::slice::from_ref(&s), &node).unwrap();
        assert!(w.is_empty(), "a stream that runs is not a warning: {w:?}");
        node.streams.enabled = false;
        assert!(check_streams(std::slice::from_ref(&s), &node).unwrap()[0].contains("streams.enabled is false"));
        node.streams.max_streams = 1;
        let mut s2 = s.clone();
        s2.id = "other".into();
        assert!(check_streams(&[s, s2], &node).unwrap_err().contains("max_streams"));
    }
}
