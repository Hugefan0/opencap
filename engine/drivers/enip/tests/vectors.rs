//! The `enip/addresses`, `enip/values` and `enip/frames` conformance vectors (tests/conformance/enip/, made by
//! `make_vectors.py`). The frames are built there by a second encoder written from the specification: the driver's encoder
//! must reproduce them exactly and its decoder must read the replies as the vectors say.

use std::path::Path;

use opencap_core::value::Value;
use opencap_driver_enip::address::{parse_enip_address, StringKind, Target};
use opencap_driver_enip::codec::{self, Request};
use opencap_driver_enip::value::decode;
use serde_json::{json, Value as Json};

fn check(area: &str, file: &str, least: usize, run: impl Fn(&Json) -> Json) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/conformance/enip").join(area).join(file);
    let doc: Json = serde_json::from_str(&std::fs::read_to_string(&path).expect("vector file")).expect("json");
    assert_eq!(doc["format"], 1, "{file}: unknown format");
    assert!(doc["area"].as_str().unwrap().starts_with("enip/"));
    let vectors = doc["vectors"].as_array().expect("vectors");
    assert!(vectors.len() >= least, "{file}: only {} vectors", vectors.len());
    let failures: Vec<String> = vectors
        .iter()
        .filter_map(|v| {
            let got = run(&v["input"]);
            (got != v["expected"]).then(|| {
                format!("{file}/{}: {}\n  expected {}\n  got      {got}", v["id"], v["description"], v["expected"])
            })
        })
        .collect();
    assert!(failures.is_empty(), "{} vectors fail:\n{}", failures.len(), failures.join("\n"));
}

fn hex(s: &str) -> Vec<u8> {
    assert!(s.len() % 2 == 0, "{s}");
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex")).collect()
}

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn kind_text(k: Option<StringKind>) -> Json {
    k.map_or(Json::Null, |k| json!(k.as_str()))
}

fn address(input: &Json) -> Json {
    match parse_enip_address(input["address"].as_str().expect("address")) {
        Err(e) => json!({"error": e.reason.as_str()}),
        Ok(a) => {
            // the text opencap writes reads back as the same address
            assert_eq!(parse_enip_address(&a.text()).expect("round trip"), a);
            let mut out =
                json!({"text": a.text(), "offset": a.offset, "bit": a.bit, "text_kind": kind_text(a.text_kind)});
            let extra = match a.target {
                Target::Assembly { instance } => json!({"kind": "assembly", "instance": instance}),
                Target::Attribute { class, instance, attribute } => {
                    json!({"kind": "attribute", "class": class, "instance": instance, "attribute": attribute})
                }
                Target::All { class, instance } => json!({"kind": "all", "class": class, "instance": instance}),
            };
            out.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            out
        }
    }
}

#[test]
fn every_address_vector_matches() {
    check("addresses", "valid.json", 18, address);
    check("addresses", "invalid.json", 20, address);
}

fn value_json(v: &Value) -> Json {
    match v {
        Value::Bool(b) => json!(b),
        Value::Int(i) => json!(i),
        Value::UInt(u) => json!(u),
        Value::Float(f) => json!(f),
        Value::Str(s) => json!(s),
        Value::List(_) => panic!("no lists"),
    }
}

#[test]
fn every_value_vector_matches() {
    check("values", "decode.json", 25, |input| {
        let bytes = hex(input["hex"].as_str().expect("hex"));
        let kind = input.get("text").and_then(Json::as_str).map(|t| match t {
            "string" => StringKind::String,
            "ascii" => StringKind::Ascii,
            _ => StringKind::Short,
        });
        let bit = input.get("bit").and_then(Json::as_u64).map(|b| b as u8);
        let at = input["at"].as_u64().unwrap() as usize;
        match decode(&bytes, input["dtype"].as_str().unwrap(), at, bit, kind) {
            Ok(v) => json!({"value": value_json(&v)}),
            Err(r) => json!({"quality": r.quality.as_str()}),
        }
    });
}

fn context(input: &Json) -> [u8; 8] {
    hex(input["context"].as_str().unwrap()).try_into().unwrap()
}

#[test]
fn the_encoder_reproduces_the_frames_of_the_second_encoder() {
    check("frames", "requests.json", 8, |input| {
        let r = &input["request"];
        let n = |k: &str| r[k].as_u64().unwrap();
        let request = match r["kind"].as_str().unwrap() {
            "register" => Request::RegisterSession,
            "unregister" => Request::UnregisterSession { session: n("session") as u32 },
            "single" => Request::GetAttributeSingle {
                session: n("session") as u32,
                class: n("class") as u16,
                instance: n("instance") as u32,
                attribute: n("attribute") as u16,
            },
            "all" => Request::GetAttributesAll {
                session: n("session") as u32,
                class: n("class") as u16,
                instance: n("instance") as u32,
            },
            other => panic!("{other}"),
        };
        json!({"hex": to_hex(&codec::encode_request(&request, context(input)))})
    });
}

#[test]
fn the_decoder_reads_the_replies_as_the_vectors_say() {
    check("frames", "replies.json", 7, |input| {
        let frame = hex(input["frame"].as_str().unwrap());
        let h = codec::parse_header(&frame).expect("a header");
        assert_eq!(frame.len(), codec::HEADER_LEN + h.length);
        let payload = &frame[codec::HEADER_LEN..];
        match h.command {
            0x65 => match codec::parse_register_reply(&h, payload) {
                Ok(session) => json!({"kind": "register", "session": session}),
                Err(_) => json!({"kind": "register-error"}),
            },
            _ if h.status != 0 => json!({"kind": "encap-error", "status": h.status}),
            _ => {
                let r = codec::parse_rr_reply(payload).expect("a CIP reply");
                let mut out = json!({
                    "kind": "cip", "service": r.service, "status": r.status, "extended": r.extended,
                    "data": to_hex(&r.data)
                });
                if r.service == 0x81 && r.status == 0 {
                    let i = codec::parse_identity(&r.data).expect("identity");
                    out["identity"] = json!({
                        "vendor_id": i.vendor_id, "device_type": i.device_type, "product_code": i.product_code,
                        "revision": i.revision(), "serial": i.serial, "product_name": i.product_name
                    });
                }
                out
            }
        }
    });
}
