//! Access to some stations only (RFC 0005 section 13): which operations there are for it, and that nothing of another station is in an
//! answer.

use std::sync::Arc;

use opentag_alarms::{Now, Service};
use opentag_api::EngineView;
use opentag_core::config::{load_config, Permission};
use opentag_core::eventlog::{EventQuery, EventRing};
use opentag_core::value::{TagValue, Value as Tv};
use serde_json::{json, Map, Value};

use crate::client::{detail, password, Api, Dir, ADMIN, OPERATOR, VIEWER};
use crate::openapi_drift::contract;

const HERE: &str = "Line 1";
/// The name of another station: no answer for somebody who has no access to it may have it.
const THERE: &str = "Hidden 9";

fn project() -> Value {
    let channel = |name: &str| {
        let tags = json!([{"name": "LEVEL", "address": "CONST(1)", "dtype": "float32"}]);
        json!({"name": name, "devices": [{"id": format!("{name}/PLC"), "channel": name, "name": "PLC", "driver": "simulator",
                                          "host": "192.0.2.1", "port": 1, "tags": tags}]})
    };
    let group = |id: &str, station: &str| {
        json!({"id": id, "select": {"include": [format!("{station}/PLC/LEVEL")]}, "destination": "lite", "table": "t",
               "trigger": {"kind": "interval", "every_ms": 1000}})
    };
    let alarm = |id: &str, station: &str| json!({"id": id, "tag": format!("{station}/PLC/LEVEL"), "type": "limit", "limits": {"hi": {"value": 80}}});
    json!({"version": 2, "channels": [channel(HERE), channel(THERE)],
           "log_groups": [group("here", HERE), group("hidden", THERE)],
           "alarms": [alarm("a-here", HERE), alarm("a-hidden", THERE)]})
}

/// It polls both stations, and has an alarm and an event of each.
struct Plant(Arc<Service>);

impl EngineView for Plant {
    fn alarms(&self) -> Result<Arc<Service>, String> {
        Ok(self.0.clone())
    }

    fn channels_summary(&self) -> Value {
        json!([HERE, THERE].map(|name| json!({"name": name, "devices": [{"id": format!("{name}/PLC"), "state": "ok"}]})))
    }

    fn health(&self) -> Value {
        json!({"status": "ok", "channels": 2, "devices": {"ok": 2}})
    }

    fn config_status(&self) -> Value {
        json!({"available": true, "pending_reload": true, "error": format!("{THERE} is wrong"), "connections_changed": [THERE],
               "channels": {"added": [THERE], "removed": [], "changed": [HERE, THERE]}})
    }

    fn device_values(&self, id: &str) -> Option<Value> {
        Some(json!({"LEVEL": {"value": 1, "quality": "good", "source_ts": null, "of": id}}))
    }

    fn device_dtypes(&self, _: &str, _: bool) -> Option<Map<String, Value>> {
        Some(Map::from_iter([("LEVEL".to_string(), json!("float32"))]))
    }

    fn events(&self, query: &EventQuery) -> Value {
        let log = EventRing::new(10);
        for (event, device) in [("device.online", HERE), ("device.offline", THERE)] {
            let line = json!({"timestamp": "2026-01-01T00:00:01Z", "level": "info", "event": event, "device": format!("{device}/PLC")});
            log.push_line(&line.to_string());
        }
        log.push_line(
            &json!({"timestamp": "2026-01-01T00:00:02Z", "level": "info", "event": "node", "text": THERE}).to_string(),
        );
        log.query(query)
    }
}

async fn plant() -> (Dir, Arc<Service>, Api) {
    let d = Dir::with_project(
        &project(),
        "instance: t\nlogger:\n  destinations:\n    lite: {type: sqlite, path: h.sqlite}\n",
    );
    let loaded = load_config(&d).unwrap();
    let alarms = Service::open(&d.join("alarms.sqlite"), &loaded.poller.alarms).unwrap();
    alarms.configure(&loaded.alarms, &loaded.channels, &loaded.poller.alarms, Now::real());
    for station in [HERE, THERE] {
        let now = Now::real();
        alarms.observe(&format!("{station}/PLC"), [("LEVEL", &TagValue::good(Tv::Float(90.0), now.utc))], now);
    }
    let a = Api::of(Arc::new(Plant(alarms.clone())), &d);
    (d, alarms, a)
}

/// The admin makes an account with this access.
async fn make(a: &Api, name: &str, stations: Value) -> Value {
    let user = json!({"name": name, "stations": stations, "password": password(name), "change_password": false});
    a.post("/api/v1/users").by(ADMIN).json(user).await.expect(201)
}

/// It goes through the contract, as the test of the permissions does: a new route is closed for access by station until the contract
/// and the guard say otherwise.
#[tokio::test]
async fn an_operation_is_open_at_a_station_when_the_contract_says_so() {
    let (_d, _alarms, a) = plant().await;
    let rights = [
        ("read", vec!["read"]),
        ("write", vec!["read", "alarms.ack", "plc.write", "plc.approve"]),
        ("edit", vec!["read", "project.edit", "devices.probe"]),
    ];
    for (right, _) in &rights {
        make(&a, right, json!({HERE: [right]})).await;
    }
    let (mut open, mut wrong) = (0, Vec::new());
    for (path, operations) in contract()["paths"].as_object().unwrap() {
        for (method, operation) in operations.as_object().unwrap() {
            let Some(whole) = operation["x-permission"].as_array() else { continue };
            let takes = operation["x-station"].as_array().cloned().unwrap_or_default();
            let known = |name: &Value| Permission::ALL.iter().any(|one| name == one.as_str());
            assert!(takes.iter().chain(whole).all(known), "{method} {path}");
            let real = [("{device_id}", "Line 1/PLC"), ("{channel}", HERE), ("{tag}", "LEVEL")];
            let path = real.iter().fold(path.clone(), |path, (what, with)| path.replace(what, with));
            for (who, has) in &rights {
                let may = takes.iter().any(|name| has.iter().any(|one| name == one));
                let answer = a.ask(&method.to_uppercase(), &path).by(who).await;
                open += u32::from(may);
                if (answer.status == 403 && answer.body["reason"] == "role") == may {
                    wrong.push(format!("{method} {path} with {who}: {} {}", answer.status, answer.body));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
    assert!(open > 80, "{open}");
}

/// Whoever may do all there is at one station, asked for everything about another one.
#[tokio::test]
async fn another_station_is_not_there_and_its_name_is_in_no_answer() {
    let (d, _alarms, a) = plant().await;
    make(&a, "zoe", json!({HERE: ["read", "write", "edit"]})).await;
    let mut asked = 0;
    for (path, operations) in contract()["paths"].as_object().unwrap() {
        for (method, operation) in operations.as_object().unwrap() {
            if operation["x-station"].is_null() || path == "/api/v1/ws" {
                continue;
            }
            let of_a_station = path.contains("{device_id}") || path.contains("{channel}");
            let real = [("{device_id}", "Hidden 9/PLC"), ("{channel}", THERE), ("{tag}", "LEVEL")];
            let there = real.iter().fold(path.clone(), |path, (what, with)| path.replace(what, with));
            let revision = a.revision().await;
            let ask = a.ask(&method.to_uppercase(), &there).by("zoe").at(&revision);
            let answer =
                if method == "get" { ask.await } else { ask.json(json!({"enabled": false, "name": "x"})).await };
            asked += 1;
            if of_a_station {
                assert_eq!(answer.status, 404, "{method} {there}: {}", answer.body);
            } else if method == "get" {
                assert!(!answer.body.to_string().contains(THERE), "{method} {there}: {}", answer.body);
            }
        }
    }
    assert!(asked > 40, "{asked}");
    assert_eq!(d.project()["channels"].as_array().unwrap().len(), 2);

    // what is there is there
    let names =
        |list: &Value, of: &str| list.as_array().unwrap().iter().map(|item| item[of].clone()).collect::<Vec<_>>();
    let get = async |path: &str| a.get(path).by("zoe").await.expect(200);
    let channels = get("/api/v1/channels").await;
    assert_eq!(names(&channels["channels"], "name"), [HERE]);
    assert_eq!((&channels["channels"][0]["tags"], &channels["total"]), (&json!(1), &json!(1)), "no other's numbers");
    let devices = get("/api/v1/devices").await;
    assert_eq!((names(&devices["devices"], "id"), &devices["total"]), (vec![json!("Line 1/PLC")], &json!(1)));
    assert_eq!(get("/api/v1/devices?channel=Hidden 9").await["devices"], json!([]));
    let status = get("/api/v1/status").await;
    assert_eq!(
        (names(&status["channels"], "name"), &status["health"]["devices"]),
        (vec![json!(HERE)], &json!({"ok": 1}))
    );
    // D-775: the same in the levels of the browse, and in a search through all of them
    assert_eq!(names(&get("/api/v1/browse").await["items"], "path"), [HERE]);
    let found = get("/api/v1/browse?q=level&include_system=true").await;
    assert_eq!((names(&found["items"], "path"), &found["total"]), (vec![json!("Line 1/PLC/LEVEL")], &json!(1)));
    for path in ["Hidden 9", "Hidden 9/PLC", "Hidden 9/_System"] {
        a.get(&format!("/api/v1/browse?path={path}")).by("zoe").await.expect(404);
    }
    // the system tags are about the whole node: neither a page of them nor its total says anything, and nor do the values of a device
    for query in ["", "?limit=1", "?q=Hidden", "?offset=0", "?at=Hidden 9._System._Name", "?prefix=Line 1.&limit=1"] {
        let refused = a.get(&format!("/api/v1/system/tags{query}")).by("zoe").await.expect(403);
        assert!(refused.get("total").is_none() && !refused.to_string().contains(THERE), "{query}: {refused}");
    }
    assert_eq!(get("/api/v1/devices/Line 1/PLC/values?tag=LEVEL").await["LEVEL"]["of"], "Line 1/PLC");
    a.get("/api/v1/devices/Hidden 9/PLC/values?tag=LEVEL").by("zoe").await.expect(404);
    let changed = json!({"added": [], "removed": [], "changed": [HERE]});
    assert_eq!((&status["config"]["channels"], &status["config"]["pending_reload"]), (&changed, &json!(true)));
    let counts = &get("/api/v1/project/status").await["counts"];
    assert_eq!((&counts["channels"], &counts["devices"], &counts["tags"]), (&json!(1), &json!(1), &json!(1)));
    let alarms = get("/api/v1/alarms").await;
    assert_eq!((names(&alarms["items"], "alarm"), &alarms["summary"]["active"]), (vec![json!("a-here")], &json!(1)));
    assert_eq!(names(&get("/api/v1/alarms/history").await["items"], "alarm"), ["a-here"]);
    assert_eq!(names(&get("/api/v1/events").await["items"], "event"), ["device.online"]);
    let tags = get("/api/v1/history/tags").await;
    assert_eq!(
        (names(&tags["tags"], "tag"), names(&tags["groups"], "id")),
        (vec![json!("Line 1/PLC/LEVEL")], vec![json!("here")])
    );

    // a value of the other one is not told from a tag that nobody logs
    let range = "&from=2026-03-01T10:00:00Z&to=2026-03-01T11:00:00Z";
    let of = async |tag: &str| {
        detail(&a.get(&format!("/api/v1/history?tag={tag}{range}")).by("zoe").await.expect(404)).to_string()
    };
    assert_eq!(of("Hidden 9/PLC/LEVEL").await, of("Nowhere/PLC/LEVEL").await.replace("Nowhere", THERE));
    // nor its alarm from one that never was
    let ack = async |key: &str| a.post(&format!("/api/v1/alarms/{key}/ack")).by("zoe").json(json!({})).await;
    let (hidden, never) = (ack("a-hidden:hi").await.expect(404), ack("nope:hi").await.expect(404));
    assert_eq!(detail(&hidden).replace("a-hidden", "nope"), detail(&never));
    assert_eq!(ack("a-here:hi").await.expect(200)["ack_by"], "zoe");
    let all = a.post("/api/v1/alarms/ack-all").by("zoe").await.expect(200);
    assert_eq!(all["acknowledged"], 0, "the other one still waits");
    assert_eq!(a.read("/api/v1/alarms").await["summary"]["unacknowledged"], 1);
}

#[tokio::test]
async fn rights_hold_at_their_station_and_not_at_the_next() {
    let (d, _alarms, a) = plant().await;
    make(&a, "zoe", json!({HERE: ["edit"], THERE: ["read"]})).await;
    let me = a.get("/api/v1/whoami").by("zoe").await.expect(200);
    assert_eq!((&me["role"], &me["permissions"]), (&json!("stations"), &json!([])));
    assert_eq!(me["stations"], json!({HERE: ["read", "edit"], THERE: ["read"]}));
    assert_eq!(me["permissions_at"][THERE], json!(["read"]));
    assert_eq!(
        (&me["config_writable"], &me["streams_writable"], &me["import_writable"]),
        (&json!(true), &json!(false), &json!(false))
    );

    let tag = json!({"name": "FLOW", "address": "CONST(2)", "dtype": "float32"});
    for (station, status) in [(HERE, 201), (THERE, 403)] {
        a.get(&format!("/api/v1/devices/{station}/PLC")).by("zoe").await.expect(200);
        let revision = a.revision().await;
        let made =
            a.post(&format!("/api/v1/devices/{station}/PLC/tags")).by("zoe").at(&revision).json(tag.clone()).await;
        let said = made.expect(status);
        if status == 403 {
            assert_eq!(said["reason"], "role", "{said}");
            assert!(detail(&said).contains("project.edit") && detail(&said).contains(THERE), "{said}");
        }
    }
    // the whole of the project is an admin's: another channel, and the grants of the tags
    for (method, path) in [
        ("POST", "/api/v1/channels"),
        ("DELETE", "/api/v1/channels/Line 1"),
        ("PUT", "/api/v1/devices/Line 1/PLC/writes"),
        ("PUT", "/api/v1/devices/Line 1/PLC/write-grants/LEVEL"),
        ("PUT", "/api/v1/devices/Line%201%2FPLC%2Fwrites"),
        ("POST", "/api/v1/users"),
        ("POST", "/api/v1/writes/on"),
    ] {
        let refused = a.ask(method, path).by("zoe").json(json!({"enabled": true, "name": "x"})).await.expect(403);
        assert_eq!(refused["reason"], "role", "{method} {path}");
    }
    assert_eq!(d.project()["channels"].as_array().unwrap().len(), 2);
    let entry = d.audited().into_iter().find(|entry| entry["who"] == "zoe").unwrap();
    assert_eq!((&entry["action"], &entry["role"]), (&json!("tag.create"), &json!("stations")));
}

#[tokio::test]
async fn an_admin_gives_and_changes_the_access() {
    let (d, _alarms, a) = plant().await;
    let made = make(&a, "zoe", json!({HERE: ["write"]})).await;
    let row = |stations: Value| json!({"name": "zoe", "role": "stations", "stations": stations, "enabled": true, "change_password": false});
    assert_eq!(made, row(json!({HERE: ["read", "write"]})));
    a.get("/api/v1/whoami").by("zoe").await.expect(200);

    // another access ends the session, and holds for user:password at once
    let more = json!({"stations": {HERE: ["read"], THERE: ["edit"]}});
    let changed = a.patch("/api/v1/users/zoe").by(ADMIN).json(more).await.expect(200);
    assert_eq!(changed, row(json!({HERE: ["read"], THERE: ["read", "edit"]})));
    assert_eq!(a.get("/api/v1/whoami").by("zoe").await.expect(401)["reason"], "session_ended");
    let list = a.get("/api/v1/channels").basic("zoe", &password("zoe")).await.expect(200);
    assert_eq!(list["channels"].as_array().unwrap().len(), 2);
    let lines = d.audited();
    let deed = lines.iter().rfind(|line| line["action"] == "user.change").unwrap();
    assert_eq!(deed["detail"]["stations"], json!({HERE: ["read"], THERE: ["read", "edit"]}), "{deed}");

    // all stations, and a role again
    a.patch("/api/v1/users/zoe").by(ADMIN).json(json!({"stations": {"*": ["read"]}})).await.expect(200);
    let me = a.get("/api/v1/whoami").basic("zoe", &password("zoe")).await.expect(200);
    assert_eq!(me["permissions"], json!(["read"]));
    a.get("/api/v1/streams").basic("zoe", &password("zoe")).await.expect(200);
    let changed = a.patch("/api/v1/users/zoe").by(ADMIN).json(json!({"role": "viewer"})).await.expect(200);
    assert_eq!((&changed["role"], changed.get("stations")), (&json!("viewer"), None));

    let wrong = [
        json!({"stations": {}}),
        json!({"stations": {HERE: []}}),
        json!({"stations": {HERE: ["root"]}}),
        json!({"stations": {"Line 1/PLC": ["read"]}}),
        json!({"stations": [HERE]}),
        json!({"role": "viewer", "stations": {HERE: ["read"]}}),
        json!({"role": "stations"}),
    ];
    for body in wrong {
        a.patch("/api/v1/users/zoe").by(ADMIN).json(body).await.expect(422);
    }
    for who in [VIEWER, OPERATOR] {
        a.patch("/api/v1/users/zoe").by(who).json(json!({"stations": {"*": ["edit"]}})).await.expect(403);
    }
    // the last admin stays one
    let own = a.patch(&format!("/api/v1/users/{ADMIN}")).by(ADMIN).json(json!({"stations": {"*": ["edit"]}})).await;
    own.expect(409);
}

/// Whoever manages the accounts gives nobody more than they have.
#[tokio::test]
async fn nobody_gives_access_that_they_lack() {
    let (_d, _alarms, a) = plant().await;
    let role = json!({"name": "hr", "permissions": ["users.manage"]});
    a.post("/api/v1/roles").by(ADMIN).json(role).await.expect(201);
    let user = json!({"name": "hugo", "role": "hr", "password": password("hugo"), "change_password": false});
    a.post("/api/v1/users").by(ADMIN).json(user).await.expect(201);
    make(&a, "zoe", json!({HERE: ["write"]})).await;
    let give = |name: &str, right: &str| json!({"name": name, "stations": {HERE: [right]}, "password": password(name)});
    a.post("/api/v1/users").by("hugo").json(give("ina", "read")).await.expect(201);
    for right in ["write", "edit"] {
        let refused = a.post("/api/v1/users").by("hugo").json(give("jan", right)).await.expect(403);
        assert_eq!(refused["reason"], "not_yours");
    }
    // nor takes over the account of somebody who has it
    let refused =
        a.patch("/api/v1/users/zoe").by("hugo").json(json!({"password": password("other")})).await.expect(403);
    assert_eq!(refused["reason"], "not_yours");
}

/// The project with an alarm and a log group, whose names follow; whoever has access to the station keeps it.
#[tokio::test]
async fn access_goes_with_a_channel_to_its_new_name() {
    let (d, _alarms, a) = plant().await;
    make(&a, "zoe", json!({HERE: ["edit"], THERE: ["read"]})).await;
    make(&a, "yan", json!({THERE: ["read"]})).await;
    for who in ["zoe", "yan"] {
        a.get("/api/v1/whoami").by(who).await.expect(200);
    }
    let path = format!("/api/v1/channels/{HERE}");
    let name = json!({"name": "North"});

    // somebody who edits at this station only does not say what stations are called
    let revision = a.revision().await;
    let refused = a.patch(&path).by("zoe").at(&revision).json(name.clone()).await.expect(403);
    assert_eq!(refused["reason"], "role", "{refused}");

    // the preview tells, and changes nobody
    let told = a.edit("PATCH", &format!("{path}?dry_run=true"), name.clone()).await.expect(200);
    assert_eq!((&told["dry_run"], &told["revision"]), (&json!(true), &json!(revision)));
    assert!(told["warnings"].to_string().contains("1 account(s) have access to this station"), "{told}");
    a.get("/api/v1/whoami").by("zoe").await.expect(200);
    assert_eq!(a.revision().await, revision);

    a.edit("PATCH", &path, name).await.expect(200);
    let users = a.get("/api/v1/users").by(ADMIN).await.expect(200);
    let at =
        |name: &str| users["users"].as_array().unwrap().iter().find(|u| u["name"] == name).unwrap()["stations"].clone();
    assert_eq!(at("zoe"), json!({"North": ["read", "edit"], THERE: ["read"]}));
    assert_eq!(at("yan"), json!({THERE: ["read"]}));
    assert_eq!(a.get("/api/v1/whoami").by("zoe").await.expect(401)["reason"], "session_ended");
    a.get("/api/v1/whoami").by("yan").await.expect(200);
    a.get("/api/v1/devices/North/PLC").basic("zoe", &password("zoe")).await.expect(200);
    assert_eq!(d.project()["alarms"][0]["tag"], "North/PLC/LEVEL");
    let lines = d.audited();
    let entry = |action: &str| lines.iter().filter(|line| line["action"] == action).collect::<Vec<_>>();
    assert_eq!(entry("station.rename")[0]["detail"], json!({"from": HERE, "to": "North", "accounts": ["zoe"]}));
    assert_eq!((entry("station.rename").len(), entry("channel.rename").len()), (1, 1));
}

/// Access that was given for a name that no channel has yet is not joined with that of another station.
#[tokio::test]
async fn a_channel_does_not_take_a_name_that_accounts_have_access_to() {
    let (d, _alarms, a) = plant().await;
    make(&a, "zoe", json!({"North": ["edit"]})).await;
    let before = (d.text("project.json"), d.audited(), a.revision().await);
    let refused = a.edit("PATCH", &format!("/api/v1/channels/{HERE}"), json!({"name": "North"})).await.expect(409);
    assert!(detail(&refused).contains("access to a station"), "{refused}");
    assert_eq!((d.text("project.json"), d.audited(), a.revision().await), before);
}

/// The accounts are not changed when the project cannot be, and the other way round.
#[tokio::test]
async fn a_rename_that_is_refused_leaves_the_access() {
    let (d, _alarms, a) = plant().await;
    make(&a, "zoe", json!({HERE: ["edit"]})).await;
    let before = (d.text("project.json"), d.audited());
    a.edit("PATCH", &format!("/api/v1/channels/{HERE}"), json!({"name": THERE})).await.expect(409);
    a.edit("PATCH", &format!("/api/v1/channels/{HERE}"), json!({"name": "a.b"})).await.expect(422);
    a.get("/api/v1/whoami").by("zoe").await.expect(200);
    assert_eq!((d.text("project.json"), d.audited()), before);
}

#[tokio::test]
async fn a_device_goes_to_another_station_only_by_somebody_who_edits_at_both() {
    let (d, _alarms, a) = plant().await;
    make(&a, "zoe", json!({HERE: ["edit"], THERE: ["read"]})).await;
    make(&a, "yan", json!({HERE: ["edit"]})).await;
    let path = format!("/api/v1/devices/{HERE}/PLC");
    let there = json!({"channel": THERE, "name": "PLC2"});
    let revision = a.revision().await;
    let ask = |who: &'static str, body: &Value| a.patch(&path).by(who).at(&revision).json(body.clone());
    assert_eq!(ask("zoe", &there).await.expect(403)["reason"], "role");
    // a station they do not see is like one that is not there
    let hidden = ask("yan", &there).await.expect(422);
    let unknown = ask("yan", &json!({"channel": "Nowhere", "name": "PLC2"})).await.expect(422);
    assert_eq!(hidden.to_string().replace(THERE, "Nowhere"), unknown.to_string());
    // another name at their own station is theirs to give
    ask("yan", &json!({"name": "PLC9"})).await.expect(200);
    a.edit("PATCH", &format!("/api/v1/devices/{HERE}/PLC9"), there).await.expect(200);
    assert_eq!(d.project()["channels"][1]["devices"][1]["id"], format!("{THERE}/PLC2"));
}
