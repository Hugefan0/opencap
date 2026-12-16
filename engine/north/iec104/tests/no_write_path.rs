//! ADR-0008: nothing in `opencap-north-iec104` can reach a PLC. A master that sends a command, a set point, a clock
//! synchronisation or a reset gets a negative confirmation (`tests/frames.rs`), and the crate has no way to do more: it
//! depends, directly or not, on no driver crate, not on `opencap-plctag-sys`, not on the serial crate, and not on the
//! `writes` feature of `opencap-core`; its sources name the tag store's reader and never its writer, and the driver
//! trait not at all. The client driver is a dev-dependency: it reads this server in `tests/client.rs` and is not part of
//! a build.

use std::collections::{HashMap, HashSet};
use std::path::Path;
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
        .find(|p| p["name"] == "opencap-north-iec104")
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
    assert!(found.is_empty(), "opencap-north-iec104 must not depend on {found:?}");
    // sanity: the walk reached opencap-core and the codec
    assert!(seen.iter().any(|id| names[id] == "opencap-core"));
    assert!(seen.iter().any(|id| names[id] == "opencap-iec104"));
}

#[test]
fn the_manifest_names_no_driver_in_dependencies_and_never_the_writes_feature() {
    let manifest = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap();
    let code: Vec<&str> = manifest.lines().filter(|l| !l.trim_start().starts_with('#')).collect();
    assert!(!code.iter().any(|l| l.contains("writes")), "the manifest must not enable or define a writes feature");
    assert!(!manifest.contains("[features]"), "this crate has no features, so none can switch a write path on");
    // `[dependencies]` is the section up to the next one
    let deps: Vec<&&str> = code
        .iter()
        .skip_while(|l| l.trim() != "[dependencies]")
        .skip(1)
        .take_while(|l| !l.trim_start().starts_with('['))
        .collect();
    assert!(deps.len() > 5, "the [dependencies] section was not found");
    assert!(!deps.iter().any(|l| l.contains("opencap-driver")), "a driver crate in [dependencies]: {deps:?}");
    // the one driver the tests may use, as a dev-dependency
    let dev: Vec<&&str> = code
        .iter()
        .skip_while(|l| l.trim() != "[dev-dependencies]")
        .skip(1)
        .take_while(|l| !l.trim_start().starts_with('['))
        .filter(|l| l.contains("opencap-driver"))
        .collect();
    assert_eq!(dev.len(), 1);
    assert!(dev[0].starts_with("opencap-driver-iec104 "), "{dev:?}");
}

/// Code only: comments and string contents blanked, test modules dropped.
fn code(src: &str) -> String {
    let src = src.split("#[cfg(test)]").next().unwrap_or(src);
    let mut out = String::new();
    let mut chars = src.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '/' if chars.peek() == Some(&'/') => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '"' => {
                out.push('"');
                while let Some(n) = chars.next() {
                    match n {
                        '\\' => {
                            chars.next();
                        }
                        '"' => break,
                        _ => {}
                    }
                }
                out.push('"');
            }
            c => out.push(c),
        }
    }
    out
}

#[test]
fn the_sources_read_the_store_and_never_write_it_or_name_a_driver() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut checked = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let c = code(&std::fs::read_to_string(&path).unwrap());
        for forbidden in [
            "DeviceWriter",
            "update_indexed",
            ".register(",
            ".unregister(",
            "expire_indexed",
            "opencap_core::driver",
            "opencap_core::write",
            "opencap_driver",
            "opencap_plctag",
            "opencap_serial",
            "WriteService",
            "writes",
        ] {
            assert!(!c.contains(forbidden), "{name} names `{forbidden}`");
        }
        // the store type it names is the reader
        for (at, _) in c.match_indices("TagStore") {
            assert!(c[at..].starts_with("TagStoreReader"), "{name}: `TagStore` that is not the reader");
        }
        checked += 1;
    }
    assert!(checked >= 7, "the sources were not found");
}
