//! PLC writes ship in the first release (owner decision, D-420; it amends D-115 and ADR-0008): the cargo feature `writes`
//! is in the engine's default features, so the release binary, the container image and the desktop installers all contain
//! the write path. **Compiled in is not on**: with the default configuration the node answers `enabled: false` and every write
//! route refuses, until the node switch, the device switch, a grant on the tag and a role the grant lists are all present.
//! The first test reads the files that decide what is shipped; the second runs the real binary and adds the layers one by one.

use std::path::Path;

use serde_json::{json, Value};

mod common;
use common::{put, Node};

fn repo(path: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..").join(path).canonicalize().unwrap_or_default();
    std::fs::read_to_string(&p).unwrap_or_default()
}

#[test]
fn every_shipped_build_has_the_write_path_compiled_in() {
    let manifest = repo("engine/crates/opentag-engine/Cargo.toml");
    let default = manifest.lines().find(|l| l.trim_start().starts_with("default =")).expect("a default feature list");
    assert!(default.contains("\"writes\""), "`writes` must be a default feature of the engine: {default}");
    // the three ways a binary is built for users must keep the default features (no `--no-default-features`)
    for (file, needle) in [
        (
            ".github/workflows/release.yml",
            "cargo build --release --locked --manifest-path engine/Cargo.toml -p opentag-engine",
        ),
        (".github/workflows/desktop.yml", "cargo build --locked --release -p opentag-engine"),
        ("Dockerfile", "-p opentag-engine ${FEATURES}"),
    ] {
        let text = repo(file);
        assert!(
            text.contains(needle),
            "{file}: the engine build line changed, re-check that it keeps the default features"
        );
        for line in text.lines().filter(|l| l.contains("-p opentag-engine")) {
            assert!(
                !line.contains("--no-default-features"),
                "{file} builds the engine without its default features: {line}"
            );
        }
    }
    // the Docker image's default build argument adds no feature switch
    assert!(repo("Dockerfile").contains("ARG FEATURES=\"\""));
    // and the release check says out loud what the binary has
    assert!(
        repo(".github/workflows/release.yml").contains("plc writes: built in"),
        "release.yml checks `info` for the write path"
    );
}

fn quickstart_project() -> Value {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../quickstart/config-sim/project.json");
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

/// The quickstart project; the device switch on `Tank1` and a grant on `Setpoint_pct` only when asked for.
fn project(device_switch: bool, grant_roles: Option<Value>) -> Value {
    let mut v = quickstart_project();
    for ch in v["channels"].as_array_mut().unwrap() {
        for dev in ch["devices"].as_array_mut().unwrap() {
            if dev["name"] != "Tank1" {
                continue;
            }
            if device_switch {
                dev["writes"] = json!({"enabled": true, "identity": "none"});
            }
            for tag in dev["tags"].as_array_mut().unwrap() {
                if tag["name"] == "Setpoint_pct" {
                    if let Some(roles) = &grant_roles {
                        tag["write"] = json!({"roles": roles, "interfaces": ["rest"], "min": 0, "max": 100, "max_step": 40, "confirm": "single"});
                    }
                }
            }
        }
    }
    v
}

const TANK: &str = "Water Plant/Tank1";

/// A node whose `node.yaml` has no `writes` section at all: the default configuration.
fn default_node(name: &str, project: Value) -> Node {
    let n = Node::prepare(name, project, false);
    set_writes_section(&n, "");
    assert!(!opentag_core::config::store::node_text(&n.dir.join("cfg")).unwrap().contains("writes"));
    n
}

fn set_writes_section(n: &Node, section: &str) {
    n.cut_yaml("writes");
    n.add_yaml(section);
}

fn reason(r: &(u16, Value)) -> String {
    r.1["reason"].as_str().unwrap_or("").to_string()
}

#[test]
fn a_default_configuration_is_off_and_each_layer_is_needed_before_a_write_is_allowed() {
    // a project that has everything a project can say: the device switch and a grant for operators and admins
    let mut n = default_node("release-default", project(true, Some(json!(["operator", "admin"]))));
    n.start();
    let ask = |n: &Node, who: &str, key: &str| n.request(who, key, TANK, "Setpoint_pct", json!(75));

    // 1. no `writes` section: built, and off
    let who = n.http("GET", "/api/v1/whoami", "olga", None).1["writes"].clone();
    assert_eq!(who["built"], json!(true), "the release has the write path");
    assert_eq!(
        (who["enabled"].clone(), who["can_write"].clone(), who["kill_switch"].clone()),
        (json!(false), json!(false), json!(false))
    );
    let st = n.http("GET", "/api/v1/writes/status", "vera", None).1;
    assert_eq!((st["built"].clone(), st["enabled"].clone()), (json!(true), json!(false)));
    assert_eq!(n.http("GET", "/api/v1/about", "vera", None).1["writes_built"], json!(true));
    for (who, key) in [("olga", "d1"), ("ada", "d2")] {
        let r = ask(&n, who, key);
        assert_eq!((r.0, reason(&r)), (403, "write.node_disabled".into()), "{who}: {:?}", r.1);
    }
    let r =
        n.http("POST", "/api/v1/writes/maintenance", "ada", Some(&json!({"device": TANK, "hours": 1, "reason": "x"})));
    assert_eq!((r.0, reason(&r)), (403, "write.node_disabled".into()));
    assert_eq!(n.http("POST", "/api/v1/writes/w_none/approve", "ada", None).0, 409, "nothing to approve");
    assert_eq!(
        n.http("POST", "/api/v1/writes/w_none/confirm", "olga", Some(&json!({"token": "x", "value": 1}))).0,
        409
    );
    assert_eq!(n.value(TANK, "Setpoint_pct"), json!(70.0));

    // 2. the node switch on but no interface listed, while a grant lists `rest`: the configuration is refused at start-up
    n.stop();
    set_writes_section(&n, "writes:\n  enabled: true\n  interfaces: []\n");
    let (code, text) = n.cli(&["check"]);
    assert_ne!(code, 0, "a grant for an interface the node does not list must not load");
    assert!(text.contains("writes.interfaces"), "{text}");

    // 3. node switch and interface, but the device has no `writes` switch
    n.stop();
    put(&n.dir.join("cfg"), "project.json", project(false, Some(json!(["operator", "admin"]))).to_string());
    set_writes_section(&n, "writes:\n  enabled: true\n  interfaces: [rest]\n");
    n.start();
    let r = ask(&n, "olga", "d4");
    assert_eq!((r.0, reason(&r)), (403, "write.device_disabled".into()), "{:?}", r.1);

    // 4. the device switch, but no grant on the tag
    n.stop();
    put(&n.dir.join("cfg"), "project.json", project(true, None).to_string());
    n.start();
    let r = ask(&n, "olga", "d5");
    assert_eq!((r.0, reason(&r)), (403, "write.no_grant".into()), "{:?}", r.1);

    // 5. a grant, but for admins only: an operator is refused, a viewer never writes
    n.stop();
    put(&n.dir.join("cfg"), "project.json", project(true, Some(json!(["admin"]))).to_string());
    n.start();
    let r = ask(&n, "olga", "d6");
    assert_eq!((r.0, reason(&r)), (403, "write.role".into()), "{:?}", r.1);
    assert_eq!(ask(&n, "vera", "d7").0, 403, "a viewer cannot write");
    assert_eq!(n.value(TANK, "Setpoint_pct"), json!(70.0), "nothing was written by any refusal");

    // 6. everything present: the grant lists the role. The request now gets a preview, and the confirmation writes
    n.stop();
    put(&n.dir.join("cfg"), "project.json", project(true, Some(json!(["operator", "admin"]))).to_string());
    n.start();
    let who = n.http("GET", "/api/v1/whoami", "olga", None).1["writes"].clone();
    assert_eq!((who["enabled"].clone(), who["can_write"].clone()), (json!(true), json!(true)));
    let (code, p) = ask(&n, "olga", "d8");
    assert_eq!((code, p["state"].clone()), (200, json!("previewed")), "{p}");
    assert_eq!(n.value(TANK, "Setpoint_pct"), json!(70.0), "a preview writes nothing");
    let (id, token) = (p["request_id"].as_str().unwrap().to_string(), p["token"].as_str().unwrap().to_string());
    let (code, done) =
        n.http("POST", &format!("/api/v1/writes/{id}/confirm"), "olga", Some(&json!({"token": token, "value": 75})));
    assert_eq!((code, done["state"].clone()), (200, json!("written")), "{done}");
    assert_eq!(n.value(TANK, "Setpoint_pct"), json!(75.0));
    assert!(n.audit_verify());
}
