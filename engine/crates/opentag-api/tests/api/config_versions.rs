//! The settings of the node, the versions of the configuration and the switch of PLC writes, over the API (ADR-0024).

use opentag_core::config::Permissions;
use serde_json::{json, Value};

use crate::client::{auth_in, people_in, Api, Dir, ADMIN, VIEWER};
use crate::engine::Engine;

const VERSIONS: &str = "/api/v1/config/versions";
const SETTINGS: &str = "/api/v1/node/settings";

fn node() -> (Api, Dir) {
    let d = Dir::with_project(&one_tag(), "instance: t\n");
    drop(people_in(&d));
    crate::roles::add(&d, "editor", Permissions::named(["project.edit"]).unwrap());
    let a = Api::with(std::sync::Arc::new(Engine::default()), auth_in(&d), &d);
    (a, d)
}

fn one_tag() -> Value {
    json!({"version": 2, "channels": [{"name": "Line 1", "devices": [{"id": "Line 1/PLC", "channel": "Line 1", "name": "PLC",
        "driver": "simulator", "host": "127.0.0.1", "port": 502, "tags": [{"name": "a", "address": "400001", "dtype": "int16"}]}]}]})
}

#[tokio::test]
async fn settings_are_changed_one_by_one_or_as_text_and_a_version_brings_them_back() {
    let (a, _d) = node();
    let now = a.get(SETTINGS).by(ADMIN).await.expect(200);
    let revision = now["revision"].as_str().unwrap().to_string();
    let level = now["settings"].as_array().unwrap().iter().find(|s| s["path"] == "log_level").unwrap();
    assert!(level["kind"] == "string" && level["default"] == "INFO" && level["value"].is_null(), "{level}");
    assert_eq!(a.get(SETTINGS).by("editor").await.expect(403)["reason"], "role");

    a.patch(SETTINGS).by(ADMIN).json(json!({"log_level": "DEBUG"})).await.expect(428);
    a.patch(SETTINGS).by(ADMIN).at("0").json(json!({"log_level": "DEBUG"})).await.expect(412);
    let done = a.patch(SETTINGS).by(ADMIN).at(&revision).json(json!({"log_level": "DEBUG"})).await.expect(200);
    let revision = done["revision"].as_str().unwrap();
    let locked = a.patch(SETTINGS).by(ADMIN).at(revision).json(json!({"api.users_file": "x"})).await.expect(403);
    assert!(locked.to_string().contains("on the computer of the engine only"), "{locked}");
    let switch = json!({"text": "instance: t\nwrites: {enabled: true, interfaces: [rest]}\n"});
    let refused = a.put(SETTINGS).by(ADMIN).at(revision).json(switch).await.expect(403);
    assert!(refused.to_string().contains("/api/v1/writes/on"), "{refused}");
    a.put(SETTINGS).by(ADMIN).at(revision).json(json!({"text": "instance: [\n"})).await.expect(422);
    let text = json!({"text": "instance: other\n"});
    let done = a.put(SETTINGS).by(ADMIN).at(revision).json(text).await.expect(200);

    let list = a.get(VERSIONS).by(ADMIN).await.expect(200);
    let rows = list["versions"].as_array().unwrap();
    assert!(rows.len() == 3 && rows[0]["who"] == "boss" && rows[0]["action"] == "node.settings.update", "{list}");
    let page = a.get(&format!("{VERSIONS}?limit=1&before={}", rows[0]["id"])).by(ADMIN).await.expect(200);
    assert!(page["versions"][0]["id"] == rows[1]["id"] && page["more"] == true, "{page}");
    let first = format!("{VERSIONS}/{}", rows[2]["id"]);
    let shown = a.get(&first).by(ADMIN).await.expect(200);
    assert!(shown["in_force"] == false && shown["to_go_back"]["node"]["changes"][0]["path"] == "instance", "{shown}");
    assert!(a.get(&first).by("editor").await.expect(200)["to_go_back"]["node"].is_null());
    a.get(&format!("{first}/files/node.yaml")).by("editor").await.expect(403);
    let file = a.get(&format!("{first}/files/project.json")).by("editor").await.expect(200);
    assert_eq!(file["channels"][0]["name"], "Line 1");
    a.get(&format!("{VERSIONS}/999")).by(ADMIN).await.expect(404);

    let back = format!("{first}/restore");
    let revision = done["revision"].as_str().unwrap();
    a.post(&back).by("editor").at(revision).json(json!({})).await.expect(403);
    a.post(&back).by(ADMIN).at(revision).json(json!({"writes": "both"})).await.expect(422);
    a.post(&back).by(ADMIN).at(revision).json(json!({})).await.expect(200);
    assert_eq!(a.get(SETTINGS).by(ADMIN).await.expect(200)["text"], "instance: t\n");
    // the settings are in the audit log, and not for everybody
    assert!(a.get("/api/v1/audit").by(ADMIN).await.expect(200).to_string().contains("node.settings.update"));
    let seen = a.get("/api/v1/audit").by(VIEWER).await.expect(200).to_string();
    assert!(!seen.contains("node.settings") && !seen.contains("config.restore"), "{seen}");
}

/// D-784: a secret is named by its variable. A text in its place is no setting, and no answer or log has it.
#[tokio::test]
async fn a_secret_itself_is_no_setting() {
    let (a, d) = node();
    let revision = a.get(SETTINGS).by(ADMIN).await.expect(200)["revision"].as_str().unwrap().to_string();
    let body = json!({"mqtt.password": "hunter2"});
    let refused = a.patch(SETTINGS).by(ADMIN).at(&revision).json(body).await.expect(422);
    let text = json!({"text": "instance: t\nmqtt: {password: hunter2}\n"});
    let refused_text = a.put(SETTINGS).by(ADMIN).at(&revision).json(text).await.expect(422);
    assert!(!format!("{refused}{refused_text}").contains("hunter2"), "{refused} {refused_text}");
    assert!(!d.text("node.yaml").contains("hunter2"));
}
