//! What somebody may do: `/api/v1/roles`, and whether every route asks for the permission that the contract says.

use std::sync::Arc;

use opentag_core::accounts::{By, NewAccount, OwnRole};
use opentag_core::config::{Permission, Permissions, Role};
use opentag_core::time::Timestamp;
use serde_json::{json, Value};

use crate::client::{accounts_in, auth_in, detail, password, people_in, Api, Dir, ADMIN, OPERATOR, VIEWER};
use crate::engine::Engine;

const ROLES: &str = "/api/v1/roles";

fn project() -> Value {
    let device = json!({"name": "PLC", "driver": "simulator", "tags": [{"name": "a", "address": "RAMP(1000,0,100,1)", "dtype": "real"}]});
    json!({"version": 2, "channels": [{"name": "Line 1", "driver": "simulator", "devices": [device]}]})
}

/// Somebody with a role that the command line made: whatever it may do.
pub fn add(d: &Dir, name: &str, may: Permissions) {
    let accounts = accounts_in(d);
    let by = By::CommandLine { user: "root", now: Timestamp::now() };
    let role = Role::new(name, may).unwrap();
    accounts.create_role(&by, &OwnRole { role, description: String::new() }, &|_, _| Ok(())).unwrap();
    let new = NewAccount { name: name.into(), role, password: password(name), change_password: Some(false) };
    accounts.create(&by, &new, &|_, _| Ok(())).unwrap();
}

fn node() -> (Api, Dir) {
    let d = Dir::with_project(&project(), "instance: t\n");
    (Api::of(Arc::new(Engine::default()), &d), d)
}

/// Each permission alone, and all others: with one of those that the contract names an operation is let through, and without any of
/// them it is refused. It goes through the contract, so a new route is tested as soon as it is there.
#[tokio::test]
async fn every_route_takes_the_permissions_of_the_contract_and_no_others() {
    let d = Dir::with_project(&project(), "instance: t\n");
    drop(people_in(&d));
    let name = |one: Permission| format!("only-{}", one.as_str().replace('.', "-"));
    for one in Permission::ALL {
        add(&d, &name(one), Permissions::of(&[one]));
    }
    let a = Api::with(Arc::new(Engine::default()), auth_in(&d), &d);
    let contract = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../api/openapi.json");
    let contract: Value = serde_json::from_str(&std::fs::read_to_string(contract).unwrap()).unwrap();
    let (mut asked, mut wrong) = (0, Vec::new());
    for (path, operations) in contract["paths"].as_object().unwrap() {
        for (method, operation) in operations.as_object().unwrap() {
            let Some(takes) = operation["x-permission"].as_array() else { continue };
            // what is there, so that nothing is refused for another reason before; a change of the project lacks its `If-Match`
            let real = [("{device_id}", "Line 1/PLC"), ("{channel}", "Line 1"), ("{tag}", "a")];
            let path = real.iter().fold(path.clone(), |path, (what, with)| path.replace(what, with));
            for one in Permission::ALL {
                let may = takes.iter().any(|name| name == one.as_str() || name == "read");
                let answer = a.ask(&method.to_uppercase(), &path).by(&name(one)).await;
                let is_refused = answer.status == 403 && answer.body["reason"] == "role";
                asked += 1;
                if is_refused == may {
                    wrong.push(format!("{method} {path} with {}: {} {}", one.as_str(), answer.status, answer.body));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} of {asked}:\n{}", wrong.len(), wrong.join("\n"));
    assert!(asked > 1000, "{asked}");
}

/// The guard sees the path as it was sent, and the router reads it: writing it in another way opens nothing.
#[tokio::test]
async fn a_grant_that_is_spelled_otherwise_takes_the_same_permission() {
    let d = Dir::with_project(&project(), "instance: t\n");
    drop(people_in(&d));
    add(&d, "engineer", Permissions::of(&[Permission::EditProject]));
    let a = Api::with(Arc::new(Engine::default()), auth_in(&d), &d);
    for path in [
        "/api/v1/devices/Line%201/PLC/writes",
        "/api/v1/devices/Line%201/PLC/%77rites",
        "/api/v1/devices/Line%201%2FPLC%2Fwrites",
        "/api/v1/devices/Line%201/PLC/write%2Dgrants/a",
        "/api/v1/devices/Line%201%2FPLC%2Fwrite-grants%2Fa",
    ] {
        for method in ["PUT", "DELETE"] {
            let refused = a.ask(method, path).by("engineer").json(json!({"enabled": true})).await.expect(403);
            assert_eq!(refused["reason"], "role", "{method} {path}");
        }
    }
    // nor through the device or the tag, which are the engineer's to change
    for (path, body) in [
        ("/api/v1/devices/Line 1/PLC", json!({"writes": {"enabled": true}})),
        ("/api/v1/devices/Line 1/PLC/tags/a", json!({"write": {"roles": ["operator"], "interfaces": ["rest"]}})),
    ] {
        let revision = a.revision().await;
        let answer = a.patch(path).by("engineer").at(&revision).json(body).await;
        assert!(answer.status.is_client_error(), "{path}: {} {}", answer.status, answer.body);
    }
    assert!(!d.text("project.json").contains("write"), "{}", d.text("project.json"));
}

#[tokio::test]
async fn an_admin_makes_roles_and_gives_them_to_people() {
    let (a, d) = node();
    let lead =
        json!({"name": "shift-lead", "description": " Leads a shift ", "permissions": ["plc.write", "alarms.ack"]});
    let made = a.post(ROLES).by(ADMIN).json(lead.clone()).await.expect(201);
    let row = |permissions: &[&str]| json!({"name": "shift-lead", "description": "Leads a shift", "permissions": permissions, "built_in": false});
    assert_eq!(made, row(&["read", "alarms.ack", "plc.write"]));
    assert_eq!(a.post(ROLES).by(ADMIN).json(lead).await.expect(409)["reason"], "role_taken");

    let user = json!({"name": "zoe", "role": "shift-lead", "password": password("zoe"), "change_password": false});
    assert_eq!(a.post("/api/v1/users").by(ADMIN).json(user).await.expect(201)["role"], "shift-lead");
    let zoe = a.get("/api/v1/whoami").by("zoe").await.expect(200);
    assert_eq!((&zoe["role"], &zoe["permissions"]), (&json!("shift-lead"), &made["permissions"]));
    assert_eq!(zoe["config_writable"], false);
    // with user:password, without a session
    let basic = a.get("/api/v1/whoami").basic("zoe", &password("zoe")).await.expect(200);
    assert_eq!(basic["permissions"], made["permissions"]);

    let list = a.get(ROLES).by(ADMIN).await.expect(200);
    let names: Vec<_> =
        list["roles"].as_array().unwrap().iter().map(|r| (&r["name"], &r["accounts"], &r["built_in"])).collect();
    assert_eq!(
        json!(names),
        json!([["viewer", 1, true], ["operator", 1, true], ["admin", 1, true], ["shift-lead", 1, false]])
    );
    assert_eq!(list["permissions"], json!(Permissions::ALL.names()));
    for who in [VIEWER, OPERATOR] {
        assert_eq!(a.get(ROLES).by(who).await.expect(403)["reason"], "role");
    }

    // another set of permissions signs out who has the role, and a description does not
    let at = "/api/v1/roles/shift-lead";
    let same = json!({"description": "x", "permissions": ["plc.write", "alarms.ack"]});
    a.put(at).by(ADMIN).json(same).await.expect(200);
    a.get("/api/v1/whoami").by("zoe").await.expect(200);
    let more = json!({"description": "x", "permissions": ["plc.write", "project.edit"]});
    a.put(at).by(ADMIN).json(more).await.expect(200);
    assert_eq!(a.get("/api/v1/whoami").by("zoe").await.expect(401)["reason"], "session_ended");
    let basic = a.get("/api/v1/whoami").basic("zoe", &password("zoe")).await.expect(200);
    assert_eq!(basic["config_writable"], true);

    let used = a.delete(at).by(ADMIN).await.expect(409);
    assert!(used["reason"] == "role_in_use" && detail(&used).contains("zoe"), "{used}");
    a.patch("/api/v1/users/zoe").by(ADMIN).json(json!({"role": "viewer"})).await.expect(200);
    assert_eq!(a.delete(at).by(ADMIN).await.expect(200), json!({"deleted": "shift-lead"}));
    assert_eq!(a.delete(at).by(ADMIN).await.expect(404)["reason"], "unknown_role");
    let actions = d.actions();
    let of_roles: Vec<_> = actions.iter().filter(|action| action.starts_with("role.")).collect();
    assert_eq!(of_roles, ["role.create", "role.change", "role.change", "role.delete"]);
    let shown = a.get("/api/v1/audit").by(VIEWER).await.expect(200);
    assert!(!shown.to_string().contains("role."), "{shown}");
}

#[tokio::test]
async fn what_a_role_cannot_be_is_said() {
    let d = Dir::with_project(&project(), "instance: t\n");
    drop(people_in(&d));
    add(&d, "hr", Permissions::named(["users.manage"]).unwrap());
    let a = Api::with(Arc::new(Engine::default()), auth_in(&d), &d);
    let ask = |body: Value| a.post(ROLES).by(ADMIN).json(body);
    let built_in = json!({"name": "admin", "permissions": ["read"]});
    assert_eq!(ask(built_in).await.expect(409)["reason"], "built_in");
    // an admin gives the switch of the writes, and whoever lacks it does not
    a.post(ROLES).by(ADMIN).json(json!({"name": "chief", "permissions": ["writes.switch"]})).await.expect(201);
    let refused = a.post(ROLES).by("hr").json(json!({"name": "x", "permissions": ["writes.switch"]})).await.expect(403);
    assert_eq!(refused["reason"], "not_yours");
    for body in [
        json!({"name": "A B", "permissions": []}),
        json!({"name": "x", "permissions": ["root"]}),
        json!({"name": "x"}),
        json!({"permissions": []}),
        json!({"name": "x", "permissions": [], "admin": true}),
        json!({"name": "x", "permissions": [], "description": "d".repeat(501)}),
    ] {
        ask(body).await.expect(422);
    }
    let user = json!({"name": "zoe", "role": "nobody", "password": password("zoe")});
    a.post("/api/v1/users").by(ADMIN).json(user).await.expect(422);
    for built_in in ["viewer", "admin"] {
        let path = format!("{ROLES}/{built_in}");
        assert_eq!(a.put(&path).by(ADMIN).json(json!({"permissions": []})).await.expect(409)["reason"], "built_in");
        assert_eq!(a.delete(&path).by(ADMIN).await.expect(409)["reason"], "built_in");
    }
}
