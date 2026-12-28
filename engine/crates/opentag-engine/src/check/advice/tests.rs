//! The vectors in `tests/conformance/check`: a configuration and the hints it gets.

use super::super::{check_report, run_check};
use super::*;

/// The vectors leave out the id and the channel of a device, which follow from where it is.
fn dir_of(name: &str, node: &Value, channels: &Value) -> std::path::PathBuf {
    let mut channels = channels.clone();
    for channel in channels.as_array_mut().unwrap() {
        let of = channel["name"].as_str().unwrap().to_string();
        for d in channel["devices"].as_array_mut().unwrap() {
            d["id"] = json!(format!("{of}/{}", d["name"].as_str().unwrap()));
            d["channel"] = json!(of);
        }
    }
    let dir = std::env::temp_dir().join(format!("opentag-advice-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("node.yaml"), node.to_string()).unwrap();
    std::fs::write(dir.join("project.json"), json!({"version": 2, "channels": channels}).to_string()).unwrap();
    dir
}

#[test]
fn every_vector_gets_the_hints_it_names_in_the_report_and_in_the_text() {
    let vectors = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../tests/conformance/check");
    let factory = opentag_drivers::default_factory();
    let mut seen = 0;
    for file in std::fs::read_dir(vectors).unwrap().map(|f| f.unwrap().path()) {
        let name = file.file_stem().unwrap().to_string_lossy().to_string();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        let dir = dir_of(&name, &v["node"], &v["channels"]);
        let report = check_report(&dir, None, false, &factory);
        assert_eq!(report["ok"], true, "{name}: {report}");
        assert_eq!(report["hints"], v["hints"], "{name}: {:#}", report["hints"]);
        let (mut out, mut errs) = (Vec::new(), Vec::new());
        assert_eq!(run_check(&dir, None, false, &factory, &mut |l| out.push(l), &mut |l| errs.push(l)), 0, "{errs:?}");
        for hint in v["hints"].as_array().unwrap() {
            let line = format!("HINT: {}", hint["text"].as_str().unwrap());
            assert!(out.contains(&line), "{name}: no line {line} in {out:?}");
        }
        assert_eq!(out.iter().filter(|l| l.starts_with("HINT: ")).count(), v["hints"].as_array().unwrap().len());
        std::fs::remove_dir_all(&dir).unwrap();
        seen += 1;
    }
    assert!(seen >= 5, "the vectors were not found");
}

/// The others of an endpoint are in other channels, so a check of one channel looks at them too.
#[test]
fn the_check_of_one_channel_still_says_with_whom_it_shares_an_endpoint() {
    let file = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../tests/conformance/check/shared_endpoint.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    let dir = dir_of("one-site", &v["node"], &v["channels"]);
    let report = check_report(&dir, Some("B"), false, &opentag_drivers::default_factory());
    let hints = report["hints"].as_array().unwrap();
    assert_eq!(hints.len(), 1, "{report}");
    assert_eq!(hints[0]["channels"], json!(["A", "B"]));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The hint promises that the channel has time for the rest: the project with the moves made has no such hint any more.
#[test]
fn a_project_that_follows_the_hint_is_no_longer_overloaded() {
    let device = |name: &str, last: usize, n: usize| {
        let tags: Vec<Value> = (0..n)
            .map(|i| json!({"name": format!("T{i}"), "address": (400_001 + i * 200).to_string(), "dtype": "int16"}))
            .collect();
        json!({"name": name, "driver": "modbus_tcp", "host": format!("192.0.2.{last}"), "port": 502, "scan_ms": 1000, "tags": tags})
    };
    let devices: Vec<Value> = (1..=12).map(|i| device(&format!("D{i}"), i, 1 + i % 5)).collect();
    let node = json!({"instance": "t", "check": {"est_rtt_ms": 70}});
    let factory = opentag_drivers::default_factory();
    let dir = dir_of("before", &node, &json!([{"name": "A", "devices": devices}]));
    let before = check_report(&dir, None, false, &factory);
    std::fs::remove_dir_all(&dir).unwrap();
    let moves = before["hints"][0]["move"].as_array().unwrap();
    assert!(!moves.is_empty(), "{before}");

    let gone: Vec<&str> = moves.iter().map(|m| m["devices"][0].as_str().unwrap().split_once('/').unwrap().1).collect();
    let (moved, stay): (Vec<Value>, Vec<Value>) =
        devices.into_iter().partition(|d| gone.contains(&d["name"].as_str().unwrap()));
    let mut channels = vec![json!({"name": "A", "devices": stay})];
    channels.extend(
        moved.into_iter().map(|d| json!({"name": format!("Own {}", d["name"].as_str().unwrap()), "devices": [d]})),
    );
    let dir = dir_of("after", &node, &json!(channels));
    let after = check_report(&dir, None, false, &factory);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!((&after["hints"], &after["overloaded"]), (&json!([]), &json!([])), "{after}");
    assert_eq!(after["channels"][0]["load"], before["hints"][0]["load_after"]);
}
