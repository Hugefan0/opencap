//! The `iec104` conformance vectors (`tests/conformance/iec104/`, format 1):
//! - `frames/lib60870.json`: ASDUs a **lib60870-C** 2.4.1 station sent (captured by `capture_frames.py`), with the
//!   values expected from what the peer was told to send, not from this codec's output;
//! - `frames/types.json`, `time.json`, `control.json`, `errors.json`: laid out by hand from IEC 60870-5-101/104 with a
//!   Python script that shares no code with opentag;
//! - `frames/apci.json`: APCI frames;
//! - `addresses/`: the address grammar of `docs/drivers/iec104/index.md`.

use std::path::PathBuf;

use opentag_core::config::DType;
use opentag_driver_iec104::address::{family_name, Attribute};
use opentag_driver_iec104::parse_address;
use opentag_iec104::apci::{decode, Apdu, UFunction};
use opentag_iec104::asdu::{parse_asdu, Asdu, AsduError, Body, Element, Quality, Time};
use serde_json::{json, Value as Json};

fn root(area: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../tests/conformance/iec104").join(area)
}

/// `(file/id, description, input, expected)` of every vector of an area.
fn vectors(area: &str) -> Vec<(String, String, Json, Json)> {
    let mut files: Vec<PathBuf> =
        std::fs::read_dir(root(area)).expect("vector directory").map(|e| e.expect("entry").path()).collect();
    files.sort();
    let mut out = Vec::new();
    for file in files.iter().filter(|f| f.extension().is_some_and(|x| x == "json")) {
        let doc: Json = serde_json::from_str(&std::fs::read_to_string(file).expect("read")).expect("json");
        assert_eq!(doc["format"], 1, "{file:?}");
        assert_eq!(doc["area"], format!("iec104/{area}"), "{file:?}");
        let name = file.file_stem().expect("name").to_string_lossy().into_owned();
        for v in doc["vectors"].as_array().expect("vectors") {
            let id = format!("{name}/{}", v["id"].as_str().expect("id"));
            out.push((
                id,
                v["description"].as_str().expect("description").into(),
                v["input"].clone(),
                v["expected"].clone(),
            ));
        }
    }
    out
}

fn check(area: &str, only: Option<&str>, at_least: usize, run: impl Fn(&Json) -> Json) {
    let all: Vec<_> = vectors(area).into_iter().filter(|v| only.is_none_or(|o| v.0.starts_with(o))).collect();
    assert!(all.len() >= at_least, "only {} vectors in {area}/{only:?}", all.len());
    let failures: Vec<String> = all
        .iter()
        .filter_map(|(id, description, input, expected)| {
            let got = run(input);
            (&got != expected).then(|| format!("{id}: {description}\n  expected {expected}\n  got      {got}"))
        })
        .collect();
    assert!(failures.is_empty(), "{} of {} vectors fail:\n{}", failures.len(), all.len(), failures.join("\n"));
}

fn unhex(s: &str) -> Vec<u8> {
    assert!(s.len() % 2 == 0, "odd hex");
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex")).collect()
}

fn quality_names(q: &Quality) -> Json {
    let mut v = Vec::new();
    for (on, name) in
        [(q.invalid, "IV"), (q.not_topical, "NT"), (q.substituted, "SB"), (q.blocked, "BL"), (q.overflow, "OV")]
    {
        if on {
            v.push(name);
        }
    }
    json!(v)
}

fn time_json(t: &Time) -> Json {
    match t {
        Time::Cp56(c) => {
            let mut j = json!({"cp56": format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}",
                2000 + u16::from(c.year), c.month, c.day, c.hour, c.minute, c.millis / 1000, c.millis % 1000)});
            if c.summer {
                j["su"] = json!(true);
            }
            if c.invalid {
                j["invalid"] = json!(true);
            }
            j
        }
        Time::Cp24(c) => {
            let mut j = json!({"cp24": format!("{:02}:{:02}.{:03}", c.minute, c.millis / 1000, c.millis % 1000)});
            if c.invalid {
                j["invalid"] = json!(true);
            }
            j
        }
    }
}

fn element_json(ioa: u32, e: &Element) -> Json {
    match e {
        Element::Single { on, quality } => {
            json!({"ioa": ioa, "kind": "single", "on": on, "quality": quality_names(quality)})
        }
        Element::Double { state, quality } => {
            json!({"ioa": ioa, "kind": "double", "state": state, "quality": quality_names(quality)})
        }
        Element::Step { value, transient, quality } => {
            json!({"ioa": ioa, "kind": "step", "value": value, "transient": transient, "quality": quality_names(quality)})
        }
        Element::Bits { value, quality } => {
            json!({"ioa": ioa, "kind": "bits", "value": value, "quality": quality_names(quality)})
        }
        Element::Normalized { value, quality } => json!({"ioa": ioa, "kind": "normalized", "raw": value,
            "quality": quality.as_ref().map_or(Json::Null, quality_names)}),
        Element::Scaled { value, quality } => {
            json!({"ioa": ioa, "kind": "scaled", "value": value, "quality": quality_names(quality)})
        }
        Element::Float { value, quality } => {
            json!({"ioa": ioa, "kind": "float", "value": f64::from(*value), "quality": quality_names(quality)})
        }
        Element::Counter { value, sequence, carry, adjusted, invalid } => json!({"ioa": ioa, "kind": "counter",
            "value": value, "sequence": sequence, "carry": carry, "adjusted": adjusted, "invalid": invalid}),
    }
}

fn asdu_json(a: &Asdu) -> Json {
    let h = &a.header;
    let mut out = json!({"type": h.type_id, "cause": h.cause, "negative": h.negative, "ca": h.common_address,
        "objects": []});
    if h.test {
        out["test"] = json!(true);
    }
    if h.originator != 0 {
        out["originator"] = json!(h.originator);
    }
    match &a.body {
        Body::Objects(objects) => {
            out["objects"] = Json::Array(
                objects
                    .iter()
                    .map(|o| {
                        let mut j = element_json(o.ioa, &o.element);
                        if let Some(t) = &o.time {
                            j["time"] = time_json(t);
                        }
                        j
                    })
                    .collect(),
            );
        }
        Body::EndOfInitialisation { cause, local_change } => {
            out["coi"] = json!(cause);
            out["local_change"] = json!(local_change);
        }
        Body::Interrogation { qoi } => out["qoi"] = json!(qoi),
        Body::CounterInterrogation { request, freeze } => {
            out["rqt"] = json!(request);
            out["frz"] = json!(freeze);
        }
        Body::Unsupported => out["unsupported"] = json!(true),
    }
    out
}

fn error_name(e: &AsduError) -> &'static str {
    match e {
        AsduError::NoHeader => "no_header",
        AsduError::Truncated { .. } => "truncated",
        AsduError::Empty => "empty",
        AsduError::Trailing(_) => "trailing",
        AsduError::BadTime => "bad_time",
    }
}

fn parse(input: &Json) -> Json {
    match parse_asdu(&unhex(input["asdu"].as_str().expect("asdu"))) {
        Ok(a) => asdu_json(&a),
        Err(e) => json!({"error": error_name(&e)}),
    }
}

#[test]
fn lib60870_frames_match() {
    check("frames", Some("lib60870/"), 10, parse);
}

#[test]
fn hand_written_types_match() {
    check("frames", Some("types/"), 40, parse);
}

#[test]
fn time_tags_match() {
    check("frames", Some("time/"), 6, parse);
}

#[test]
fn control_asdus_match() {
    check("frames", Some("control/"), 8, parse);
}

#[test]
fn unreadable_asdus_match() {
    check("frames", Some("errors/"), 8, parse);
}

#[test]
fn every_monitor_type_has_a_vector() {
    let mut seen = std::collections::BTreeSet::new();
    for (_, _, input, _) in vectors("frames") {
        if let Some(t) = input["asdu"].as_str().and_then(|s| s.get(0..2)) {
            seen.insert(u8::from_str_radix(t, 16).expect("type"));
        }
    }
    for info in opentag_iec104::asdu::TYPES {
        assert!(seen.contains(&info.id), "no conformance vector for {} ({})", info.name, info.id);
    }
}

fn apdu_json(a: &Apdu) -> Json {
    match a {
        Apdu::I { send, recv, asdu } => json!({"frame": "I", "send": send, "recv": recv, "asdu": hex(asdu)}),
        Apdu::S { recv } => json!({"frame": "S", "recv": recv}),
        Apdu::U(f) => json!({"frame": "U", "function": match f {
            UFunction::StartDtAct => "startdt_act",
            UFunction::StartDtCon => "startdt_con",
            UFunction::StopDtAct => "stopdt_act",
            UFunction::StopDtCon => "stopdt_con",
            UFunction::TestFrAct => "testfr_act",
            UFunction::TestFrCon => "testfr_con",
        }}),
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[test]
fn apci_frames_match() {
    check("frames", Some("apci/"), 12, |input| match decode(&unhex(input["apdu"].as_str().expect("apdu"))) {
        Ok(a) => apdu_json(&a),
        Err(_) => json!({"error": "bad_frame"}),
    });
}

fn attribute(a: Attribute) -> String {
    match a {
        Attribute::Value => "value".into(),
        Attribute::Flags => "flags".into(),
        Attribute::Time => "time".into(),
        Attribute::Flag(f) => f.name().to_lowercase(),
    }
}

#[test]
fn every_address_vector_matches() {
    check("addresses", None, 60, |input| {
        let dtype = DType::parse(input["dtype"].as_str().expect("dtype")).expect("a dtype");
        let default_ca = input["default_ca"].as_u64().unwrap_or(1) as u16;
        match parse_address(input["address"].as_str().expect("address"), dtype, default_ca) {
            Err(e) => json!({"error": e.reason.as_str()}),
            Ok(a) => json!({"ca": a.common_address, "ioa": a.ioa,
                "type": a.family.map(family_name), "attribute": attribute(a.attribute)}),
        }
    });
}

/// #215: what the import from KEPServerEX makes of an address is one this driver reads, with the type it gives it.
#[test]
fn the_addresses_the_kepserverex_import_writes_are_read_by_the_driver() {
    use opentag_core::config::dtype_support::kep_code_dtype;
    use opentag_core::config::kep_iec104::{convert, Kep104};
    for kind in ["M_SP", "M_DP", "M_ST", "M_BO", "M_ME_NV", "M_ME_SV", "M_ME_FV", "M_IT"] {
        for sub in ["Value", "CurrentValue", "Timestamp", "CurrentTimestamp", "QualityDesc", "CurrentQualityDesc"] {
            let Kep104::Reads { address, default_type } = convert(&format!("{kind}.700.{sub}")) else {
                assert!(kind == "M_IT" && (sub.starts_with("Current") || sub == "QualityDesc"), "{kind} {sub}");
                continue;
            };
            let (dtype, note) = kep_code_dtype(default_type, "iec104").unwrap();
            assert!(note.is_none(), "{kind} {sub}: {dtype:?}");
            let read = opentag_driver_iec104::address::parse_address(&address, dtype, 3).unwrap();
            assert_eq!((read.common_address, read.ioa), (3, 700), "{address}");
            assert!(read.family.is_some(), "{address}");
        }
    }
}
