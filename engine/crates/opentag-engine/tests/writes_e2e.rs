//! The write path against a **real** `opentag-engine run` (RFC 0002 phase 1): the project of `quickstart/config-sim`
//! with write grants, an admin, two operators and a viewer, driven over HTTP. Simulator devices only; nothing here can
//! reach a PLC. Left out of a build without the feature `writes`, which is on by default (D-420).
#![cfg(feature = "writes")]

use std::path::Path;

use chrono::{DateTime, Utc};
use opentag_testkit::wait::until;
use serde_json::{json, Value};

mod common;
use common::{password, put, Node};

const TANK: &str = "Water Plant/Tank1";
const PUMP: &str = "Water Plant/Pump1";

fn quickstart_project() -> Value {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../quickstart/config-sim/project.json");
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

/// The quickstart simulator project, with grants on three tags when `grants`.
fn project(grants: bool) -> Value {
    let mut v = quickstart_project();
    for ch in v["channels"].as_array_mut().unwrap() {
        for dev in ch["devices"].as_array_mut().unwrap() {
            let name = dev["name"].as_str().unwrap().to_string();
            dev["publish"]["sub_device_id"] = json!(format!("DEMO_{}", name.to_uppercase()));
            if grants {
                dev["writes"] = json!({"enabled": true, "identity": "none"});
            }
            for tag in dev["tags"].as_array_mut().unwrap() {
                let t = tag["name"].as_str().unwrap().to_string();
                if grants && t == "Setpoint_pct" {
                    tag["write"] = json!({"roles": ["operator", "admin"], "interfaces": ["rest"],
                        "min": 0, "max": 100, "max_step": 40, "confirm": "single"});
                }
                if grants && t == "RunHours" {
                    tag["write"] = json!({"roles": ["operator", "admin"], "interfaces": ["rest"],
                        "min": 0, "max": 100000, "max_step": 100000, "confirm": "two_person"});
                }
                if grants && t == "Speed_rpm" {
                    tag["write"] = json!({"roles": ["admin"], "interfaces": ["rest"], "min": 0, "max": 1450,
                        "max_step": 1500, "confirm": "none", "maintenance_only": true});
                }
            }
        }
    }
    json!({"version": 2, "revision": 1, "name": "writes-e2e", "title": "Writes e2e", "channels": v["channels"]})
}

#[test]
fn single_and_two_person_writes_against_a_real_engine() {
    let n = node("flow", true, true);
    // a viewer reads the status and nothing else
    let (code, st) = n.http("GET", "/api/v1/writes/status", "vera", None);
    assert_eq!((code, st["built"].clone(), st["enabled"].clone()), (200, json!(true), json!(true)));
    assert_eq!(n.http("GET", "/api/v1/writes", "vera", None).0, 403);
    assert_eq!(n.request("vera", "k0", TANK, "Setpoint_pct", json!(75)).0, 403, "a viewer cannot write");
    assert_eq!(n.http("POST", "/api/v1/reload", "olga", None).0, 403, "an operator is not an admin");
    assert_eq!(n.value(TANK, "Setpoint_pct"), json!(70.0));

    // single: preview, wrong value, right value
    let (code, p) = n.request("olga", "k1", TANK, "Setpoint_pct", json!(75));
    assert_eq!((code, p["state"].clone()), (200, json!("previewed")), "{p}");
    let (id, token) = (p["request_id"].as_str().unwrap().to_string(), p["token"].as_str().unwrap().to_string());
    assert_eq!(n.value(TANK, "Setpoint_pct"), json!(70.0), "a preview changes nothing");
    let confirm = |who: &str, value: Value| {
        n.http("POST", &format!("/api/v1/writes/{id}/confirm"), who, Some(&json!({"token": token, "value": value})))
    };
    assert_eq!(confirm("olga", json!(76)).0, 409);
    assert_eq!(confirm("omar", json!(75)).0, 403, "another principal cannot use the token");
    let (code, done) = confirm("olga", json!(75));
    assert_eq!((code, done["state"].clone()), (200, json!("written")), "{done}");
    assert_eq!(done["result"]["read_back"]["matches"], json!(true));
    assert_eq!(n.value(TANK, "Setpoint_pct"), json!(75.0), "the value is on the device now");
    assert_eq!(confirm("olga", json!(75)).0, 409, "a token works once");

    // validation: type, range, step, no grant, unknown tag; replay
    assert_eq!(n.request("olga", "k2", TANK, "Setpoint_pct", json!("80")).1["reason"], "write.type");
    assert_eq!(n.request("olga", "k3", TANK, "Setpoint_pct", json!(101)).1["reason"], "write.range");
    assert_eq!(n.request("olga", "k4", TANK, "Level_pct", json!(5)).1["reason"], "write.no_grant");
    assert_eq!(n.request("olga", "k5", TANK, "Nope", json!(5)).0, 404);
    assert_eq!(n.request("olga", "k1", TANK, "Setpoint_pct", json!(76)).1["reason"], "write.replay");
    assert_eq!(n.value(TANK, "Setpoint_pct"), json!(75.0));

    // two-person: pending, not by the requester, then an admin
    let (code, p) = n.request("olga", "k6", PUMP, "RunHours", json!(1200));
    assert_eq!((code, p["state"].clone()), (202, json!("pending")), "{p}");
    let id2 = p["request_id"].as_str().unwrap().to_string();
    assert_eq!(n.http("GET", "/api/v1/writes?state=pending", "olga", None).1["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        n.http("POST", &format!("/api/v1/writes/{id2}/approve"), "olga", None).1["reason"],
        "write.same_principal"
    );
    let (code, done) = n.http("POST", &format!("/api/v1/writes/{id2}/approve"), "ada", None);
    assert_eq!(
        (code, done["state"].clone(), done["approver"].clone()),
        (200, json!("written"), json!("ada")),
        "{done}"
    );
    assert_eq!(n.value(PUMP, "RunHours"), json!(1200));

    // maintenance_only: refused, then an admin opens a window (8 h cap) and the write goes through
    assert_eq!(n.request("ada", "k7", PUMP, "Speed_rpm", json!(500)).1["reason"], "write.maintenance_closed");
    let win = |who: &str, hours: f64| {
        n.http(
            "POST",
            "/api/v1/writes/maintenance",
            who,
            Some(&json!({"device": PUMP, "hours": hours, "reason": "e2e"})),
        )
    };
    assert_eq!(win("olga", 1.0).0, 403);
    assert_eq!(win("ada", 9.0).0, 422);
    assert_eq!(win("ada", 8.0).0, 200);
    // the simulated speed follows a sine wave: a write must come inside the grant's step, which is wide here
    let (code, done) = n.request("ada", "k8", PUMP, "Speed_rpm", json!(500));
    assert_eq!((code, done["state"].clone()), (200, json!("written")), "{done}");

    // the audit trail: every line chained, who and role present, request then sending then done
    assert!(n.audit_verify(), "the audit chain verifies");
    let lines = n.audit_lines();
    let actions: Vec<&str> = lines.iter().map(|l| l["action"].as_str().unwrap()).collect();
    for a in ["write.request", "write.sending", "write.done", "write.refused", "write.maintenance_open"] {
        assert!(actions.contains(&a), "no {a} line in {actions:?}");
    }
    let approved = lines
        .iter()
        .find(|l| l["action"] == "write.done" && l["detail"]["approver"] == "ada")
        .expect("the two-person write is audited with its approver");
    assert_eq!(approved["who"], "olga");
    let st = n.http("GET", "/api/v1/writes/status", "vera", None).1;
    assert_eq!(st["counters"]["written"], json!(3), "{st}");
}

#[test]
fn the_kill_switch_stops_writes_and_survives_a_restart() {
    let mut n = node("kill", true, true);
    let (_, p) = n.request("olga", "a1", PUMP, "RunHours", json!(2000));
    let id = p["request_id"].as_str().unwrap().to_string();
    let (code, out) = n.http("POST", "/api/v1/writes/off", "omar", Some(&json!({"reason": "e2e kill"})));
    assert_eq!((code, out["cancelled"].clone()), (200, json!(1)), "{out}");
    assert!(n.dir.join("cfg/writes.disabled").exists());
    assert_eq!(
        n.http("POST", &format!("/api/v1/writes/{id}/approve"), "ada", None).0,
        409,
        "the pending request was cancelled"
    );
    assert_eq!(n.request("olga", "a2", TANK, "Setpoint_pct", json!(80)).1["reason"], "write.killswitch");
    assert_eq!(n.http("GET", "/api/v1/writes/status", "vera", None).1["kill_switch"], json!(true));
    // a restart does not turn it back on; neither does a reload
    n.stop();
    n.start();
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    assert_eq!(n.request("olga", "a3", TANK, "Setpoint_pct", json!(80)).1["reason"], "write.killswitch");
    assert_eq!(n.value(TANK, "Setpoint_pct"), json!(70.0), "nothing was written");
    assert!(n.audit_lines().iter().any(|l| l["action"] == "write.killswitch" && l["who"] == "omar"));
    // an operator does not turn writes on again
    let (code, r) = n.http("POST", "/api/v1/writes/on", "omar", Some(&json!({"password": password("omar")})));
    assert_eq!((code, &r["reason"]), (403, &json!("role")), "{r}");
    // deleting the file on the node does
    std::fs::remove_file(n.dir.join("cfg/writes.disabled")).unwrap();
    assert_eq!(n.request("olga", "a4", TANK, "Setpoint_pct", json!(80)).0, 200);
    assert!(n.audit_verify());
}

/// Whoever has `writes.switch` turns writes on, with their password once more: an admin, and who got it from one.
#[test]
fn an_admin_gives_the_switch_away_and_it_takes_the_password() {
    let n = node("switch", true, false);
    let chief = json!({"name": "chief", "permissions": ["writes.switch", "node.operate"]});
    let (code, said) = n.http("POST", "/api/v1/roles", "ada", Some(&chief));
    assert_eq!(code, 201, "{said}");
    let (code, said) = n.http("PATCH", "/api/v1/users/omar", "ada", Some(&json!({"role": "chief"})));
    assert_eq!(code, 200, "{said}");
    until("the engine to know the role", 15, || {
        n.forget_session("omar"); // another role signs them out
        n.http("GET", "/api/v1/whoami", "omar", None).1["role"] == "chief"
    });
    let on = |body: Value| n.http("POST", "/api/v1/writes/on", "omar", Some(&body));
    assert_eq!(on(json!({})).0, 422);
    assert_eq!(on(json!({"password": "not it"})).1["reason"], "wrong_current");
    assert_eq!(n.http("GET", "/api/v1/writes/status", "vera", None).1["enabled"], false);
    let (code, done) = on(json!({"password": password("omar")}));
    assert_eq!((code, &done["needs_reload"]), (200, &json!(true)), "{done}");
    assert_eq!(n.http("POST", "/api/v1/reload", "omar", None).0, 200);
    assert_eq!(n.request("olga", "s1", TANK, "Setpoint_pct", json!(75)).0, 200, "the grants say what can be written");
    // and the kill switch goes the same way
    assert_eq!(n.http("POST", "/api/v1/writes/off", "olga", Some(&json!({"reason": "e2e"}))).0, 200);
    let (code, done) = on(json!({"password": password("omar")}));
    assert_eq!((code, &done["kill_switch_removed"], &done["needs_reload"]), (200, &json!(true), &json!(false)));
    assert!(!n.dir.join("cfg/writes.disabled").exists());
    // the same for the admin
    assert_eq!(n.http("POST", "/api/v1/writes/off", "olga", Some(&json!({"reason": "e2e"}))).0, 200);
    let ada = |body: Value| n.http("POST", "/api/v1/writes/on", "ada", Some(&body));
    assert_eq!(ada(json!({"password": "not it"})).1["reason"], "wrong_current");
    assert_eq!(ada(json!({"password": password("ada")})).1["kill_switch_removed"], true);
    let lines = n.audit_lines();
    for action in ["writes.switch_on", "write.killswitch_off"] {
        assert!(lines.iter().any(|l| l["action"] == action && l["who"] == "omar"), "{action}");
    }
    assert!(!format!("{lines:?}").contains(&password("omar")), "no password in the audit log");
    assert!(n.audit_verify());
}

/// Access to one station: its values are read and written, and the other station is not there.
#[test]
fn somebody_with_access_to_one_station_writes_there_only() {
    let mut project = project(true);
    let mut other = project["channels"][0].clone();
    other["name"] = json!("Other");
    for device in other["devices"].as_array_mut().unwrap() {
        let name = device["name"].as_str().unwrap().to_string();
        device["id"] = json!(format!("Other/{name}"));
        device["channel"] = json!("Other");
        device["publish"]["sub_device_id"] = json!(format!("OTHER_{}", name.to_uppercase()));
    }
    project["channels"].as_array_mut().unwrap().push(other);
    let n = Node::with_project("station", project, true);
    let (station, tank) = TANK.split_once('/').unwrap();
    let there = format!("Other/{tank}");
    let give = |stations: Value| {
        let (code, said) = n.http("PATCH", "/api/v1/users/omar", "ada", Some(&json!({"stations": stations})));
        assert_eq!(code, 200, "{said}");
        until("the engine to know the access", 15, || {
            n.forget_session("omar");
            n.http("GET", "/api/v1/whoami", "omar", None).1["stations"].is_object()
        });
    };
    give(json!({station: ["write"]}));
    assert_eq!(n.http("GET", "/api/v1/channels", "omar", None).1["channels"].as_array().unwrap().len(), 1);
    let (code, said) = n.request("omar", "st1", &there, "Setpoint_pct", json!(75));
    assert_eq!((code, &said["reason"]), (404, &json!("write.unknown_device")), "{said}");
    let (code, p) = n.request("omar", "st2", TANK, "Setpoint_pct", json!(75));
    assert_eq!((code, &p["state"]), (200, &json!("previewed")), "{p}");
    let path = format!("/api/v1/writes/{}/confirm", p["request_id"].as_str().unwrap());
    let (code, done) = n.http("POST", &path, "omar", Some(&json!({"token": p["token"], "value": 75})));
    assert_eq!((code, &done["state"]), (200, &json!("written")), "{done}");
    assert_eq!((n.value(TANK, "Setpoint_pct"), n.value(&there, "Setpoint_pct")), (json!(75.0), json!(70.0)));
    // the requests of the other station are not heard of
    assert_eq!(n.request("olga", "st3", &there, "Setpoint_pct", json!(80)).0, 200);
    let list = n.http("GET", "/api/v1/writes", "omar", None).1;
    assert!(!list.to_string().contains("Other/"), "{list}");
    // one that waits is cancelled when the access goes
    let (code, waits) = n.request("omar", "st4", PUMP, "RunHours", json!(1200));
    assert_eq!((code, &waits["state"]), (202, &json!("pending")), "{waits}");
    give(json!({"Other": ["write"]}));
    let id = waits["request_id"].as_str().unwrap();
    let approved = n.http("POST", &format!("/api/v1/writes/{id}/approve"), "ada", None);
    assert_ne!(approved.1["state"], "written", "{approved:?}");
    assert_ne!(n.value(PUMP, "RunHours"), json!(1200));
    assert!(n.audit_verify());
}

#[test]
fn writes_are_off_by_default_even_with_grants_in_the_project() {
    // the node does not enable them
    let n = node("off", true, false);
    let st = n.http("GET", "/api/v1/writes/status", "vera", None).1;
    assert_eq!((st["built"].clone(), st["enabled"].clone()), (json!(true), json!(false)));
    let (code, r) = n.request("olga", "o1", TANK, "Setpoint_pct", json!(80));
    assert_eq!((code, r["reason"].clone()), (403, json!("write.node_disabled")));
    assert_eq!(n.value(TANK, "Setpoint_pct"), json!(70.0));
    // and a node that enables them but whose project has no grants has nothing to write
    let n2 = node("nogrant", false, true);
    let (code, r) = n2.request("olga", "o2", TANK, "Setpoint_pct", json!(80));
    assert_eq!((code, r["reason"].clone()), (403, json!("write.device_disabled")));
    assert_eq!(n2.value(TANK, "Setpoint_pct"), json!(70.0));
}

/// A browser cannot set `Date`: it sends `X-Request-Date`. Same ±60 s rule, and both headers must agree.
#[test]
fn the_request_time_may_come_in_x_request_date() {
    let n = node("xdate", true, true);
    let body = json!({"device": TANK, "tag": "Setpoint_pct", "value": 60});
    let fmt = |secs: i64| {
        (chrono::Utc::now() + chrono::Duration::seconds(secs)).format("%a, %d %b %Y %H:%M:%S GMT").to_string()
    };
    let ask = |key: &str, headers: Vec<(&str, String)>| {
        let mut h = vec![("Idempotency-Key", key.to_string())];
        h.extend(headers);
        n.try_http("POST", "/api/v1/writes/request", Some("olga"), &h, Some(&body)).expect("http")
    };
    // only X-Request-Date: accepted
    let (code, p) = ask("x1", vec![("X-Request-Date", fmt(0))]);
    assert_eq!((code, p["state"].clone()), (200, json!("previewed")), "{p}");
    // neither: refused, and the text names both
    let (code, r) = ask("x2", vec![]);
    assert_eq!((code, r["reason"].clone()), (422, json!("write.bad_request")), "{r}");
    assert!(r["detail"].as_str().unwrap().contains("X-Request-Date"), "{r}");
    // stale and future times are refused whichever header carries them
    for (key, header, secs) in [("x3", "X-Request-Date", -120), ("x4", "X-Request-Date", 120), ("x5", "Date", -120)] {
        let (code, r) = ask(key, vec![(header, fmt(secs))]);
        assert_eq!((code, r["reason"].clone()), (409, json!("write.replay")), "{header} {secs}: {r}");
    }
    // both present and different: refused; both present and equal: accepted
    let (code, r) = ask("x6", vec![("Date", fmt(0)), ("X-Request-Date", fmt(-30))]);
    assert_eq!((code, r["reason"].clone()), (422, json!("write.bad_request")), "{r}");
    let same = fmt(0);
    let (code, r) = ask("x7", vec![("Date", same.clone()), ("X-Request-Date", same)]);
    assert_eq!(code, 200, "{r}");
    // an unparsable value is refused
    assert_eq!(ask("x8", vec![("X-Request-Date", "yesterday".to_string())]).0, 422);
    assert_eq!(n.value(TANK, "Setpoint_pct"), json!(70.0), "nothing was written");
}

/// The quickstart project with (or without) grants, on a node whose writes switch is `writes_enabled`.
fn node(name: &str, grants: bool, writes_enabled: bool) -> Node {
    Node::with_project(name, project(grants), writes_enabled)
}

/// Several values in one request (D-759): one preview and one confirmation; one that is refused refuses them all.
#[test]
fn several_values_are_written_with_one_confirmation() {
    let mut project = project(true);
    for d in project["channels"].as_array_mut().unwrap().iter_mut().flat_map(|c| c["devices"].as_array_mut().unwrap()) {
        for t in d["tags"].as_array_mut().unwrap().iter_mut().filter(|t| t["name"] == "RunHours") {
            t["write"]["confirm"] = json!("none");
        }
    }
    let n = Node::with_project("batch", project, true);
    let ask = |who: &str, key: &str, items: Value| {
        let date = Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string();
        let headers = [("Idempotency-Key", key.to_string()), ("Date", date)];
        n.try_http("POST", "/api/v1/writes/batch", Some(who), &headers, Some(&json!({"items": items}))).expect("http")
    };
    let items = |level: i64| json!([{"device": PUMP, "tag": "RunHours", "value": 1200}, {"device": TANK, "tag": "Setpoint_pct", "value": level}]);
    assert_eq!(ask("vera", "b0", items(75)).0, 403, "a viewer cannot write");
    let hours = n.value(PUMP, "RunHours");
    let (code, r) = ask("olga", "b1", items(101));
    assert_eq!((code, r["reason"].clone()), (422, json!("write.range")), "{r}");
    assert_eq!((&r["items"][0]["reason"], &r["items"][1]["reason"]), (&Value::Null, &json!("write.range")), "{r}");
    assert_eq!(ask("olga", "b2", json!([])).1["reason"], "write.bad_request");
    for (key, wrong) in [("b3", json!("x")), ("b4", json!([{"device": TANK, "tag": "Setpoint_pct"}]))] {
        assert_eq!(ask("olga", key, wrong).0, 422, "{key}");
    }

    let (code, p) = ask("olga", "b5", items(75));
    assert_eq!((code, p["state"].clone()), (200, json!("previewed")), "{p}");
    assert_eq!((n.value(PUMP, "RunHours"), n.value(TANK, "Setpoint_pct")), (hours, json!(70.0)), "nothing is written");
    let path = format!("/api/v1/writes/batch/{}/confirm", p["batch_id"].as_str().unwrap());
    let confirm = |values: Value| n.http("POST", &path, "olga", Some(&json!({"token": p["token"], "values": values})));
    assert_eq!(confirm(json!([1200, 76])).1["reason"], "write.token");
    let (code, done) = confirm(json!([1200, 75]));
    assert_eq!((code, &done["state"], &done["written"]), (200, &json!("written"), &json!(2)), "{done}");
    assert_eq!((n.value(PUMP, "RunHours"), n.value(TANK, "Setpoint_pct")), (json!(1200), json!(75.0)));
    assert_eq!(confirm(json!([1200, 75])).0, 409, "a token works once");
    assert!(n.audit_verify(), "the audit chain verifies");
}

/// A tag is made writable without touching a file (D-757): an admin sets its grant and switches the device on, an operator
/// then sees it in the list and writes it, and the admin makes it read-only again.
#[test]
fn an_admin_makes_a_tag_writable_over_the_api_and_an_operator_writes_it() {
    let mut n = node("setgrant", false, true);
    let device = "/api/v1/devices/Water%20Plant%2FTank1";
    let (grant_path, switch_path) = (format!("{device}/write-grants/Setpoint_pct"), format!("{device}/writes"));
    let grant = json!({"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 100, "confirm": "single",
        "allowed": [70, 75], "labels": [{"value": 70, "label": "Normal"}, {"value": 75, "label": "Rain"}]});
    assert_eq!(n.http("GET", "/api/v1/writes/tags", "olga", None), (200, json!({"items": []})));
    for who in ["olga", "vera"] {
        assert_eq!(n.http("PUT", &grant_path, who, Some(&grant)).0, 403, "{who} is no admin");
        assert_eq!(n.http("DELETE", &switch_path, who, None).0, 403, "{who} is no admin");
    }
    assert_eq!(n.http("GET", "/api/v1/writes/tags", "vera", None).0, 403, "a viewer writes nothing");

    let (code, out) = n.change("PUT", &grant_path, Some(&grant));
    assert_eq!(code, 200, "{out}");
    let (code, out) = n.change("PUT", &switch_path, Some(&json!({"enabled": true, "identity": "none"})));
    assert_eq!(code, 200, "{out}");
    assert_ne!(n.request("olga", "g1", TANK, "Setpoint_pct", json!(75)).0, 200, "not before the reload");
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    let tag = |n: &Node| n.http("GET", "/api/v1/writes/tags", "olga", None).1["items"][0].clone();
    until("the tag can be written", 30, || tag(&n)["can_write"] == true);
    let listed = tag(&n);
    assert_eq!((&listed["device"], &listed["tag"]), (&json!(TANK), &json!("Setpoint_pct")));
    assert_eq!(listed["write"]["labels"][1]["label"], "Rain");

    let (_, refused) = n.request("olga", "g2", TANK, "Setpoint_pct", json!(80));
    assert_ne!(refused["state"], "previewed", "80 is not one of the values: {refused}");
    let (code, p) = n.request("olga", "g3", TANK, "Setpoint_pct", json!(75));
    assert_eq!((code, p["state"].clone()), (200, json!("previewed")), "{p}");
    let path = format!("/api/v1/writes/{}/confirm", p["request_id"].as_str().unwrap());
    let (code, w) = n.http("POST", &path, "olga", Some(&json!({"token": p["token"], "value": 75})));
    assert_eq!((code, w["state"].clone()), (200, json!("written")), "{w}");
    until("the engine reads the new value", 30, || n.value(TANK, "Setpoint_pct") == json!(75.0));

    let (code, out) = n.change("DELETE", &grant_path, None);
    assert_eq!(code, 200, "{out}");
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    until("the list is empty again", 30, || {
        n.http("GET", "/api/v1/writes/tags", "olga", None).1 == json!({"items": []})
    });
    assert_ne!(n.request("olga", "g4", TANK, "Setpoint_pct", json!(70)).0, 200);
    n.stop();
}

/// A project v2 with grants, edited over the config API as the UI does (D-417, D-420): an edit that leaves the grants
/// alone keeps them and writes still work; an edit that adds, changes or drops one is refused and the file is unchanged.
#[test]
fn editing_a_device_over_the_api_keeps_its_grants_and_cannot_change_them() {
    let mut n = node("editgrants", true, true);
    let file = n.dir.join("cfg");
    let grants = |v: &Value| -> Vec<Value> {
        v["channels"][0]["devices"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|d| d["tags"].as_array().unwrap().iter().filter_map(|t| t.get("write").cloned()))
            // what the grant says, not the defaults a save writes out (max_per_minute, read_back, ...)
            .map(|g| {
                json!([
                    g["roles"],
                    g["interfaces"],
                    g["min"].as_f64(),
                    g["max"].as_f64(),
                    g["max_step"].as_f64(),
                    g["confirm"],
                    g["maintenance_only"].as_bool().unwrap_or(false)
                ])
            })
            .collect()
    };
    let read = |dir: &Path| -> Value { opentag_core::config::store::project(dir).unwrap() };
    let before = read(&file);
    assert_eq!(grants(&before).len(), 3, "the three grants of the quickstart project");

    // a field of the device and of a granted tag changes; the grants are what they were
    let dev_path = "/api/v1/devices/Water%20Plant%2FTank1";
    assert_eq!(n.change("PATCH", dev_path, Some(&json!({"scan_ms": 2000}))).0, 200);
    let tag_path = format!("{dev_path}/tags/Setpoint_pct");
    let (code, out) = n.change("PATCH", &tag_path, Some(&json!({"description": "setpoint"})));
    assert_eq!(code, 200, "{out}");
    let after = read(&file);
    assert_eq!(grants(&after), grants(&before), "grants are untouched by an edit that does not mention them");
    assert_eq!(after["channels"][0]["devices"][0]["scan_ms"], json!(2000));
    assert_eq!(after["channels"][0]["devices"][0]["writes"], before["channels"][0]["devices"][0]["writes"]);

    // what the UI does: read the device, change a field, put it back whole: the grants come with it
    let (code, got) = n.http("GET", dev_path, "ada", None);
    assert_eq!(code, 200, "{got}");
    let mut whole = got["device"].clone();
    assert!(whole["tags"][0].is_object(), "the editable document has its tags: {whole}");
    whole["scan_ms"] = json!(3000);
    let (code, out) = n.change("PUT", dev_path, Some(&whole));
    assert_eq!(code, 200, "a device read from the API and put back whole is accepted: {out}");
    assert_eq!(grants(&read(&file)), grants(&before), "the whole device came back with its grants");

    // refused, and the file stays as it was: change a grant, add one, drop one
    let (code, out) = n.change(
        "PATCH",
        &tag_path,
        Some(&json!({"write": {"roles": ["viewer"], "interfaces": ["rest"], "min": 0, "max": 100000}})),
    );
    assert_eq!((code, out.to_string().contains("grant")), (422, true), "{out}");
    let level = format!("{dev_path}/tags/Level_pct");
    let (code, out) = n.change(
        "PATCH",
        &level,
        Some(&json!({"write": {"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 100}})),
    );
    assert_eq!(code, 422, "a grant cannot be added by an edit of the tag: {out}");
    let mut stripped = whole.clone();
    for t in stripped["tags"].as_array_mut().unwrap() {
        t.as_object_mut().unwrap().remove("write");
    }
    // an editor that does not know about grants does not lose them (and is not refused): they are carried over
    let (code, out) = n.change("PUT", dev_path, Some(&stripped));
    assert_eq!(code, 200, "a device put back without its grants keeps them: {out}");
    assert_eq!(grants(&read(&file)), grants(&before), "the grants are still there");
    // but dropping one on purpose is refused, and the file stays as it was
    let mut dropped = whole.clone();
    dropped["tags"][4]["write"] = Value::Null;
    let snapshot = read(&file);
    let (code, out) = n.change("PUT", dev_path, Some(&dropped));
    assert_eq!(
        (code, out.to_string().contains("grant")),
        (422, true),
        "a grant cannot be dropped by an edit of the device: {out}"
    );
    assert_eq!(read(&file), snapshot, "nothing was written by a refused edit");

    // the node still runs on the grants: reload, then a write goes through, on a value that was read after the reload
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    let reloaded = Utc::now();
    until("the tank is read again", 30, || {
        let read = n.http("GET", &format!("{dev_path}/values"), "vera", None).1["Setpoint_pct"]["source_ts"].clone();
        read.as_str().is_some_and(|ts| ts.parse::<DateTime<Utc>>().unwrap() > reloaded)
    });
    let (code, p) = n.request("olga", "e1", TANK, "Setpoint_pct", json!(75));
    assert_eq!((code, p["state"].clone()), (200, json!("previewed")), "{p}");
    n.stop();
    n.start();
    let (code, p) = n.request("olga", "e2", TANK, "Setpoint_pct", json!(75));
    assert_eq!((code, p["state"].clone()), (200, json!("previewed")), "grants survive a restart: {p}");

    // a grant can also be imported on the node: check it, reload, and the new limit is in force
    let mut doc = read(&file);
    let tags = doc["channels"][0]["devices"][0]["tags"].as_array_mut().unwrap();
    let sp = tags.iter_mut().find(|t| t["name"] == "Setpoint_pct").unwrap();
    sp["write"]["max"] = json!(90);
    put(&file, "project.json", doc.to_string());
    let (code, text) = n.cli(&["check"]);
    assert_eq!(code, 0, "check: {text}");
    assert_eq!(
        n.request("olga", "e3", TANK, "Setpoint_pct", json!(95)).1["reason"],
        json!(null),
        "before the reload: old max"
    );
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    assert_eq!(n.request("olga", "e4", TANK, "Setpoint_pct", json!(95)).1["reason"], "write.range");
    assert!(n.audit_verify());
}
