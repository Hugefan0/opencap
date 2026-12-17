//! ADR-0008: nothing in `opencap-north-dnp3` can reach a PLC, a driver or the tag store's write side (a master of the
//! DNP3 outstation can only read). The crate depends, directly or not, on no driver crate (the master driver is a
//! dev-dependency of its tests only), not on `opencap-plctag-sys`, not on the serial crate, and not on the `writes`
//! feature of `opencap-core`; and its sources name nothing with which a tag could be written.

use std::collections::{HashMap, HashSet};
use std::process::Command;

use serde_json::Value;

fn metadata() -> Value {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let out = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--locked", "--manifest-path"])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml"))
        .output()
        .expect("cargo metadata runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).expect("metadata is JSON")
}

#[test]
fn no_driver_serial_or_ffi_crate_in_the_dependency_tree() {
    let m = metadata();
    let names: HashMap<&str, &str> = m["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["id"].as_str().unwrap(), p["name"].as_str().unwrap()))
        .collect();
    let nodes: HashMap<&str, &Value> =
        m["resolve"]["nodes"].as_array().unwrap().iter().map(|n| (n["id"].as_str().unwrap(), n)).collect();
    let root = m["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "opencap-north-dnp3")
        .expect("the crate is in the workspace");
    let mut seen: HashSet<&str> = HashSet::new();
    let mut stack = vec![root["id"].as_str().unwrap()];
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        for dep in nodes[id]["deps"].as_array().unwrap() {
            // normal dependencies only: a dev-dependency does not reach a release build
            let normal = dep["dep_kinds"].as_array().unwrap().iter().any(|k| k["kind"].is_null());
            if normal {
                stack.push(dep["pkg"].as_str().unwrap());
            }
        }
    }
    let forbidden = |n: &str| {
        n.starts_with("opencap-driver-")
            || n == "opencap-drivers"
            || n == "opencap-plctag-sys"
            || n == "opencap-serial"
            || n == "opencap-ab-server"
            || n == "opencap-testkit"
    };
    let found: Vec<&str> = seen.iter().map(|id| names[id]).filter(|n| forbidden(n)).collect();
    assert!(found.is_empty(), "opencap-north-dnp3 must not depend on {found:?}");
    // sanity: the walk reached opencap-core and the codec
    assert!(seen.iter().any(|id| names[id] == "opencap-core"));
    assert!(seen.iter().any(|id| names[id] == "opencap-dnp3"));
}

#[test]
fn the_manifest_never_names_the_writes_feature() {
    let manifest = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap();
    let code: Vec<&str> = manifest.lines().filter(|l| !l.trim_start().starts_with('#')).collect();
    assert!(!code.iter().any(|l| l.contains("writes")), "the manifest must not enable or define a writes feature");
    assert!(!manifest.contains("[features]"), "this crate has no features, so none can switch a write path on");
    // the driver is a dev-dependency, below the [dev-dependencies] header and nowhere else
    let at = manifest.find("[dev-dependencies]").expect("dev-dependencies");
    let (normal, dev) = manifest.split_at(at);
    assert!(!normal.lines().filter(|l| !l.trim_start().starts_with('#')).any(|l| l.contains("opencap-driver")));
    assert!(dev.contains("opencap-driver-dnp3"));
}

/// The source of the crate without comments (a line comment ends the line; the sources have no `//` in a string).
fn sources() -> Vec<(String, String)> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "rs") {
            let text = std::fs::read_to_string(&path).unwrap();
            let code: String = text.lines().map(|l| l.split("//").next().unwrap_or("")).collect::<Vec<_>>().join("\n");
            out.push((path.file_name().unwrap().to_string_lossy().into_owned(), code));
        }
    }
    assert!(out.len() >= 7);
    out
}

#[test]
fn the_sources_name_nothing_with_which_a_tag_or_a_device_could_be_written() {
    let forbidden = [
        "DeviceWriter",
        "TagStore::",
        "TagStore {",
        ".register(",
        "opencap_core::driver",
        "opencap_core::push",
        "PushSink",
        "opencap_core::config::grants",
        "opencap_drivers",
        "opencap_driver_",
        "opencap_serial",
        "plctag",
        "writes",
        "DemandReader",
        "demand",
    ];
    for (file, code) in sources() {
        for word in forbidden {
            assert!(!code.contains(word), "src/{file} names {word:?}");
        }
    }
}

#[test]
fn the_only_thing_a_session_can_read_is_one_value_by_name() {
    // `TagSource` is the whole of what the application layer is given: one method, `get`, and it takes `&self`
    let session = sources().into_iter().find(|(f, _)| f == "session.rs").unwrap().1;
    let at = session.find("pub trait TagSource").expect("the trait");
    let block = &session[at..at + session[at..].find("\n}\n").unwrap()];
    assert_eq!(block.matches("fn ").count(), 1, "{block}");
    assert!(block.contains("fn get(&self"));
}
