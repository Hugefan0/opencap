//! ADR-0008: nothing in `opencap-north-modbus` can reach a PLC (a client of the Modbus server can only read:
//! device). The crate depends, directly or not, on no driver crate, not on `opencap-plctag-sys`, not on the serial
//! crate, and not on the `writes` feature of `opencap-core`.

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
        .find(|p| p["name"] == "opencap-north-modbus")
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
    };
    let found: Vec<&str> = seen.iter().map(|id| names[id]).filter(|n| forbidden(n)).collect();
    assert!(found.is_empty(), "opencap-north-modbus must not depend on {found:?}");
    // sanity: the walk reached opencap-core
    assert!(seen.iter().any(|id| names[id] == "opencap-core"));
}

#[test]
fn the_manifest_never_names_the_writes_feature() {
    let manifest = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap();
    let code: Vec<&str> = manifest.lines().filter(|l| !l.trim_start().starts_with('#')).collect();
    assert!(!code.iter().any(|l| l.contains("writes")), "the manifest must not enable or define a writes feature");
    assert!(!manifest.contains("[features]"), "this crate has no features, so none can switch a write path on");
}
