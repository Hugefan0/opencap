//! `copy_of` (D-812): the MQTT output of the node as a stream, what the answer says about it, and what is refused.

use std::sync::Arc;

use opentag_core::config::{Permission, Permissions};
use serde_json::{json, Value};

use crate::client::{detail, Api, Dir, ADMIN, OPERATOR, VIEWER};
use crate::engine::Engine;
use crate::roles::add;

const STREAMS: &str = "/api/v1/streams";
const COPY: &str = "/api/v1/streams/_copy";
const VARIABLE: &str = "PLANT_BROKER_PASSWORD";

const NODE: &str = "instance: t
mqtt: {host: broker.example, port: 8883, tls: true, username: edge, password_env: PLANT_BROKER_PASSWORD, qos: 1}
connections:
  erp: {type: http, base_url: https://erp.example/in}
  other: {type: mqtt, host: 192.0.2.30, port: 1883}
";

fn device(name: &str, publish: Value) -> Value {
    json!({"id": format!("Plant A/{name}"), "channel": "Plant A", "name": name, "driver": "simulator", "host": "192.0.2.1",
           "port": 502, "publish": publish, "tags": [{"name": "FLOW_1", "address": "1", "dtype": "float32"}]})
}

fn setup_with(devices: Value, node: &str) -> (Dir, Api) {
    let project =
        json!({"version": 2, "revision": 1, "name": "p", "channels": [{"name": "Plant A", "devices": devices}]});
    let d = Dir::with_project(&project, node);
    let a = Api::of(Arc::new(Engine::default()), &d);
    (d, a)
}

/// Two devices that send in the same way, one of them to a topic of its own.
fn setup() -> (Dir, Api) {
    let own = json!({"sub_device_id": "S2", "topic": "special/two"});
    setup_with(json!([device("PLC1", json!({"sub_device_id": "S1"})), device("PLC2", own)]), NODE)
}

fn codes(differences: &Value) -> Vec<&str> {
    let list = differences.as_array().unwrap().iter();
    list.inspect(|d| assert!(d["text"].as_str().unwrap().ends_with('.'), "{d}"))
        .map(|d| d["code"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_copy_is_an_ordinary_stream_that_is_off_with_a_connection_and_says_what_differs() {
    let (d, a) = setup();
    let rev = a.revision().await;
    let plan = a.get(COPY).by(VIEWER).await.expect(200);
    assert_eq!(a.revision().await, rev, "a look changes nothing");
    assert_eq!(plan["revision"], json!(rev));
    assert_eq!(plan["connection"], json!({"name": "mqtt", "new": true, "address": "broker.example:8883"}));
    assert_eq!((plan["parts"].as_array().unwrap().len(), &plan["left_out"]), (1, &json!([])));

    let body = json!({"copy_of": "_default", "id": "mine", "name": "Mine"});
    let made = a.post(STREAMS).by(ADMIN).at(&rev).json(body).await;
    assert_eq!(made.header("Location"), "/api/v1/streams/mine");
    let made = made.expect(201);
    assert_eq!((&made["action"], &made["files"]), (&json!("stream.create"), &json!(["project.json", "node.yaml"])));
    // no secret, and not where one is
    for answer in [&made, &plan] {
        assert!(!answer.to_string().contains(VARIABLE), "{answer}");
    }

    let stream = a.read("/api/v1/streams/mine").await;
    assert_eq!((&stream["enabled"], &stream["name"]), (&json!(false), &json!("Mine")));
    assert_eq!(stream["select"]["include"], json!(["device:Plant A/PLC1", "device:Plant A/PLC2"]));
    assert_eq!(
        stream["trigger"],
        json!({"kind": "interval", "every_ms": 10000, "align": "none", "offset_ms": 0, "per": "device"})
    );
    let sink = &stream["sink"];
    assert_eq!(
        (&sink["connection"], &sink["qos"], sink.get("retain"), &sink["topic"]),
        (&json!("mqtt"), &json!(1), None, &json!("opentag/{{channel | topic_level}}/{{device | topic_level}}/data"))
    );
    let source = stream["shape"]["source"].as_str().unwrap();
    assert!(source.contains("\"special/two\"") && source.contains("\"S1\""), "{source}");
    assert_eq!(stream, {
        let mut planned = plan["parts"][0]["stream"].clone();
        (planned["id"], planned["name"]) = (json!("mine"), json!("Mine"));
        planned
    });

    // what is not the same, in the plan and in the answer
    let copy = &made["copy"];
    assert_eq!(copy["differences"], plan["parts"][0]["differences"]);
    assert_eq!(
        codes(&copy["differences"]),
        ["number_text", "rounding_ties", "not_a_number", "fixed_settings", "devices", "status", "delivery"]
    );
    assert!(copy["note"].as_str().unwrap().contains("publish.enabled"), "{copy}");

    // the connection is there with the login of the original, named and not shown
    let node = d.text("node.yaml");
    assert_eq!(node.matches(VARIABLE).count(), 2, "{node}");
    let connection = a.get("/api/v1/connections/mqtt").by(ADMIN).await.expect(200);
    assert!(connection.to_string().contains("broker.example"), "{connection}");
    let entry = d.audited().pop().unwrap();
    assert_eq!((&entry["action"], &entry["target"]), (&json!("stream.create"), &json!("mine")));
    assert!(entry.to_string().contains("connections.mqtt") && !entry.to_string().contains(VARIABLE), "{entry}");

    // the next copy uses it, under the next free id
    let rev = a.revision().await;
    a.post(STREAMS).by(ADMIN).at(&rev).json(json!({"copy_of": "_default", "id": "mine"})).await.expect(409);
    let again = a.post(STREAMS).by(ADMIN).at(&rev).json(json!({"copy_of": "_default"})).await.expect(201);
    assert_eq!((&again["target"], &again["files"]), (&json!("mqtt-copy"), &json!(["project.json"])));
    assert_eq!(again["copy"]["connection"], json!({"name": "mqtt", "new": false, "address": null}));
}

#[tokio::test]
async fn a_copy_that_is_switched_on_next_to_the_original_is_warned_about() {
    let (_d, a) = setup();
    let warned = |answer: &Value| {
        let warnings = answer["warnings"].as_array().unwrap().iter().map(|w| w.as_str().unwrap().to_string());
        warnings.filter(|w| w.starts_with("stream mine: ")).collect::<Vec<_>>()
    };
    let made = a.edit("POST", STREAMS, json!({"copy_of": "_default", "id": "mine"})).await.expect(201);
    assert!(warned(&made).is_empty(), "it is off: {made}");
    let on = a.edit("PATCH", "/api/v1/streams/mine", json!({"enabled": true})).await.expect(200);
    let said = warned(&on);
    assert!(said.len() == 1 && said[0].contains("2 device(s): Plant A/PLC1, Plant A/PLC2"), "{said:?}");
    // the original is switched off device by device
    let off = json!({"publish": {"enabled": false}});
    let one = a.edit("PATCH", "/api/v1/devices/Plant%20A%2FPLC1", off.clone()).await.expect(200);
    assert!(warned(&one)[0].contains("1 device(s): Plant A/PLC2"), "{one}");
    let two = a.edit("PATCH", "/api/v1/devices/Plant%20A%2FPLC2", off).await.expect(200);
    assert!(warned(&two).is_empty(), "{two}");
    // and then there is nothing left to copy
    let refused = a.edit("POST", STREAMS, json!({"copy_of": "_default"})).await.expect(422);
    assert_eq!(refused["detail"][0]["loc"], json!(["body", "copy_of"]));
    assert!(refused["detail"][0]["msg"].as_str().unwrap().contains("publish.enabled is false"), "{refused}");
}

#[tokio::test]
async fn devices_that_send_in_different_ways_are_a_stream_each() {
    let change = json!({"mode": "on_change", "deadband": 0.5, "heartbeat_ms": 30000, "include_system_tags": true});
    let gateway = json!({"format": "iotgw_json", "interval_ms": 2000});
    let odd = json!({"topic": "a/#/b"});
    let devices = json!([
        device("A", json!({})),
        device("B", change),
        device("C", gateway),
        device("D", json!({})),
        device("E", odd),
        device("F", json!({"enabled": false}))
    ]);
    let (_d, a) = setup_with(devices, NODE);
    let plan = a.read(COPY).await;
    let parts = plan["parts"].as_array().unwrap();
    let devices: Vec<&Value> = parts.iter().map(|p| &p["devices"]).collect();
    assert_eq!(devices, [&json!(["Plant A/A", "Plant A/D"]), &json!(["Plant A/B"]), &json!(["Plant A/C"])], "{plan}");
    let left: Vec<&Value> = plan["left_out"].as_array().unwrap().iter().map(|l| &l["device"]).collect();
    assert_eq!(left, [&json!("Plant A/E"), &json!("Plant A/F")]);

    // which of them is asked for, and never guessed
    let refused = a.edit("POST", STREAMS, json!({"copy_of": "_default"})).await.expect(422);
    assert_eq!(refused["detail"][0]["loc"], json!(["body", "device"]));
    let said = refused["detail"][0]["msg"].as_str().unwrap();
    assert!(said.contains("3 different ways") && said.contains("\"Plant A/C\""), "{said}");
    let copy = |device: &str| json!({"copy_of": "_default", "device": device});
    for (device, why) in [("Plant A/E", "topic"), ("Plant A/F", "publish.enabled"), ("Plant A/X", "no device")] {
        let refused = a.edit("POST", STREAMS, copy(device)).await.expect(422);
        assert!(refused["detail"][0]["msg"].as_str().unwrap().contains(why), "{refused}");
    }
    let made = a.edit("POST", STREAMS, copy("Plant A/B")).await.expect(201);
    assert_eq!((&made["copy"]["devices"], &made["copy"]["other_parts"]), (&json!(["Plant A/B"]), &json!(2)));
    assert_eq!(made["copy"]["left_out"], plan["left_out"]);
    let trigger = json!({"kind": "on_change", "deadband": {"absolute": 0.5}, "per": "device", "heartbeat_ms": 30000});
    assert_eq!((&made["data"]["trigger"], &made["data"]["select"]["system"]), (&trigger, &json!(true)));
    let told = codes(&made["copy"]["differences"]);
    assert!(told.contains(&"more_changes") && told.contains(&"first_message"), "{told:?}");
}

#[tokio::test]
async fn what_cannot_be_copied_is_refused_with_the_reason() {
    let (d, a) = setup();
    let rev = a.revision().await;
    a.edit("POST", STREAMS, json!({"copy_of": "_default", "id": "mine", "connection": "other"})).await.expect(201);
    let before = a.revision().await;
    assert_ne!(rev, before);
    for (body, at, why) in [
        (json!({"copy_of": "_sparkplug"}), "copy_of", "births, deaths"),
        (json!({"copy_of": "mine"}), "copy_of", "not a built-in output"),
        (json!({"copy_of": "_default", "connection": "erp"}), "connection", "a http connection"),
        (json!({"copy_of": "_default", "connection": "none"}), "connection", "no connection named"),
    ] {
        let refused = a.edit("POST", STREAMS, body).await.expect(422);
        assert_eq!(refused["detail"][0]["loc"], json!(["body", at]), "{refused}");
        assert!(refused["detail"][0]["msg"].as_str().unwrap().contains(why), "{refused}");
    }
    // a key that does nothing is no silent wish
    let both = json!({"copy_of": "_default", "trigger": {"kind": "on_change"}});
    let refused = a.edit("POST", STREAMS, both).await.expect(422);
    assert!(refused.to_string().contains("unknown field `trigger`"), "{refused}");
    a.edit("POST", STREAMS, json!({"copy_of": 1})).await.expect(422);
    let refused = a.get("/api/v1/streams/_copy?copy_of=_sparkplug").by(VIEWER).await.expect(422);
    assert_eq!(refused["detail"][0]["loc"], json!(["query", "copy_of"]));
    // the rules of every edit
    let copy = || json!({"copy_of": "_default", "id": "x"});
    a.post(STREAMS).by(ADMIN).json(copy()).await.expect(428);
    a.post(STREAMS).by(ADMIN).at("old").json(copy()).await.expect(412);
    for who in [VIEWER, OPERATOR] {
        a.post(STREAMS).by(who).at(&before).json(copy()).await.expect(403);
    }
    assert_eq!(a.revision().await, before);
    assert_eq!(d.text("node.yaml"), NODE);
}

#[tokio::test]
async fn a_connection_is_made_only_by_who_may_and_never_with_a_weaker_check() {
    let (d, _) = setup();
    add(&d, "engineer", Permissions::of(&[Permission::EditProject]));
    let a = Api::with(Arc::new(Engine::default()), crate::client::auth_in(&d), &d);
    let rev = a.get(STREAMS).by("engineer").await.header("ETag").trim_matches('"').to_string();
    let copy = json!({"copy_of": "_default"});
    let refused = a.post(STREAMS).by("engineer").at(&rev).json(copy).await.expect(403);
    assert!(refused["reason"] == "role" && detail(&refused).contains("node.settings"), "{refused}");
    let over = json!({"copy_of": "_default", "connection": "other"});
    a.post(STREAMS).by("engineer").at(&rev).json(over).await.expect(201);

    // a private authority of the original is not dropped on the way
    let node = NODE.replace("qos: 1", "qos: 1, ca_file: plant-ca.pem");
    let (_d, a) = setup_with(json!([device("PLC1", json!({}))]), &node);
    let refused = a.edit("POST", STREAMS, json!({"copy_of": "_default"})).await.expect(422);
    assert_eq!(refused["detail"][0]["loc"], json!(["body", "connection"]));
    assert!(refused["detail"][0]["msg"].as_str().unwrap().contains("mqtt.ca_file"), "{refused}");
    a.edit("POST", STREAMS, json!({"copy_of": "_default", "connection": "other"})).await.expect(201);
}
