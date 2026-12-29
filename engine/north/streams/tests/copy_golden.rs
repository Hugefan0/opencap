//! Golden test of `copy_of` (D-812): the message of the built-in MQTT output and that of its copy, for every case of the
//! payload fixtures (`payload_cases.json` of `opentag-north` and `tests/conformance/payload/iotgw/`), in both formats.
//!
//! The two are compared as JSON. Where they are not the same, the difference is one of [`Seen`], it is one the copy
//! announces, and everything but the numbers (and the order of names that are numbers) is the same to the byte.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use opentag_core::config::{Channel, Device, LoadedConfig, PayloadCfg, PublishFormat};
use opentag_core::store::Snapshot;
use opentag_core::time::Timestamp;
use opentag_core::value::{Quality, TagValue, Value};
use opentag_north::payload::{build_payload, encode};
use opentag_north::payload_iotgw::build_iotgw;
use opentag_north::publisher::ever_good;
use opentag_streams::catalog::{Catalog, Selector};
use opentag_streams::copy::{plan, Plan};
use opentag_streams::frame;
use opentag_streams::shape::{ShapeLimits, Shaper};
use opentag_streams::trigger::{Fired, Obs};
use serde_json::Value as Json;

fn read(path: &Path) -> Json {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).unwrap()
}

fn value(v: &Json) -> Option<Value> {
    let x = &v["v"];
    let text = || x.as_str().unwrap();
    Some(match v["t"].as_str().unwrap() {
        "none" => return None,
        "bool" => Value::Bool(x.as_bool().unwrap()),
        "int" => text().parse().map(Value::Int).unwrap_or_else(|_| Value::UInt(text().parse().unwrap())),
        "float" => Value::Float(text().parse().unwrap()),
        "str" => Value::Str(text().into()),
        "list" => Value::List(x.as_array().unwrap().iter().map(|e| value(e).unwrap()).collect()),
        other => panic!("unknown type {other}"),
    })
}

fn quality(s: &str) -> Quality {
    match s {
        "good" => Quality::Good,
        "bad_comm" => Quality::BadComm,
        "bad_config" => Quality::BadConfig,
        "bad_decode" => Quality::BadDecode,
        "stale" => Quality::Stale,
        other => panic!("quality {other}"),
    }
}

struct Case {
    name: String,
    device: Device,
    values: Snapshot,
    payload: PayloadCfg,
    tls: bool,
    now: Timestamp,
}

impl Case {
    fn of(name: String, case: &Json, format: PublishFormat) -> Case {
        let mut device: Device = serde_json::from_value(case["device"].clone()).unwrap();
        device.publish.format = format;
        let ts = |v: &Json| v.as_str().map(|s| Timestamp::parse(s).unwrap());
        let read =
            |v: &Json| TagValue::new(value(&v["value"]), quality(v["quality"].as_str().unwrap()), ts(&v["source_ts"]));
        // the store of a running node has no values of tags that are off
        let on = |tag: &str| !device.tags.iter().any(|t| t.name == tag && !t.enabled);
        let values = case["values"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(tag, _)| on(tag))
            .map(|(tag, v)| (tag.clone(), read(v)));
        Case {
            name,
            values: Snapshot::from_pairs(&device.id, values),
            device,
            payload: serde_json::from_value(case["cfg"].clone()).unwrap(),
            tls: case["is_secure"].as_bool().unwrap_or(false),
            now: ts(&case["now"]).unwrap_or_else(|| Timestamp::utc(2026, 12, 1, 10, 0, 0).unwrap()),
        }
    }

    fn original(&self) -> String {
        let bytes = if self.device.publish.format == PublishFormat::IotgwJson {
            build_iotgw(&self.device, &self.values, &self.payload, self.now)
        } else {
            encode(&build_payload(&self.device, &self.values, &self.payload, self.tls, Some(self.now)).unwrap())
        };
        String::from_utf8(bytes).unwrap()
    }

    /// The configuration with this device, and the copy of its output; `None` where that is refused.
    fn plan(&self) -> Option<(LoadedConfig, Plan)> {
        let mut loaded = LoadedConfig {
            poller: Default::default(),
            channels: vec![Channel::new(&self.device.channel, vec![self.device.clone()])],
            excluded: vec![],
            warnings: vec![],
            project_name: None,
            project_title: String::new(),
            derived: vec![],
            alarms: vec![],
            log_groups: vec![],
            streams: vec![],
        };
        loaded.poller.payload = self.payload.clone();
        loaded.poller.mqtt.tls = self.tls;
        match plan(&loaded, None) {
            Ok(plan) => Some((loaded, plan)),
            Err(e) => {
                assert!(self.payload.float_decimals < 0 && e.why.contains("float_decimals"), "{}: {e:?}", self.name);
                None
            }
        }
    }

    /// What the copy sends for the same values, `None` for nothing.
    fn copy(&self, loaded: &LoadedConfig, plan: &Plan) -> Option<String> {
        let spec = &plan.part(None).unwrap().stream;
        spec.validate("copy").unwrap();
        let catalog = Catalog::from_channels(&loaded.channels);
        let selector = Selector::new(&spec.select).unwrap();
        let never = TagValue { value: None, quality: Quality::Stale, source_ts: None, server_ts: None };
        let samples = selector.resolve(&catalog).into_iter().map(|tag| {
            let cur = self.values.get(&catalog.get(tag).unwrap().tag).cloned().unwrap_or_else(|| never.clone());
            Obs { tag, cur, prev: None }
        });
        let fired = Fired {
            kind: "interval",
            resync: false,
            lists_changes: false,
            moved: None,
            samples: samples.collect(),
            event: None,
        };
        let frame = frame::build(&spec.id, self.now, &fired, &catalog, selector.quality())?;
        let shaper = Shaper::build(&spec.shape, &spec.sink, ShapeLimits::default()).unwrap();
        let mut shaped = shaper.shape(&frame.to_json()).unwrap_or_else(|e| panic!("{}: {e}", self.name));
        assert!(shaped.messages.len() <= 1);
        let message = shaped.messages.pop()?;
        let topic = opentag_core::config::default_topic(&self.device, "opentag");
        assert_eq!(message.topic, Some(topic), "{}", self.name);
        Some(String::from_utf8(message.payload).unwrap())
    }
}

/// Finds what is different between two messages; panics on what no copy may do.
struct Seen<'a> {
    case: &'a Case,
    codes: BTreeSet<&'static str>,
}

impl Seen<'_> {
    fn compare(&mut self, at: &str, a: &Json, b: &Json) {
        match (a, b) {
            (Json::Object(x), Json::Object(y)) => {
                let (left, right): (Vec<_>, Vec<_>) = (x.keys().collect(), y.keys().collect());
                if left != right {
                    let (mut l, mut r) = (left.clone(), right.clone());
                    l.sort();
                    r.sort();
                    assert_eq!(l, r, "{} {at}: other keys", self.case.name);
                    assert!(
                        l.iter().any(|k| k.bytes().all(|b| b.is_ascii_digit())),
                        "{} {at}: another order",
                        self.case.name
                    );
                    self.codes.insert("number_names");
                }
                for (key, value) in x {
                    self.compare(&format!("{at}/{key}"), value, &y[key]);
                }
            }
            (Json::Array(x), Json::Array(y)) if x.len() == y.len() => {
                x.iter().zip(y).enumerate().for_each(|(i, (x, y))| self.compare(&format!("{at}/{i}"), x, y))
            }
            (Json::Number(x), Json::Number(y)) if x.to_string() != y.to_string() => {
                let (p, q) = (x.as_f64().unwrap(), y.as_f64().unwrap());
                let big = |n: f64| n.abs() >= 9_007_199_254_740_992.0;
                if !x.is_f64() && big(p) {
                    assert!((p - q).abs() <= p.abs() * f64::EPSILON, "{} {at}: {x} became {y}", self.case.name);
                    self.codes.insert("large_integers");
                } else if p == q || big(p) && (p - q).abs() <= p.abs() * f64::EPSILON {
                    // serde_json reads 1e19 and 10000000000000000000 with another last digit
                    self.codes.insert("number_text");
                } else if at.ends_with("/t") {
                    assert_eq!(q, self.case.now.unix_millis() as f64, "{} {at}: {x} became {y}", self.case.name);
                    self.codes.insert("not_a_number");
                } else {
                    // only a tie: both are half a step of the last decimal away from the value
                    let step = 10f64.powi(-(self.case.payload.float_decimals as i32));
                    let near = ((p - q).abs() - step).abs() < step * 1e-6 + p.abs() * f64::EPSILON * 2.0;
                    assert!(near && q.abs() > p.abs(), "{} {at}: {x} became {y}", self.case.name);
                    self.codes.insert("rounding_ties");
                }
            }
            _ => assert_eq!(a, b, "{} {at}", self.case.name),
        }
    }
}

/// The text of a message without its numbers: this much is the same to the byte.
fn but_numbers(text: &str) -> String {
    let (mut out, mut in_string, mut escaped) = (String::new(), false, false);
    for c in text.chars() {
        if !in_string && c.is_ascii_digit() || !in_string && "+-.e".contains(c) && out.ends_with('#') {
            if !out.ends_with('#') {
                out.push('#');
            }
            continue;
        }
        if !in_string && c == '-' {
            out.push('#');
            continue;
        }
        in_string ^= c == '"' && !escaped;
        escaped = c == '\\' && !escaped;
        out.push(c);
    }
    out
}

fn is_sendable(v: &Value) -> bool {
    !matches!(v, Value::Float(f) if !f.is_finite())
}

/// Compare every case; the codes of the differences that were seen.
fn compare(cases: Vec<Case>) -> BTreeSet<&'static str> {
    let mut all = BTreeSet::new();
    let (mut messages, mut refused) = (0, 0);
    for case in &cases {
        if case.device.tags.iter().all(|t| !t.enabled) {
            assert!(!ever_good(&case.values) || case.device.tags.is_empty(), "{}", case.name);
            continue;
        }
        let Some((loaded, plan)) = case.plan() else {
            refused += 1;
            continue;
        };
        let copy = case.copy(&loaded, &plan);
        // the publisher asks this before it makes a message
        if !ever_good(&case.values) {
            assert_eq!(copy, None, "{}: the original sends nothing", case.name);
            continue;
        }
        let mut seen = Seen { case, codes: BTreeSet::new() };
        let told: BTreeSet<&str> = plan.parts[0].differences.iter().map(|d| d.code).collect();
        let original = case.original();
        let Some(copy) = copy else {
            let lost = |v: &TagValue| v.quality != Quality::Good && !v.value.as_ref().is_some_and(is_sendable);
            assert!(case.values.values().all(lost), "{}: nothing was sent", case.name);
            assert!(told.contains("not_a_number"), "{}", case.name);
            all.insert("not_a_number");
            continue;
        };
        messages += 1;
        seen.compare("", &serde_json::from_str(&original).unwrap(), &serde_json::from_str(&copy).unwrap());
        if !seen.codes.contains("number_names") {
            assert_eq!(but_numbers(&original), but_numbers(&copy), "{}", case.name);
        }
        if seen.codes.is_empty() && original != copy {
            seen.codes.insert("number_text"); // 1e-05 and 0.00001
        }
        for code in &seen.codes {
            assert!(told.contains(code), "{}: {code} is not announced\n{original}\n{copy}", case.name);
        }
        all.extend(seen.codes);
    }
    println!("{messages} messages of {} cases ({refused} refused), differences: {all:?}", cases.len());
    assert!(messages > 0);
    all
}

fn payload_cases(format: PublishFormat) -> Vec<Case> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let golden = read(&root.join("../../crates/opentag-north/tests/golden/payload_cases.json"));
    let cases = golden["payload"].as_array().unwrap();
    cases.iter().enumerate().map(|(i, c)| Case::of(format!("case {i}"), c, format)).collect()
}

#[test]
fn a_copy_of_the_subdevice_json_differs_only_as_it_says() {
    let mut cases = payload_cases(PublishFormat::SubdeviceJson);
    assert!(cases.len() > 200);
    // the fixtures have no names that are numbers
    let good = |v: &str| serde_json::json!({"value": {"t": "int", "v": v}, "quality": "good", "source_ts": "2026-11-16T10:15:01Z"});
    let tag = |name: &str| serde_json::json!({"name": name, "address": "400001", "dtype": "int16"});
    let numbers = serde_json::json!({
        "device": {"id": "S/D", "channel": "S", "name": "D", "driver": "modbus_tcp", "host": "192.0.2.1", "port": 502,
            "publish": {"sub_device_id": "SUB"}, "tags": [tag("B"), tag("10"), tag("9")]},
        "values": {"B": good("1"), "10": good("2"), "9": good("3")},
        "cfg": {"float_decimals": 2, "timezone": "UTC"}, "now": "2026-11-16T10:15:01Z",
    });
    cases.push(Case::of("names that are numbers".into(), &numbers, PublishFormat::SubdeviceJson));
    let seen = compare(cases);
    assert_eq!(
        seen,
        BTreeSet::from(["large_integers", "not_a_number", "number_names", "number_text", "rounding_ties"])
    );
}

#[test]
fn a_copy_of_the_iot_gateway_json_differs_only_as_it_says() {
    let dir: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/conformance/payload/iotgw");
    let mut cases = payload_cases(PublishFormat::IotgwJson);
    let before = cases.len();
    for file in ["quality.json", "shape.json"] {
        for vector in read(&dir.join(file))["vectors"].as_array().unwrap() {
            let name = format!("{file} {}", vector["id"]);
            cases.push(Case::of(name, &vector["input"], PublishFormat::IotgwJson));
        }
    }
    assert!(cases.len() > before + 5);
    let seen = compare(cases);
    assert_eq!(seen, BTreeSet::from(["large_integers", "not_a_number", "number_text", "rounding_ties"]));
}
