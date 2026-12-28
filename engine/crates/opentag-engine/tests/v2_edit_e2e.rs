//! A project v2 made by `opentag-engine init`, edited over the API of a real `opentag-engine run` (D-417): create a
//! channel, a device and tags, edit and delete them, reload, restart, and see the simulator's values flow. Simulator
//! only; nothing here can reach a PLC.

use serde_json::{json, Value};

mod common;
use common::{until, Node};
use opentag_core::config::store;

const DEV: &str = "Plant/Pump1";

fn values(n: &Node) -> Value {
    n.http("GET", "/api/v1/devices/Plant%2FPump1/values", "vera", None).1
}

#[test]
fn a_fresh_project_v2_is_built_edited_restarted_and_polled_over_the_api() {
    let mut n = Node::from_init("v2edit");
    let project = n.dir.join("cfg");
    n.start();

    // the admin may change the configuration, the viewer may not
    let (_, me) = n.http("GET", "/api/v1/whoami", "ada", None);
    assert_eq!((me["config_writable"].clone(), me["streams_writable"].clone()), (json!(true), json!(true)), "{me}");
    assert_eq!(n.http("GET", "/api/v1/whoami", "vera", None).1["config_writable"], json!(false));

    // a change needs the revision (428), a wrong one is refused (412), a bad body is a 422 that writes nothing
    let chan = json!({"name": "Plant"});
    assert_eq!(n.http("POST", "/api/v1/channels", "ada", Some(&chan)).0, 428);
    let stale = [("If-Match", "\"0000\"".to_string())];
    assert_eq!(n.try_http("POST", "/api/v1/channels", Some("ada"), &stale, Some(&chan)).unwrap().0, 412);
    let before = store::project(&project).unwrap();
    assert_eq!(n.change("POST", "/api/v1/channels", Some(&json!({"name": ""}))).0, 422);
    assert_eq!(store::project(&project).unwrap(), before, "nothing is written when a change is refused");

    // channel, device, tags
    let (st, c) = n.change("POST", "/api/v1/channels", Some(&chan));
    assert_eq!((st, c["files"].clone()), (201, json!(["project.json"])), "{c}");
    let dev = json!({"name": "Pump1", "driver": "simulator", "host": "sim", "port": 0, "scan_ms": 1000,
        "tags": [{"name": "Level", "address": "SINE(60000, 20, 95)", "dtype": "float32"}]});
    let (st, c) = n.change("POST", "/api/v1/channels/Plant/devices", Some(&dev));
    assert_eq!((st, c["data"]["id"].clone()), (201, json!(DEV)), "{c}");
    let tag = json!({"name": "Speed", "address": "RAMP(1000, 0, 1450)", "dtype": "float32"});
    assert_eq!(n.change("POST", "/api/v1/devices/Plant%2FPump1/tags", Some(&tag)).0, 201);
    assert_eq!(n.versions()[0].action, "tag.create", "the version before the change is kept");

    // the running node says a reload is pending; the reload brings the device in
    assert_eq!(n.http("GET", "/api/v1/project/pending", "ada", None).1["pending_reload"], json!(true));
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    until("the simulator's values", 30, || values(&n)["Level"]["value"].is_number());
    assert_eq!(n.http("GET", "/api/v1/project/pending", "ada", None).1["pending_reload"], json!(false));

    // edit a tag and a device field, then delete a tag
    assert_eq!(
        n.change("PATCH", "/api/v1/devices/Plant%2FPump1/tags/Speed", Some(&json!({"address": "RAMP(500, 0, 900)"}))).0,
        200
    );
    assert_eq!(n.change("PATCH", "/api/v1/devices/Plant%2FPump1", Some(&json!({"scan_ms": 2000}))).0, 200);
    assert_eq!(n.change("DELETE", "/api/v1/devices/Plant%2FPump1/tags/Speed", None).0, 200);
    let on_disk: Value = store::project(&project).unwrap();
    let tags = on_disk["channels"][0]["devices"][0]["tags"].as_array().unwrap();
    assert_eq!(tags.iter().map(|t| t["name"].clone()).collect::<Vec<_>>(), [json!("Level")]);
    assert_eq!(on_disk["channels"][0]["devices"][0]["scan_ms"], json!(2000));
    assert!(!n.dir.join("cfg/devices.json").exists(), "no v1 file appears");

    // a restart runs what is on disk: the value still flows
    n.stop();
    n.start();
    until("the values after a restart", 30, || values(&n)["Level"]["value"].is_number());

    // every change is in the audit log, and its hash chain holds
    let actions: Vec<String> = n.audit_lines().iter().filter_map(|l| l["action"].as_str().map(String::from)).collect();
    for a in ["channel.create", "device.create", "tag.create", "tag.update", "device.update", "tag.delete"] {
        assert!(actions.iter().any(|x| x == a), "{a} is audited: {actions:?}");
    }
    assert!(n.audit_verify());

    // delete the device and the channel
    assert_eq!(n.change("DELETE", "/api/v1/devices/Plant%2FPump1", None).0, 200);
    assert_eq!(n.change("DELETE", "/api/v1/channels/Plant", None).0, 200);
    let on_disk: Value = store::project(&project).unwrap();
    assert_eq!(on_disk["channels"], json!([]));
    assert_eq!(on_disk["version"], json!(2));
}

/// #121: what `init` makes runs as it is, and a folder without a configuration is refused with the way to make one.
#[test]
fn an_empty_project_starts_and_a_missing_one_names_init() {
    let mut n = Node::from_init("empty");
    n.start();
    let (status, health) = n.http("GET", "/health", "vera", None);
    assert_eq!((status, &health["channels"], &health["devices"]["ok"]), (200, &json!(0), &json!(0)), "{health}");
    assert_eq!(n.http("GET", "/api/v1/channels", "vera", None).0, 200);
    let page = n.try_http("GET", "/ui/", None, &[], None).unwrap();
    assert_eq!(page.0, 200, "the web UI is up");
    let (_, report) = n.http("GET", "/api/v1/project/validate", "ada", None);
    assert_eq!((&report["ok"], &report["hints"]), (&json!(true), &json!([])), "{report}");

    let nothing = n.dir.join("nothing");
    std::fs::create_dir_all(&nothing).unwrap();
    let run = std::process::Command::new(common::ENGINE).args(["run", "--config"]).arg(&nothing).output().unwrap();
    let said = String::from_utf8_lossy(&run.stderr).to_string() + &String::from_utf8_lossy(&run.stdout);
    assert!(!run.status.success() && said.contains("opentag-engine init"), "{said}");
}
