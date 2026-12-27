//! The tag groups of a device over HTTP (TAG-15, API-24): list, read, create, describe, rename or move, delete, with
//! the rules of the config writes (roles, `If-Match`, the audit entry) and what happens to the rest of the project
//! when the tags of a group get new names. The engine is faked here; `opentag-engine/tests/group_edit_e2e.rs` runs
//! a rename against a real one.

use std::sync::Arc;

use opentag_api::EngineView;
use opentag_core::config::load_config;
use serde_json::{json, Value};

use crate::client::{put_document, revision, Api, Dir, ADMIN, OPERATOR, VIEWER};

/// A device that is "polled": `GET …/values` answers, so a group named `values` can be told from it.
struct Polled;

impl EngineView for Polled {
    fn device_values(&self, _: &str) -> Option<Value> {
        Some(json!({"LEVEL": {"value": 1}}))
    }
}

const DEV: &str = "/api/v1/devices/Plant A/PLC1";

fn project() -> Value {
    let stream = |id: &str, include: Value| {
        json!({"id": id, "select": {"include": include}, "trigger": {"kind": "on_change"},
               "shape": {"kind": "template", "content_type": "json", "template": "{\"v\":{{value | json}}}"},
               "sink": {"type": "mqtt", "connection": "broker", "topic": "t/{{device.name | slug}}"}})
    };
    json!({"version": 2, "revision": 1, "channels": [{"name": "Plant A", "devices": [
        {"id": "Plant A/PLC1", "channel": "Plant A", "name": "PLC1", "driver": "simulator", "host": "192.0.2.1", "port": 1,
         "tags": [{"name": "LEVEL", "address": "1", "dtype": "float32"},
                  {"name": "Pump.Speed", "address": "2", "dtype": "float32", "description": "rpm"},
                  {"name": "Pump.Run", "address": "3", "dtype": "bool"},
                  {"name": "Pump.Motor.Temp", "address": "4", "dtype": "float32"},
                  {"name": "Valve.Open", "address": "5", "dtype": "bool"}]},
        {"id": "Plant A/groups", "channel": "Plant A", "name": "groups", "driver": "simulator", "host": "192.0.2.2", "port": 1,
         "tags": [{"name": "X", "address": "1", "dtype": "float32"}]}]}],
    "alarms": [{"id": "pump-run", "tag": "Plant A/PLC1/Pump.Run", "type": "digital", "state": true}],
    "derived": [{"id": "d1", "path": "Derived/Calc/A", "dtype": "float64",
                 "inputs": {"a": "Plant A/PLC1/Pump.Speed"}, "expression": "a * 2"}],
    "streams": [stream("exact", json!(["Plant A/PLC1/Pump.*", "group:Plant A/PLC1/Pump"])),
                stream("wide", json!(["Plant A/**"]))],
    "log_groups": [{"id": "pumps", "select": {"include": ["Plant A/PLC1/Pump.Speed"]},
                    "trigger": {"kind": "interval", "every_ms": 1000}, "destination": "files", "table": "pumps",
                    "layout": "wide", "columns": {"Plant A/PLC1/Pump.Speed": "speed"}}]})
}

const NODE: &str = "instance: t
connections:
  broker: {type: mqtt, host: 192.0.2.31}
logger:
  destinations:
    files: {type: csv, directory: data/logs}
";

fn setup() -> (Dir, Api) {
    let d = Dir::with_project(&project(), NODE);
    load_config(&d).expect("the fixture project loads");
    let a = Api::of(Arc::new(Polled), &d);
    (d, a)
}

fn tag_names(d: &Dir) -> Vec<String> {
    let project = d.project();
    let tags = project["channels"][0]["devices"][0]["tags"].as_array().unwrap();
    tags.iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
}

/// Where the lines of a refusal point.
fn places(refused: &Value) -> Vec<String> {
    refused["detail"].as_array().unwrap().iter().map(|e| e["loc"].to_string()).collect()
}

#[tokio::test]
async fn groups_are_listed_read_and_created_with_the_rules_of_config_writes() {
    let (d, a) = setup();
    let path = format!("{DEV}/groups");
    let list = a.read(&path).await;
    assert_eq!(list["total"], 3);
    let paths: Vec<&str> = list["groups"].as_array().unwrap().iter().map(|g| g["path"].as_str().unwrap()).collect();
    assert_eq!(paths, ["Pump", "Pump.Motor", "Valve"]);
    assert_eq!(
        list["groups"][0],
        json!({"path": "Pump", "name": "Pump", "parent": "", "explicit": false, "tags": 2, "total_tags": 3, "groups": 1,
               "enabled": true, "effective_enabled": true})
    );
    let rev = revision(&list);
    // the list takes the collection parameters
    let sorted = a.read(&format!("{path}?sort=total_tags&order=desc&limit=1")).await;
    assert_eq!((sorted["groups"][0]["path"].clone(), sorted["total"].clone()), (json!("Pump"), json!(3)));
    assert_eq!(a.read(&format!("{path}?q=motor")).await["total"], 1);
    a.get(&format!("{path}?sort=nope")).by(VIEWER).await.expect(422);
    // one group, with the revision as its ETag
    let one = a.get(&format!("{path}/Pump.Motor")).by(VIEWER).await;
    assert_eq!(one.header("ETag"), format!("\"{rev}\""));
    assert_eq!(one.expect(200)["group"]["parent"], "Pump");
    a.get(&format!("{path}/Nope")).by(VIEWER).await.expect(404);
    a.get("/api/v1/devices/Plant A/Nope/groups").by(VIEWER).await.expect(404);

    // roles and the revision
    let new = json!({"name": "Spare", "parent": "Pump", "description": "for pump 2"});
    for who in [OPERATOR, VIEWER] {
        a.post(&path).by(who).at(&rev).json(new.clone()).await.expect(403);
        let one = format!("{path}/Pump");
        a.patch(&one).by(who).at(&rev).json(json!({"name": "P"})).await.expect(403);
        a.delete(&one).by(who).at(&rev).await.expect(403);
    }
    a.post(&path).by(ADMIN).json(new.clone()).await.expect(428);
    a.post(&path).by(ADMIN).at("0000").json(new.clone()).await.expect(412);
    assert_eq!(tag_names(&d).len(), 5);
    assert!(d.audited().iter().all(|l| !l["action"].as_str().unwrap_or("").starts_with("group.")));

    let made = a.post(&path).by(ADMIN).at(&rev).json(new.clone()).await;
    let etag = made.header("ETag").to_string();
    let made = made.expect(201);
    assert_eq!((&made["action"], &made["target"]), (&json!("group.create"), &json!("Plant A/PLC1#Pump.Spare")));
    assert_eq!(made["data"]["group"]["description"], "for pump 2");
    assert_eq!(etag, format!("\"{}\"", revision(&made)));
    // the empty group is in the list, in the device and in the file
    assert_eq!(a.read(&path).await["total"], 4);
    assert_eq!(a.read(DEV).await["device"]["groups"], json!([{"path": "Pump.Spare", "description": "for pump 2"}]));
    assert_eq!(
        d.project()["channels"][0]["devices"][0]["groups"],
        json!([{"path": "Pump.Spare", "description": "for pump 2"}])
    );
    // what is refused, and how
    a.edit("POST", &path, new).await.expect(409);
    a.edit("POST", &path, json!({"path": "LEVEL"})).await.expect(409);
    let bad = a.edit("POST", &path, json!({"path": "_System"})).await.expect(422);
    assert_eq!(bad["detail"][0]["loc"], json!(["path"]));
    a.edit("POST", &path, json!({"path": "A", "colour": "red"})).await.expect(422);
    // a body that is not JSON
    a.post(&path).by(ADMIN).at(&rev).await.expect(422);
    // a group itself takes no POST and no PUT; the collection takes no PATCH
    a.post(&format!("{path}/Pump")).by(ADMIN).at(&rev).json(json!({})).await.expect(405);
    a.put(&format!("{path}/Pump")).by(ADMIN).at(&rev).json(json!({})).await.expect(405);
    a.patch(&path).by(ADMIN).at(&rev).json(json!({})).await.expect(405);

    // the description: PATCH sets and clears it
    let o = a.edit("PATCH", &format!("{path}/Valve"), json!({"description": "inlet"})).await.expect(200);
    assert_eq!((o["action"].clone(), o["data"]["group"]["explicit"].clone()), (json!("group.update"), json!(true)));
    assert_eq!(a.read(&format!("{path}/Valve")).await["group"]["description"], "inlet");
    a.edit("PATCH", &format!("{path}/Valve"), json!({"description": null})).await.expect(200);
    assert!(a.read(&format!("{path}/Valve")).await["group"].get("description").is_none());
    let log = d.audited();
    let entries: Vec<_> = log.iter().map(|l| [&l["who"], &l["action"], &l["target"]]).collect();
    assert_eq!(
        json!(entries),
        json!([
            ["boss", "group.create", "Plant A/PLC1#Pump.Spare"],
            ["boss", "group.update", "Plant A/PLC1#Valve"],
            ["boss", "group.update", "Plant A/PLC1#Valve"],
        ])
    );
}

#[tokio::test]
async fn a_rename_takes_the_tags_and_what_names_them_along_in_one_change() {
    let (d, a) = setup();
    let before = a.revision().await;
    let o = a.edit("PATCH", &format!("{DEV}/groups/Pump"), json!({"name": "P101"})).await.expect(200);
    assert_eq!((o["action"].clone(), o["target"].clone()), (json!("group.rename"), json!("Plant A/PLC1#Pump")));
    assert_ne!(revision(&o), before);
    assert_eq!(o["data"]["tags_renamed"], 3);
    assert_eq!(o["data"]["group"]["path"], "P101");
    assert_eq!(tag_names(&d), ["LEVEL", "P101.Speed", "P101.Run", "P101.Motor.Temp", "Valve.Open"]);
    // the tags keep everything but their name
    let dev = a.read(DEV).await["device"].clone();
    assert_eq!(dev["tags"][1]["description"], "rpm");
    assert_eq!(dev["tags"][1]["address"], "2");
    // the alarm, the derived tag, the stream and the wide log group follow
    let f = d.project();
    assert_eq!(f["alarms"][0]["tag"], "Plant A/PLC1/P101.Run");
    assert_eq!(f["derived"][0]["inputs"]["a"], "Plant A/PLC1/P101.Speed");
    assert_eq!(f["streams"][0]["select"]["include"], json!(["Plant A/PLC1/P101.*", "group:Plant A/PLC1/P101"]));
    assert_eq!(f["streams"][1]["select"]["include"], json!(["Plant A/**"]));
    assert_eq!(f["log_groups"][0]["select"]["include"], json!(["Plant A/PLC1/P101.Speed"]));
    assert_eq!(f["log_groups"][0]["columns"], json!({"Plant A/PLC1/P101.Speed": "speed"}));
    let updated = o["data"]["references_updated"].as_array().unwrap();
    assert_eq!(updated.len(), 6, "{updated:?}");
    assert!(updated.contains(&json!({"kind": "alarm", "id": "pump-run", "field": "tag",
                                     "from": "Plant A/PLC1/Pump.Run", "to": "Plant A/PLC1/P101.Run"})));
    // one audit entry for all of it
    let lines = d.audited();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!((lines[0]["action"].clone(), lines[0]["via"].clone()), (json!("group.rename"), json!("api")));
    // the project still loads, with nothing dangling
    let loaded = load_config(&d).unwrap();
    assert!(loaded.warnings.iter().all(|w| !w.contains("pump-run")), "{:?}", loaded.warnings);

    // a move below a group a stream selects, by `parent`: it goes through, and the answer says the stream now sends
    // the tag
    let o = a.edit("PATCH", &format!("{DEV}/groups/Valve"), json!({"parent": "P101"})).await.expect(200);
    assert!(tag_names(&d).contains(&"P101.Valve.Open".to_string()));
    let warnings = o["warnings"].to_string();
    assert!(warnings.contains("stream exact now also selects 1 tag(s) of the group"), "{warnings}");
    // out again, the stream would lose the tag without a word: refused until the stream's select is changed
    let r = a.edit("PATCH", &format!("{DEV}/groups/P101.Valve"), json!({"path": "Valves.Inlet"})).await.expect(409);
    assert_eq!(r["detail"][0]["loc"], json!(["streams", "exact", "select"]));
    assert!(tag_names(&d).contains(&"P101.Valve.Open".to_string()));
    // an empty group and the group in it move by the whole path
    a.edit("POST", &format!("{DEV}/groups"), json!({"path": "Spare.One", "description": "kept"})).await.expect(201);
    let o = a.edit("PATCH", &format!("{DEV}/groups/Spare"), json!({"path": "Valves.Spare"})).await.expect(200);
    assert_eq!(o["data"]["tags_renamed"], 0);
    assert_eq!(a.read(&format!("{DEV}/groups/Valves.Spare.One")).await["group"]["description"], "kept");
    // refused: onto an existing group, onto a tag, into itself
    let one = format!("{DEV}/groups/P101");
    a.edit("PATCH", &one, json!({"name": "Valves"})).await.expect(409);
    a.edit("PATCH", &one, json!({"name": "LEVEL"})).await.expect(409);
    a.edit("PATCH", &one, json!({"parent": "P101.Motor"})).await.expect(422);
    a.edit("PATCH", &format!("{DEV}/groups/Nope"), json!({"name": "X"})).await.expect(404);
}

#[tokio::test]
async fn a_rename_that_would_change_a_selection_or_touch_a_grant_is_refused_with_the_list() {
    let (d, a) = setup();
    // a stream that reaches the pump's tags through a pattern the new name would not match, and a write grant put in
    // the file by hand (no route of the API makes one)
    let mut f = d.project();
    f["streams"][1]["select"]["include"] = json!(["Plant A/PLC1/Pum*.*"]);
    {
        let dev = &mut f["channels"][0]["devices"][0];
        dev["driver"] = json!("modbus_tcp");
        dev["port"] = json!(502);
        dev["writes"] = json!({"enabled": true, "identity": {"vendor": "ACME", "serial": "1234"}});
        for (i, t) in dev["tags"].as_array_mut().unwrap().iter_mut().enumerate() {
            t["address"] = json!(if t["dtype"] == "bool" { format!("00010{i}") } else { format!("4001{i}0") });
        }
        dev["tags"][4]["write"] =
            json!({"roles": ["operator"], "interfaces": ["rest"], "confirm": "single", "max_per_minute": 6});
    }
    put_document(&d, "project.json", serde_json::to_string_pretty(&f).unwrap());
    load_config(&d).expect("the project with a grant loads");
    let text = opentag_core::config::store::text(&d, "project.json").unwrap();

    let r = a.edit("PATCH", &format!("{DEV}/groups/Pump"), json!({"name": "P101"})).await.expect(409);
    assert!(r["message"].as_str().unwrap().contains("cannot be renamed"), "{r}");
    assert_eq!(r["detail"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["detail"][0]["loc"], json!(["streams", "wide", "select"]));
    assert_eq!(r["detail"][0]["type"], "selection");
    assert!(r["detail"][0]["msg"].as_str().unwrap().contains("would stop selecting 3 tag(s)"), "{r}");

    let r = a.edit("PATCH", &format!("{DEV}/groups/Valve"), json!({"name": "V1"})).await.expect(409);
    assert_eq!(r["detail"][0]["loc"], json!(["tags", "Valve.Open", "write"]));
    assert_eq!(r["detail"][0]["type"], "write_grant");
    // nothing was written and nothing audited
    assert_eq!(opentag_core::config::store::text(&d, "project.json").unwrap(), text);
    assert!(d.audited().is_empty());
    // the description of the group with the granted tag can be set: the grant is not touched
    a.edit("PATCH", &format!("{DEV}/groups/Valve"), json!({"description": "inlet"})).await.expect(200);
    let grant = d.project()["channels"][0]["devices"][0]["tags"][4]["write"].clone();
    assert_eq!((grant["roles"].clone(), grant["confirm"].clone()), (json!(["operator"]), json!("single")));
}

#[tokio::test]
async fn a_delete_needs_the_choice_and_nothing_that_names_the_group() {
    let (d, a) = setup();
    let valve = format!("{DEV}/groups/Valve");
    // not empty: 409 until the caller says the tags go too
    let r = a.edit("DELETE", &valve, None).await.expect(409);
    assert!(r["detail"].as_str().unwrap().contains("is not empty (1 tag(s), 0 group(s))"), "{r}");
    a.edit("DELETE", &format!("{valve}?recursive=false"), None).await.expect(409);
    a.edit("DELETE", &format!("{valve}?recursive=maybe"), None).await.expect(422);
    // the pump is named by an alarm, a derived tag, a stream and a log group: refused with each of them
    let r = a.edit("DELETE", &format!("{DEV}/groups/Pump?recursive=true"), None).await.expect(409);
    assert_eq!(
        places(&r),
        [
            r#"["alarms","pump-run","tag"]"#,
            r#"["derived","d1","inputs.a"]"#,
            r#"["streams","exact","select.include[0]"]"#,
            r#"["streams","exact","select.include[1]"]"#,
            r#"["log_groups","pumps","columns.Plant A/PLC1/Pump.Speed"]"#,
            r#"["log_groups","pumps","select.include[0]"]"#,
        ]
    );
    assert_eq!(tag_names(&d).len(), 5);
    // `Plant A/**` reaches the valve's tag without naming it: that does not stand in the way
    let o = a.edit("DELETE", &format!("{valve}?recursive=true"), None).await.expect(200);
    assert_eq!(o["action"], "group.delete");
    assert_eq!(o["data"]["deleted"], json!({"path": "Valve", "tags": 1, "groups": 0, "write_grants": 0}));
    assert_eq!(tag_names(&d), ["LEVEL", "Pump.Speed", "Pump.Run", "Pump.Motor.Temp"]);
    assert_eq!(a.read(&format!("{DEV}/groups")).await["total"], 2);
    // an empty group goes without the choice
    a.edit("POST", &format!("{DEV}/groups"), json!({"path": "Spare"})).await.expect(201);
    a.edit("DELETE", &format!("{DEV}/groups/Spare"), None).await.expect(200);
    a.edit("DELETE", &format!("{DEV}/groups/Spare"), None).await.expect(404);
    assert!(d.project()["channels"][0]["devices"][0].get("groups").is_none());
}

#[tokio::test]
async fn a_group_route_is_not_mistaken_for_another_route_of_the_device() {
    let (_d, a) = setup();
    let groups = format!("{DEV}/groups");
    // groups named like the device's own suffixes
    for name in ["values", "tags", "status", "plan", "browse", "identity"] {
        a.edit("POST", &groups, json!({"path": name})).await.expect(201);
        let one = a.read(&format!("{groups}/{name}")).await;
        assert_eq!(one["group"]["path"], name, "{one}");
    }
    a.edit("POST", &groups, json!({"path": "tags.values"})).await.expect(201);
    assert_eq!(a.read(&format!("{groups}/tags.values")).await["group"]["parent"], "tags");
    a.edit("PATCH", &format!("{groups}/values"), json!({"description": "not the values route"})).await.expect(200);
    a.edit("DELETE", &format!("{groups}/tags"), None).await.expect(409);
    a.edit("DELETE", &format!("{groups}/tags?recursive=true"), None).await.expect(200);
    // the device's own routes are what they were
    assert_eq!(a.read(&format!("{DEV}/values")).await["LEVEL"]["value"], 1);
    assert_eq!(a.read(&format!("{DEV}/tags")).await["total"], 5);
    assert_eq!(a.read(&format!("{DEV}/tags/Pump.Speed")).await["tag"]["address"], "2");
    // a device that is itself named `groups` is a device, with tags and groups of its own
    let other = "/api/v1/devices/Plant A/groups";
    assert_eq!(a.read(other).await["device"]["host"], "192.0.2.2");
    assert_eq!(a.read(&format!("{other}/tags")).await["total"], 1);
    assert_eq!(a.read(&format!("{other}/groups")).await["total"], 0);
    a.edit("POST", &format!("{other}/groups"), json!({"path": "groups"})).await.expect(201);
    assert_eq!(a.read(&format!("{other}/groups/groups")).await["group"]["explicit"], true);
}

#[tokio::test]
async fn a_device_put_or_patch_carries_its_group_objects() {
    let (_d, a) = setup();
    a.edit("POST", &format!("{DEV}/groups"), json!({"path": "Spare", "description": "s"})).await.expect(201);
    // a merge patch of another field leaves them alone
    a.edit("PATCH", DEV, json!({"scan_ms": 2000})).await.expect(200);
    assert_eq!(a.read(DEV).await["device"]["groups"], json!([{"path": "Spare", "description": "s"}]));
    // a patch can set the list; what the project file refuses is refused here too
    a.edit("PATCH", DEV, json!({"groups": [{"path": "Spare"}, {"path": "More"}]})).await.expect(200);
    assert_eq!(a.read(&format!("{DEV}/groups")).await["total"], 5);
    let r = a.edit("PATCH", DEV, json!({"groups": [{"path": "LEVEL"}]})).await.expect(422);
    assert!(r.to_string().contains("both a tag and a tag group"), "{r}");
    // a tag cannot be created or renamed onto a group object, or below... a tag is not a group
    let r = a
        .edit("POST", &format!("{DEV}/tags"), json!({"name": "More", "address": "9", "dtype": "bool"}))
        .await
        .expect(422);
    assert!(r.to_string().contains("both a tag and a tag group"), "{r}");
    // a tag made inside an empty group is in it
    a.edit("POST", &format!("{DEV}/tags"), json!({"name": "More.Flow", "address": "9", "dtype": "float32"}))
        .await
        .expect(201);
    let more = a.read(&format!("{DEV}/groups/More")).await;
    assert_eq!((more["group"]["tags"].clone(), more["group"]["explicit"].clone()), (json!(1), json!(true)));
}

#[tokio::test]
async fn a_group_has_a_switch_and_a_scan_rate_with_the_bounds_of_a_tags() {
    let (d, a) = setup();
    let pump = format!("{DEV}/groups/Pump");
    // describing a group that came from names makes it an object; switch and rate are read back with what they give
    // (a derived tag reads the pump: switching it off is refused, as disabling its tag would be)
    let r = a.edit("PATCH", &pump, json!({"enabled": false})).await.expect(422);
    assert!(r["message"].as_str().unwrap().contains("is not a tag of the project"), "{r}");
    let o = a.edit("PATCH", &pump, json!({"scan_ms": 250})).await.expect(200);
    assert_eq!(
        (o["data"]["group"]["enabled"].clone(), o["data"]["group"]["scan_ms"].clone()),
        (json!(true), json!(250))
    );
    assert_eq!(d.project()["channels"][0]["devices"][0]["groups"], json!([{"path": "Pump", "scan_ms": 250}]));
    // a group below inherits the rate
    let motor = a.read(&format!("{pump}.Motor")).await["group"].clone();
    assert_eq!((motor["enabled"].clone(), motor["effective_enabled"].clone()), (json!(true), json!(true)));
    assert_eq!(motor["effective_scan_ms"], 250);
    assert!(motor.get("scan_ms").is_none());
    // the inner rate overrides the outer one
    a.edit("PATCH", &format!("{pump}.Motor"), json!({"scan_ms": 40})).await.expect(200);
    assert_eq!(a.read(&format!("{pump}.Motor")).await["group"]["effective_scan_ms"], 40);
    assert_eq!(a.read(&pump).await["group"]["effective_scan_ms"], 250);
    // the audit keeps the new state
    let lines = d.audited();
    assert_eq!(lines[0]["changes"][0]["new"]["scan_ms"], json!(250));
    // bounds as for a tag: not negative, 0 and null clear it; the switch is a boolean
    a.edit("PATCH", &pump, json!({"scan_ms": -1})).await.expect(422);
    a.edit("PATCH", &pump, json!({"scan_ms": "fast"})).await.expect(422);
    a.edit("PATCH", &pump, json!({"enabled": "no"})).await.expect(422);
    a.edit("PATCH", &pump, json!({"scan_ms": 0})).await.expect(200);
    assert!(a.read(&pump).await["group"].get("scan_ms").is_none());
    // a switch: off and back on (the object stays, saying nothing)
    let valve = format!("{DEV}/groups/Valve");
    a.edit("PATCH", &valve, json!({"enabled": false})).await.expect(200);
    assert_eq!(a.read(&valve).await["group"]["effective_enabled"], false);
    a.edit("PATCH", &valve, json!({"enabled": true})).await.expect(200);
    assert!(d.project()["channels"][0]["devices"][0]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .all(|g| g.get("enabled").is_none()));
    // a new group can be made off, and a rename carries both along
    a.edit("POST", &format!("{DEV}/groups"), json!({"path": "Spare", "enabled": false, "scan_ms": 5000}))
        .await
        .expect(201);
    a.edit("PATCH", &format!("{DEV}/groups/Spare"), json!({"name": "Idle"})).await.expect(200);
    let idle = a.read(&format!("{DEV}/groups/Idle")).await["group"].clone();
    assert_eq!((idle["enabled"].clone(), idle["scan_ms"].clone()), (json!(false), json!(5000)));
    // the engine reads the tags under a disabled group as disabled
    let loaded = load_config(&d).unwrap();
    assert!(loaded.channels[0].devices[0].tags.iter().all(|t| t.enabled));
    a.edit("PATCH", &valve, json!({"enabled": false})).await.expect(200);
    let loaded = load_config(&d).unwrap();
    let on: Vec<&str> =
        loaded.channels[0].devices[0].tags.iter().filter(|t| t.enabled).map(|t| t.name.as_str()).collect();
    assert_eq!(on, ["LEVEL", "Pump.Speed", "Pump.Run", "Pump.Motor.Temp"]);
    // a tag whose rate the group gave reads at the group's rate
    let pump_rate: Vec<Option<i64>> = loaded.channels[0].devices[0].tags.iter().map(|t| t.scan_ms).collect();
    assert_eq!(pump_rate, [None, None, None, Some(40), None], "Pump itself was cleared, Pump.Motor keeps 40");
}

#[tokio::test]
async fn a_tag_rename_takes_what_names_it_along_and_says_what_a_pattern_does() {
    let (d, a) = setup();
    let tag = |n: &str| format!("{DEV}/tags/{n}");
    // a tag nothing refers to: the answer is as before, with no new field
    let o = a.edit("PATCH", &tag("Valve.Open"), json!({"name": "Valve.Opened"})).await.expect(200);
    assert_eq!((o["action"].clone(), o["data"]["name"].clone()), (json!("tag.update"), json!("Valve.Opened")));
    assert!(o.get("references_updated").is_none());
    // renamed out of the groups the stream selects: the references that name it follow, the patterns are reported
    let o = a.edit("PATCH", &tag("Pump.Speed"), json!({"name": "Speed2"})).await.expect(200);
    assert_eq!(o["data"]["name"], "Speed2");
    let updated = o["references_updated"].as_array().unwrap();
    assert_eq!(updated.len(), 3, "{updated:?}");
    assert!(updated.contains(&json!({"kind": "derived tag", "id": "d1", "field": "inputs.a",
                                     "from": "Plant A/PLC1/Pump.Speed", "to": "Plant A/PLC1/Speed2"})));
    let f = d.project();
    assert_eq!(f["derived"][0]["inputs"]["a"], "Plant A/PLC1/Speed2");
    assert_eq!(f["log_groups"][0]["columns"], json!({"Plant A/PLC1/Speed2": "speed"}));
    assert_eq!(f["log_groups"][0]["select"]["include"], json!(["Plant A/PLC1/Speed2"]));
    assert!(o["warnings"].to_string().contains("stream exact no longer selects the tag"), "{}", o["warnings"]);
    // one audit entry for the rename, with the rewritten references in it
    let lines = d.audited();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[1]["changes"][1]["path"], "references");
    // a rename the other way: into the pattern's reach
    let o = a.edit("PATCH", &tag("Speed2"), json!({"name": "Pump.Speed"})).await.expect(200);
    assert!(o["warnings"].to_string().contains("stream exact now also selects the tag"), "{}", o["warnings"]);
    // PUT renames the same way
    let o = a
        .edit("PUT", &tag("Pump.Run"), json!({"name": "Pump.Running", "address": "3", "dtype": "bool"}))
        .await
        .expect(200);
    assert_eq!(o["references_updated"][0]["field"], "tag");
    assert_eq!(d.project()["alarms"][0]["tag"], "Plant A/PLC1/Pump.Running");
    // taken names and unknown tags are as before
    a.edit("PATCH", &tag("LEVEL"), json!({"name": "Pump.Speed"})).await.expect(409);
    a.edit("PATCH", &tag("Nope"), json!({"name": "X"})).await.expect(404);
    // other fields of a referenced tag change without any of this
    let o = a.edit("PATCH", &tag("Pump.Speed"), json!({"description": "rpm now"})).await.expect(200);
    assert!(o.get("references_updated").is_none());
}

#[tokio::test]
async fn a_tag_that_something_names_is_not_deleted_and_the_refusal_lists_it() {
    let (d, a) = setup();
    let tag = |n: &str| format!("{DEV}/tags/{n}");
    // named by the alarm
    let r = a.edit("DELETE", &tag("Pump.Run"), None).await.expect(409);
    assert_eq!(r["detail"].as_array().unwrap().len(), 1);
    assert_eq!(r["detail"][0]["loc"], json!(["alarms", "pump-run", "tag"]));
    assert_eq!(r["detail"][0]["type"], "reference");
    // named by a derived tag and a log group (each line of the list)
    let r = a.edit("DELETE", &tag("Pump.Speed"), None).await.expect(409);
    assert_eq!(
        places(&r),
        [
            r#"["derived","d1","inputs.a"]"#,
            r#"["log_groups","pumps","columns.Plant A/PLC1/Pump.Speed"]"#,
            r#"["log_groups","pumps","select.include[0]"]"#
        ]
    );
    assert_eq!(tag_names(&d).len(), 5, "nothing was written");
    // several at once: the same refusal, nothing removed
    let r = a.edit("DELETE", &format!("{DEV}/tags"), json!(["Valve.Open", "Pump.Run"])).await.expect(409);
    assert_eq!(r["detail"][0]["loc"], json!(["alarms", "pump-run", "tag"]));
    assert_eq!(tag_names(&d).len(), 5);
    // reached only by a pattern (`Pump.*`, `Plant A/**`): deleted, as before
    let o = a.edit("DELETE", &tag("Pump.Motor.Temp"), None).await.expect(200);
    assert_eq!(o["action"], "tag.delete");
    a.edit("DELETE", &format!("{DEV}/tags"), json!(["Valve.Open"])).await.expect(200);
    assert_eq!(tag_names(&d), ["LEVEL", "Pump.Speed", "Pump.Run"]);
    // once nothing names it, the tag goes; here the list still holds named tags
    a.edit("DELETE", &format!("{DEV}/tags"), json!(["Pump.Run", "Pump.Speed"])).await.expect(409);
}

#[tokio::test]
async fn a_device_or_channel_that_something_names_is_not_deleted_and_a_put_cannot_drop_a_named_tag() {
    let (d, a) = setup();
    let files = || (d.text("project.json"), d.audited());
    let before = files();
    let named = [
        r#"["alarms","pump-run","tag"]"#,
        r#"["derived","d1","inputs.a"]"#,
        r#"["log_groups","pumps","columns.Plant A/PLC1/Pump.Speed"]"#,
        r#"["log_groups","pumps","select.include[0]"]"#,
    ];
    // the device: the same list a tag delete gives, for every tag at once
    let r = a.edit("DELETE", DEV, None).await.expect(409);
    assert_eq!(places(&r), named);
    assert!(r["detail"].as_array().unwrap().iter().all(|e| e["type"] == "reference"));
    // the channel holds that device too
    let r = a.edit("DELETE", "/api/v1/channels/Plant A", None).await.expect(409);
    assert_eq!(places(&r), named);
    // a PUT whose body leaves out the tags that are named; PATCH with a shorter list is the same
    let mut body = d.project()["channels"][0]["devices"][0].clone();
    body["tags"] = json!([{"name": "LEVEL", "address": "1", "dtype": "float32"}]);
    let r = a.edit("PUT", DEV, body.clone()).await.expect(409);
    assert_eq!(places(&r), named);
    a.edit("PATCH", DEV, json!({"tags": body["tags"]})).await.expect(409);
    assert_eq!(files(), before, "a refusal writes neither the project nor the audit log");
    // the id cannot move, so no tag path changes under a device write
    let r = a.edit("PATCH", DEV, json!({"name": "PLC9"})).await.expect(409);
    assert!(r["detail"].to_string().contains("not implemented"), "{r}");
    // a PUT that keeps every tag goes through, with whatever else it changes
    let mut keep = d.project()["channels"][0]["devices"][0].clone();
    keep["host"] = json!("192.0.2.77");
    let o = a.edit("PUT", DEV, keep).await.expect(200);
    assert_eq!(o["action"], "device.update");
    assert_eq!(d.project()["channels"][0]["devices"][0]["host"], "192.0.2.77");
    // a device nothing names is deleted as before
    let o = a.edit("DELETE", "/api/v1/devices/Plant A/groups", None).await.expect(200);
    assert_eq!(o["action"], "device.delete");
    assert_eq!(d.project()["channels"][0]["devices"].as_array().unwrap().len(), 1);
    // once nothing names its tags, the device and then the channel go
    let mut f = d.project();
    for k in ["alarms", "derived", "log_groups"] {
        f[k] = json!([]);
    }
    put_document(&d, "project.json", serde_json::to_string_pretty(&f).unwrap());
    let o = a.edit("DELETE", "/api/v1/channels/Plant A", None).await.expect(200);
    assert_eq!(o["action"], "channel.delete");
    assert!(d.project()["channels"].as_array().unwrap().is_empty());
    let last = d.audited().pop().unwrap();
    assert_eq!(last["action"], "channel.delete");
}
