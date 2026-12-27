//! RFC 0003 phase R3: the standby copies the project of the active node. Two real `opentag-engine run` processes with
//! different projects at the start (unit ids 1 and 2 on a Modbus slave that logs who asked): the standby ends with the active
//! node's project, follows an edit made through the active node's API, refuses an edit of its own, keeps its running project
//! when it is sent one that does not load, and after a takeover polls with the **copied** project (unit id 1).

#![cfg(unix)]

use opentag_testkit::ModbusSlave;
use serde_json::{json, Value};

mod common;
use common::pair::{modbus_project, polls, role, start, status, Member};
use common::{free_port, put, until, Node};

fn project_file(n: &Node) -> String {
    opentag_core::config::store::text(&n.dir.join("cfg"), "project.json").unwrap()
}

fn tag_names(n: &Node) -> Vec<String> {
    let (_, v) = n.http("GET", "/api/v1/devices/Plant%2FPLC1", "vera", None);
    let _ = v;
    let p: Value = serde_json::from_str(&project_file(n)).unwrap();
    let mut names = Vec::new();
    for c in p["channels"].as_array().unwrap() {
        for d in c["devices"].as_array().unwrap() {
            for t in d["tags"].as_array().unwrap() {
                names.push(format!("{}/{}", c["name"].as_str().unwrap(), t["name"].as_str().unwrap()));
            }
        }
    }
    names.sort();
    names
}

#[test]
fn the_standby_copies_the_project_of_the_active_follows_its_edits_and_refuses_its_own() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let slave = rt.block_on(ModbusSlave::start()).unwrap();
    let modbus = slave.addr().port();
    let (pa, pb) = (free_port(), free_port());
    // different projects at the start: a has unit 1 and the tag LEVEL, b has unit 2 and the tag OTHER
    let (project, other) = (modbus_project(modbus, 1, "LEVEL"), modbus_project(modbus, 2, "OTHER"));
    let mut a = Member { project, listen: pa, peer: pb, ..Default::default() }.prepare("sync-a");
    let mut b = Member { project: other, primary: false, listen: pb, peer: pa, ..Default::default() }.prepare("sync-b");
    start(&mut a, &mut b);

    // the standby has the active node's project: the same files, the same revision, its old one kept aside
    until("b to have a's project", 20, || project_file(&a) == project_file(&b));
    assert_eq!(tag_names(&b), ["Plant/LEVEL"]);
    let versions = opentag_core::config::store::versions(&b.dir.join("cfg"), None, 9).unwrap();
    assert_eq!(versions[0].action, "pair.project_synced");
    assert!(versions.len() >= 2, "b's own project can be had back");
    until("equal revisions", 10, || {
        let (sa, sb) = (status(&a), status(&b));
        sa["project_rev"].is_string() && sa["project_rev"] == sb["project_rev"]
    });
    assert!(status(&b)["project_syncs"].as_u64().unwrap() >= 1, "{}", status(&b));
    assert!(status(&b)["project_synced_at"].is_string());
    assert!(status(&b)["project_sync_error"].is_null());
    assert_eq!(status(&a)["project_syncs"], json!(0), "the active node copies nothing");
    assert!(polls(&slave, 2).is_empty(), "the standby never polled, with its own project or the copy");

    // an edit through the active node's API reaches the standby
    let (code, body) = a.change("POST", "/api/v1/channels", Some(&json!({"name": "Extra", "devices": []})));
    assert_eq!(code, 201, "{body}");
    until("b to follow the edit", 20, || project_file(&a) == project_file(&b) && project_file(&b).contains("Extra"));

    // and the standby refuses an edit of its own, saying where to make it
    let (code, body) = b.change("POST", "/api/v1/channels", Some(&json!({"name": "Mine", "devices": []})));
    assert_eq!(code, 409, "{body}");
    assert!(body["detail"].as_str().unwrap().contains("127.0.0.1"), "it names the active node: {body}");
    assert!(!project_file(&b).contains("Mine"));
    // a per-node control is not an edit: a standby can still read, reload and look at its outboxes
    assert_eq!(b.try_http("POST", "/api/v1/reload", Some("ada"), &[], None).unwrap().0, 200);
    assert_eq!(b.try_http("GET", "/api/v1/project", Some("vera"), &[], None).unwrap().0, 200);

    // a project that does not load on the standby is refused and the one that runs stays: the active node's
    // project.json is made unloadable (its own running copy is untouched)
    let before = project_file(&b);
    let mut broken: Value = serde_json::from_str(&project_file(&a)).unwrap();
    broken["channels"][0]["devices"][0]["driver"] = json!("no_such_driver");
    put(&a.dir.join("cfg"), "project.json", broken.to_string());
    until("b to report the refusal", 20, || status(&b)["project_sync_error"].is_string());
    assert_eq!(project_file(&b), before, "a project that does not load never replaces the one that runs");
    assert_eq!(role(&b), "standby");
    // the active node's project is repaired: b follows again and the error clears
    put(&a.dir.join("cfg"), "project.json", before.clone());
    until("b to be clean again", 40, || {
        status(&b)["project_sync_error"].is_null() && status(&b)["project_rev"] == status(&a)["project_rev"]
    });

    // the active node dies: b takes over and polls with the COPIED project: unit id 1, not its own 2
    a.stop();
    until("b to take over", 20, || role(&b) == "active");
    until("b to poll", 10, || !polls(&slave, 1).is_empty());
    assert!(polls(&slave, 2).is_empty(), "b polls with the copied project (unit 1), not its own");
    // a returns: it stands by and now copies from b (same project, nothing to do), and edits go to b
    a.start();
    until("a to stand by", 20, || role(&a) == "standby");
    let (code, _) = b.change("POST", "/api/v1/channels", Some(&json!({"name": "FromB", "devices": []})));
    assert_eq!(code, 201, "the new active node takes edits");
    until("a to follow b", 20, || project_file(&a).contains("FromB"));
}
