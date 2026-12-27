//! Tag groups edited over the API of a real `opentag-engine run` (TAG-15, API-24): a group is renamed while its tags
//! are polled, and after the reload the same tags are polled under their new names; an empty group survives the
//! reload and a restart; a recursive delete takes the tags out of the poll. Simulator only; nothing here can reach a
//! PLC.

use serde_json::{json, Value};

mod common;
use common::{until, Node};

const DEV: &str = "/api/v1/devices/Plant%2FPump1";

fn values(n: &Node) -> Value {
    n.http("GET", &format!("{DEV}/values"), "vera", None).1
}

fn group_paths(n: &Node) -> Vec<String> {
    let (st, list) = n.http("GET", &format!("{DEV}/groups"), "vera", None);
    assert_eq!(st, 200, "{list}");
    list["groups"].as_array().unwrap().iter().map(|g| g["path"].as_str().unwrap().to_string()).collect()
}

#[test]
fn a_renamed_group_keeps_its_tags_polling_under_the_new_names() {
    let mut n = Node::from_init("groupedit");
    n.start();
    assert_eq!(n.change("POST", "/api/v1/channels", Some(&json!({"name": "Plant"}))).0, 201);
    let dev = json!({"name": "Pump1", "driver": "simulator", "host": "sim", "port": 0, "scan_ms": 1000,
        "tags": [{"name": "Level", "address": "SINE(60000, 20, 95)", "dtype": "float32"},
                 {"name": "Pump.Speed", "address": "RAMP(1000, 0, 1450)", "dtype": "float32"},
                 {"name": "Pump.Motor.Temp", "address": "SINE(60000, 30, 80)", "dtype": "float32"}]});
    assert_eq!(n.change("POST", "/api/v1/channels/Plant/devices", Some(&dev)).0, 201);
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    until("the values of the group's tags", 30, || {
        let v = values(&n);
        v["Pump.Speed"]["value"].is_number() && v["Pump.Motor.Temp"]["value"].is_number()
    });
    assert_eq!(group_paths(&n), ["Pump", "Pump.Motor"]);

    // the viewer reads the groups and may not change them
    let spare = json!({"path": "Spare", "description": "for the second pump"});
    let as_viewer = [("If-Match", format!("\"{}\"", n.revision()))];
    assert_eq!(n.try_http("POST", &format!("{DEV}/groups"), Some("vera"), &as_viewer, Some(&spare)).unwrap().0, 403);

    // an empty group with a description, then the rename of the group that is being polled
    assert_eq!(n.change("POST", &format!("{DEV}/groups"), Some(&spare)).0, 201);
    let (st, o) = n.change("PATCH", &format!("{DEV}/groups/Pump"), Some(&json!({"name": "P101"})));
    assert_eq!(
        (st, o["action"].clone(), o["data"]["tags_renamed"].clone()),
        (200, json!("group.rename"), json!(2)),
        "{o}"
    );
    assert_eq!(n.versions()[0].action, "group.rename", "the version before the change is kept");
    // the running node still polls what it loaded, and says a reload is pending
    assert_eq!(n.http("GET", "/api/v1/project/pending", "ada", None).1["pending_reload"], json!(true));
    assert!(values(&n)["Pump.Speed"]["value"].is_number(), "nothing changes in the poll before the reload");

    // the reload: the same tags, polled under the new names; the old names are gone
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    until("the values under the new names", 30, || {
        let v = values(&n);
        v["P101.Speed"]["value"].is_number()
            && v["P101.Motor.Temp"]["value"].is_number()
            && v.get("Pump.Speed").is_none()
            && v.get("Pump.Motor.Temp").is_none()
    });
    assert!(values(&n)["Level"]["value"].is_number(), "the tag outside the group is not disturbed");
    assert_eq!(group_paths(&n), ["P101", "P101.Motor", "Spare"]);
    let (_, one) = n.http("GET", &format!("{DEV}/groups/Spare"), "vera", None);
    assert_eq!(
        (one["group"]["description"].clone(), one["group"]["total_tags"].clone()),
        (json!("for the second pump"), json!(0))
    );

    // a restart runs what is on disk: the new names are polled and the empty group is still there
    n.stop();
    n.start();
    until("the values after a restart", 30, || values(&n)["P101.Speed"]["value"].is_number());
    assert_eq!(group_paths(&n), ["P101", "P101.Motor", "Spare"]);

    // a group that is not empty goes only when the caller says its tags go too; after the reload they are not polled
    assert_eq!(n.change("DELETE", &format!("{DEV}/groups/P101"), None).0, 409);
    let (st, o) = n.change("DELETE", &format!("{DEV}/groups/P101?recursive=true"), None);
    assert_eq!((st, o["data"]["deleted"]["tags"].clone()), (200, json!(2)), "{o}");
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    until("the deleted group's tags to leave the poll", 30, || {
        let v = values(&n);
        v.get("P101.Speed").is_none() && v["Level"]["value"].is_number()
    });
    assert_eq!(group_paths(&n), ["Spare"]);

    // every change is in the audit log, and its hash chain holds
    let actions: Vec<String> = n.audit_lines().iter().filter_map(|l| l["action"].as_str().map(String::from)).collect();
    for a in ["group.create", "group.rename", "group.delete"] {
        assert_eq!(actions.iter().filter(|x| *x == a).count(), 1, "{a} is audited once: {actions:?}");
    }
    assert!(n.audit_verify());
    let on_disk: Value = opentag_core::config::store::project(&n.dir.join("cfg")).unwrap();
    assert_eq!(
        on_disk["channels"][0]["devices"][0]["groups"],
        json!([{"path": "Spare", "description": "for the second pump"}])
    );
}
