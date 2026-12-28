//! `GET /api/v1/browse`, the help for an address and the check of a draft (UI-07, UI-08, D-775).

use std::sync::Arc;

use opentag_api::EngineView;
use serde_json::{json, Value};

use crate::client::{Api, Dir, ADMIN, VIEWER};
use crate::engine::api;

/// It has system tags, and refuses every address but numbers.
struct Node;

impl EngineView for Node {
    fn system_tag_names(&self, prefix: &str) -> Vec<(String, &'static str)> {
        let all = ["_System._Time", "Line 1._System._Devices", "Line 1.PLC._System._Error"];
        all.iter().filter(|p| p.starts_with(prefix)).map(|p| (p.to_string(), "bool")).collect()
    }

    fn check_device_tags(&self, device: &Value) -> Vec<(String, String)> {
        assert_eq!(
            (&device["driver"], device["tags"].as_array().unwrap().len()),
            (&json!("modbus_tcp"), 1),
            "{device}"
        );
        assert_eq!(device["params"]["unit_id"], 7, "the parameters of the device count");
        let tag = &device["tags"][0];
        let bad = tag["address"].as_str().unwrap().parse::<u32>().is_err();
        bad.then(|| (tag["name"].as_str().unwrap().to_string(), "not a register".to_string())).into_iter().collect()
    }
}

fn setup() -> (Dir, Api) {
    let tag = |name: &str| json!({"name": name, "address": "400001", "dtype": "int16"});
    let project = json!({"version": 2, "channels": [{"name": "Line 1", "devices": [
        {"id": "Line 1/PLC", "channel": "Line 1", "name": "PLC", "driver": "modbus_tcp", "host": "192.0.2.1", "port": 502,
         "params": {"unit_id": 7}, "tags": [tag("Level"), tag("Pump.Speed"), tag("Pump.Temp"), tag("validate")]}]}]});
    let d = Dir::with_project(&project, "instance: t\n");
    let a = Api::of(Arc::new(Node), &d);
    (d, a)
}

fn paths(page: &Value) -> Vec<&str> {
    page["items"].as_array().unwrap().iter().map(|i| i["path"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn a_viewer_walks_down_the_project_a_level_at_a_time() {
    let (_d, a) = setup();
    let top = a.read("/api/v1/browse").await;
    assert_eq!((paths(&top), &top["total"], &top["limit"]), (vec!["Line 1"], &json!(1), &json!(500)));
    let level = async |query: &str| a.get(&format!("/api/v1/browse?{query}")).by(VIEWER).await.expect(200);
    assert_eq!(paths(&level("path=Line%201").await), ["Line 1/PLC"]);
    assert_eq!(
        paths(&level("path=Line%201/PLC").await),
        ["Line 1/PLC/Pump", "Line 1/PLC/Level", "Line 1/PLC/validate"]
    );
    assert_eq!(paths(&level("path=Line%201/PLC/Pump&limit=1&offset=1").await), ["Line 1/PLC/Pump.Temp"]);
    assert_eq!(paths(&level("q=SPEED").await), ["Line 1/PLC/Pump.Speed"]);
    assert_eq!(level("path=Line%201&all=true").await["total"], 4);
    assert_eq!(paths(&level("path=Line%201/PLC&include_system=true").await).last(), Some(&"Line 1/PLC/_System"));
    assert_eq!(paths(&level("path=Line%201/PLC/_System&include_system=true").await), ["Line 1.PLC._System._Error"]);
    assert_eq!(paths(&level("include_system=true").await), ["Line 1", "_System"]);
    a.get("/api/v1/browse?path=Line%202").by(VIEWER).await.expect(404);
    a.get("/api/v1/browse?limit=0").by(VIEWER).await.expect(422);
    a.get("/api/v1/browse").await.expect(401);
}

#[tokio::test]
async fn a_draft_is_looked_at_and_nothing_is_written() {
    let (d, a) = setup();
    let (path, before, revision) = ("/api/v1/devices/Line 1/PLC/tags/validate", d.project(), a.revision().await);
    let of = async |draft: Value| a.post(path).by(ADMIN).json(draft).await.expect(200);
    assert_eq!(of(json!({"address": "400010", "dtype": "int16"})).await, json!({"ok": true, "reason": null}));
    // the name of a tag that is there says nothing against it: it may be the one that is edited
    assert_eq!(of(json!({"name": "Level", "address": "400010", "dtype": "int16"})).await["ok"], true);
    assert_eq!(
        of(json!({"address": "D100", "dtype": "int16"})).await,
        json!({"ok": false, "reason": "not a register"})
    );
    assert_eq!(of(json!({"address": " ", "dtype": "int16"})).await["reason"], "address must not be empty");
    let unknown = of(json!({"address": "400001", "dtype": "word"})).await;
    assert!(!unknown["ok"].as_bool().unwrap() && unknown["reason"].as_str().unwrap().contains("dtype"), "{unknown}");
    a.post(path).by(ADMIN).json(json!([1])).await.expect(422);
    a.post(path).by(VIEWER).json(json!({"address": "1", "dtype": "int16"})).await.expect(403);
    a.post("/api/v1/devices/Line 1/NOPE/tags/validate").by(ADMIN).json(json!({"address": "1"})).await.expect(404);
    assert_eq!((d.project(), a.revision().await), (before, revision));
    assert!(d.actions().is_empty(), "nothing for the audit log");
    // and a tag of this name is still a tag
    assert_eq!(a.read(path).await["tag"]["name"], "validate");
}

#[tokio::test]
async fn the_address_help_of_a_driver_has_its_forms_with_an_example_and_a_dtype() {
    let (a, _) = api();
    let help = a.read("/api/v1/drivers/modbus_tcp/address-help").await;
    let form = json!({"area": "Holding registers", "form": "4xxxxx", "example": "400001", "dtype": "int16"});
    assert_eq!(
        (&help["driver"], &help["forms"], &help["examples"]),
        (&json!("modbus_tcp"), &json!([form]), &json!(["400001"]))
    );
    a.get("/api/v1/drivers/nope/address-help").by(VIEWER).await.expect(404);
}
