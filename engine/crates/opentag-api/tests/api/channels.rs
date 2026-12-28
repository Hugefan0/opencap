//! The edits of the project, from a channel to a tag: who may make them, the revision they need, and their record.

use std::sync::Arc;

use serde_json::json;

use crate::client::{detail, empty_project, revision, Api, Dir, ADMIN, OPERATOR, VIEWER};
use crate::engine::Engine;

/// The API of an empty project.
fn new_project() -> (Dir, Api) {
    let d = Dir::with_project(&empty_project(), "instance: t\n");
    let a = Api::of(Arc::new(Engine::default()), &d);
    (d, a)
}

#[tokio::test]
async fn an_edit_needs_an_admin_and_the_revision_they_have_seen() {
    let (d, a) = new_project();
    let (path, new, rev) = ("/api/v1/channels", json!({"name": "B"}), a.revision().await);
    let post = || a.post(path).json(new.clone());
    post().at(&rev).await.expect(401);
    post().at(&rev).by(VIEWER).await.expect(403);
    post().at(&rev).by(OPERATOR).await.expect(403);
    post().by(ADMIN).await.expect(428);
    post().by(ADMIN).at("old").await.expect(412);
    let refused = a.post(path).by(ADMIN).at(&rev).body("{").await.expect(422);
    assert_eq!(refused["detail"][0]["type"], "json_invalid", "{refused}");
    assert_eq!((a.revision().await, d.audited().len()), (rev.clone(), 0), "a refused edit does nothing");

    let made = post().by(ADMIN).at(&rev).await;
    let etag = made.header("ETag").to_string();
    let made = made.expect(201);
    assert_eq!(made["files"], json!(["project.json"]));
    assert_eq!(etag, format!("\"{}\"", revision(&made)), "the revision to send with the next edit");
    assert_eq!(a.revision().await, revision(&made));
    post().by(ADMIN).at(&revision(&made)).await.expect(409);
}

#[tokio::test]
async fn channels_devices_and_tags_are_made_changed_and_deleted_and_the_audit_log_has_it_all() {
    let (d, a) = new_project();
    a.edit("POST", "/api/v1/channels", json!({"name": "B"})).await.expect(201);
    let up = a.edit("PATCH", "/api/v1/channels/B", json!({"enabled": false})).await.expect(200);
    assert_eq!(up["data"]["enabled"], false);

    let new = json!({"name": "D 1", "driver": "simulator", "host": "192.0.2.5", "port": 502});
    let made = a.edit("POST", "/api/v1/channels/B/devices", new).await.expect(201);
    assert_eq!(made["data"]["id"], "B/D 1");
    let device = "/api/v1/devices/B/D 1";
    let up = a.edit("PATCH", device, json!({"host": "192.0.2.6"})).await.expect(200);
    assert_eq!((&up["data"]["host"], &up["data"]["port"]), (&json!("192.0.2.6"), &json!(502)));
    let whole = json!({"driver": "simulator", "host": "192.0.2.7", "port": 503});
    a.edit("PUT", device, whole).await.expect(200);

    let tags = "/api/v1/devices/B/D 1/tags";
    let t1 = "/api/v1/devices/B/D 1/tags/T1";
    let made = a.edit("POST", tags, json!({"name": "T1", "address": "1", "dtype": "int16"})).await.expect(201);
    assert_eq!(made["target"], "B/D 1#T1");
    a.edit("PATCH", t1, json!({"address": "2"})).await.expect(200);
    a.edit("PUT", t1, json!({"address": "3", "dtype": "uint16"})).await.expect(200);
    let tag = &a.read(t1).await["tag"];
    assert_eq!((&tag["address"], &tag["dtype"]), (&json!("3"), &json!("uint16")));
    a.edit("DELETE", t1, None).await.expect(200);

    // many tags in one edit: a list of tags, of patches, of names
    let tag = |name: &str| json!({"name": name, "address": "1", "dtype": "int16"});
    a.edit("POST", tags, json!([tag("A"), tag("B"), tag("C")])).await.expect(201);
    let off = |name: &str| json!({"name": name, "enabled": false});
    let up = a.edit("PATCH", tags, json!([off("A"), off("B")])).await.expect(200);
    assert_eq!(up["target"], "B/D 1 (2 tags)");
    a.edit("PATCH", tags, json!({"name": "A"})).await.expect(422);
    a.edit("DELETE", tags, json!(["A", "Nope"])).await.expect(404);
    let gone = a.edit("DELETE", tags, json!(["A", "B"])).await.expect(200);
    assert_eq!(gone["target"], "B/D 1 (2 tags)");
    let left = a.read(tags).await;
    assert_eq!((&left["total"], left["tags"].as_array().unwrap().len()), (&json!(1), 1));

    a.edit("DELETE", device, None).await.expect(200);
    a.edit("DELETE", "/api/v1/channels/Nope", None).await.expect(404);
    let unknown = a.get("/api/v1/channels/Nope").by(VIEWER).await.expect(404);
    assert_eq!(detail(&unknown), "unknown channel 'Nope'");
    a.edit("DELETE", "/api/v1/channels/B", None).await.expect(200);

    let done = [
        "channel.create",
        "channel.update",
        "device.create",
        "device.update",
        "device.update",
        "tag.create",
        "tag.update",
        "tag.update",
        "tag.delete",
        "tag.create",
        "tag.update",
        "tag.delete",
        "device.delete",
        "channel.delete",
    ];
    assert_eq!(d.actions(), done);
    let log = a.read("/api/v1/audit").await;
    let log = log["entries"].as_array().unwrap();
    assert!(log.iter().map(|entry| &entry["action"]).eq(done.iter().rev()), "the newest first");
    assert!(log.iter().all(|entry| entry["who"] == "boss"));
    let revisions = a.read("/api/v1/project/revisions").await;
    assert_eq!(revisions["revisions"].as_array().unwrap().len(), done.len());
}

/// CH-05, DEV-16, DEV-17 (D-766): the timing settings, their ranges, and `null` to take one away.
#[tokio::test]
async fn the_timing_of_a_channel_and_a_device_is_set_and_taken_away() {
    let (_d, a) = new_project();
    let refused =
        a.edit("POST", "/api/v1/channels", json!({"name": "B", "inter_device_delay_ms": -1})).await.expect(422);
    assert_eq!(refused["detail"][0]["loc"], json!(["inter_device_delay_ms"]), "{refused}");
    a.edit("POST", "/api/v1/channels", json!({"name": "B"})).await.expect(201);
    let channel = "/api/v1/channels/B";
    let up = a.edit("PATCH", channel, json!({"inter_device_delay_ms": 250})).await.expect(200);
    assert_eq!((&up["data"]["inter_device_delay_ms"], &up["data"]["name"]), (&json!(250), &json!("B")));
    assert_eq!(a.read(channel).await["inter_device_delay_ms"], 250);
    let refused = a.edit("PATCH", channel, json!({"inter_device_delay_ms": 60_001})).await.expect(422);
    assert_eq!(refused["detail"][0]["msg"], "inter_device_delay_ms must be between 0 and 60000 (got 60001)");
    a.edit("PATCH", channel, json!({"inter_device_delay_ms": "slow"})).await.expect(422);
    a.edit("PATCH", channel, json!({"devices": []})).await.expect(422);
    let up = a.edit("PATCH", channel, json!({"name": "C", "inter_device_delay_ms": 300})).await.expect(200);
    assert_eq!((&up["data"]["inter_device_delay_ms"], &up["data"]["name"]), (&json!(300), &json!("C")), "both at once");
    a.edit("PATCH", "/api/v1/channels/C", json!({"name": "B"})).await.expect(200);
    let up = a.edit("PATCH", channel, json!({"inter_device_delay_ms": null})).await.expect(200);
    assert!(up["data"].get("inter_device_delay_ms").is_none(), "{up}");

    let new = json!({"name": "D", "driver": "simulator", "host": "192.0.2.5", "port": 502});
    a.edit("POST", "/api/v1/channels/B/devices", new).await.expect(201);
    let device = "/api/v1/devices/B/D";
    let set = json!({"connect_timeout_ms": 1500, "inter_request_delay_ms": 40});
    let up = a.edit("PATCH", device, set).await.expect(200);
    assert_eq!((&up["data"]["connect_timeout_ms"], &up["data"]["inter_request_delay_ms"]), (&json!(1500), &json!(40)));
    let bad = json!({"connect_timeout_ms": 10, "inter_request_delay_ms": 300_001});
    let refused = a.edit("PATCH", device, bad).await.expect(422);
    let fields: Vec<&str> = refused["detail"].as_array().unwrap().iter().filter_map(|e| e["loc"][0].as_str()).collect();
    assert_eq!(fields, ["connect_timeout_ms", "inter_request_delay_ms"]);
    let up = a.edit("PATCH", device, json!({"connect_timeout_ms": null})).await.expect(200);
    assert!(up["data"].get("connect_timeout_ms").is_none(), "{up}");
}

/// DEV-18 (D-767).
#[tokio::test]
async fn the_other_addresses_of_a_device_are_set_checked_and_taken_away() {
    let (_d, a) = new_project();
    a.edit("POST", "/api/v1/channels", json!({"name": "B"})).await.expect(201);
    let new = json!({"name": "D", "driver": "modbus_tcp", "host": "192.0.2.5", "port": 502});
    a.edit("POST", "/api/v1/channels/B/devices", new).await.expect(201);
    let device = "/api/v1/devices/B/D";
    let hosts = json!([{"host": "192.0.2.6", "port": 502}]);
    let up = a.edit("PATCH", device, json!({"hosts": hosts})).await.expect(200);
    assert_eq!(up["data"]["hosts"], hosts);
    let refused = a.edit("PATCH", device, json!({"host": "192.0.2.6"})).await.expect(422);
    assert_eq!(refused["detail"][0]["loc"], json!(["hosts"]), "{refused}");
    a.edit("PATCH", device, json!({"hosts": [{"host": "192.0.2.6"}]})).await.expect(422);
    // they belong to the device and go with it
    a.edit("PATCH", device, json!({"name": "E"})).await.expect(200);
    assert_eq!(a.read("/api/v1/devices/B/E").await["device"]["hosts"], hosts);
    let up = a.edit("PATCH", "/api/v1/devices/B/E", json!({"hosts": null})).await.expect(200);
    assert!(up["data"].get("hosts").is_none(), "{up}");
}

/// CH-14 (D-768).
#[tokio::test]
async fn the_group_of_a_channel_is_set_goes_along_with_a_rename_and_is_taken_away() {
    let (_d, a) = new_project();
    let bad = json!({"name": "B", "serialization_group": " "});
    let refused = a.edit("POST", "/api/v1/channels", bad).await.expect(422);
    assert_eq!(refused["detail"][0]["loc"], json!(["serialization_group"]), "{refused}");
    a.edit("POST", "/api/v1/channels", json!({"name": "B"})).await.expect(201);
    let set = json!({"serialization_group": "Radio 1", "transactions_per_turn": 5});
    a.edit("PATCH", "/api/v1/channels/B", set).await.expect(200);
    for (field, value) in [("transactions_per_turn", json!(100)), ("serialization_group", json!(""))] {
        let refused = a.edit("PATCH", "/api/v1/channels/B", json!({field: value})).await.expect(422);
        assert_eq!(refused["detail"][0]["loc"], json!([field]), "{refused}");
    }
    a.edit("PATCH", "/api/v1/channels/B", json!({"serialization_group": 1})).await.expect(422);
    a.edit("PATCH", "/api/v1/channels/B", json!({"name": "C"})).await.expect(200);
    let now = a.read("/api/v1/channels/C").await;
    assert_eq!((&now["serialization_group"], &now["transactions_per_turn"]), (&json!("Radio 1"), &json!(5)));
    let both = json!({"name": "B", "serialization_group": "Radio 2"});
    let up = a.edit("PATCH", "/api/v1/channels/C", both).await.expect(200);
    assert_eq!((&up["data"]["name"], &up["data"]["serialization_group"]), (&json!("B"), &json!("Radio 2")));
    let none = json!({"serialization_group": null, "transactions_per_turn": null});
    let up = a.edit("PATCH", "/api/v1/channels/B", none).await.expect(200);
    assert_eq!(up["data"], json!({"name": "B", "enabled": true}));
}

#[tokio::test]
async fn a_channel_and_a_device_are_described_and_a_channel_tells_its_drivers_and_tag_counts() {
    let (_d, a) = new_project();
    let made = json!({"name": "B", "description": "intake"});
    a.edit("POST", "/api/v1/channels", made).await.expect(201);
    for (name, driver) in [("M", "modbus_tcp"), ("S", "simulator"), ("S2", "simulator")] {
        let device = json!({"name": name, "driver": driver, "host": "192.0.2.5", "port": 502});
        a.edit("POST", "/api/v1/channels/B/devices", device).await.expect(201);
    }
    let tag =
        |name: &str, enabled: bool| json!({"name": name, "address": "400001", "dtype": "int16", "enabled": enabled});
    let tags = json!([tag("On", true), tag("Off", false), tag("G.Under", true)]);
    a.edit("POST", "/api/v1/devices/B/M/tags", tags).await.expect(201);
    a.edit("PATCH", "/api/v1/devices/B/M/groups/G", json!({"enabled": false})).await.expect(200);

    let want = json!({"name": "B", "enabled": true, "description": "intake", "drivers": ["modbus_tcp", "simulator"],
                      "tags": 3, "tags_enabled": 1});
    let listed = a.read("/api/v1/channels").await;
    let mut row = want.clone();
    row["devices"] = json!(3);
    assert_eq!(listed["channels"], json!([row]));
    let one = a.read("/api/v1/channels/B").await;
    for (key, value) in want.as_object().unwrap() {
        assert_eq!(&one[key], value, "{key}");
    }

    let device = "/api/v1/devices/B/M";
    a.edit("PATCH", device, json!({"description": "pump PLC"})).await.expect(200);
    assert_eq!(a.read(device).await["device"]["description"], "pump PLC");
    a.edit("PATCH", device, json!({"description": null})).await.expect(200);
    assert_eq!(a.read(device).await["device"].get("description"), None);
    a.edit("PATCH", device, json!({"description": 3})).await.expect(422);

    a.edit("PATCH", "/api/v1/channels/B", json!({"description": "outfall"})).await.expect(200);
    let now = a.read("/api/v1/channels/B").await;
    assert_eq!((&now["description"], &now["enabled"]), (&json!("outfall"), &json!(true)));
    a.edit("PATCH", "/api/v1/channels/B", json!({"description": 3})).await.expect(422);
    a.edit("PATCH", "/api/v1/channels/B", json!({"description": null})).await.expect(200);
    assert_eq!(a.read("/api/v1/channels/B").await.get("description"), None);
}
