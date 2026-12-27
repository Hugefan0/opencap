//! RFC 0006 over HTTP: the streams of the project and the dry run.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::client::{revision, Api, Dir, ADMIN, VIEWER};
use crate::engine::{Engine, DEV};

const STREAMS: &str = "/api/v1/streams";

const NODE: &str = "instance: t
connections:
  historian: {type: mqtt, host: 192.0.2.30, port: 8883, tls: true, password_env: HISTORIAN_PASSWORD}
streams:
  max_streams: 2
";

fn project() -> Value {
    json!({"version": 2, "revision": 1, "name": "p", "channels": [{"name": "Plant A", "devices": [
        {"id": "Plant A/PLC1", "channel": "Plant A", "name": "PLC1", "driver": "simulator", "host": "192.0.2.1",
         "port": 502, "tags": [{"name": "FLOW_1", "address": "1", "dtype": "int16"}]}]}]})
}

fn stream(id: &str, connection: &str) -> Value {
    json!({"id": id, "select": {"include": ["Plant A/**"]}, "trigger": {"kind": "on_change"},
           "shape": {"kind": "template", "template": "{\"v\": {{value}}}"},
           "sink": {"type": "mqtt", "connection": connection, "topic": "plant/{{device.name}}"}})
}

fn setup() -> (Dir, Api) {
    let d = Dir::with_project(&project(), NODE);
    let a = Api::of(Arc::new(Engine::default()), &d);
    (d, a)
}

#[tokio::test]
async fn a_stream_is_created_with_the_rules_of_every_edit() {
    let (d, a) = setup();
    let list = a.get(STREAMS).by(VIEWER).await;
    let (etag, rev) = (list.header("ETag").to_string(), a.revision().await);
    assert_eq!(etag, format!("\"{rev}\""));
    let list = list.expect(200);
    assert_eq!((&list["streams"], &list["supported"]), (&json!([]), &json!(true)));

    let new = stream("plant-a", "historian");
    let post = |body: Value| a.post(STREAMS).json(body);
    post(new.clone()).by(VIEWER).at(&rev).await.expect(403);
    post(new.clone()).by(ADMIN).await.expect(428);
    post(new.clone()).by(ADMIN).at("old").await.expect(412);
    a.post(STREAMS).by(ADMIN).at(&rev).body("{").await.expect(422);

    // what is wrong is named, and nothing is written
    let mut fast = stream("fast", "historian");
    fast["trigger"] = json!({"kind": "interval", "every_ms": 10});
    let refused = post(fast).by(ADMIN).at(&rev).await.expect(422);
    assert_eq!(refused["detail"][0]["loc"], json!(["streams", "fast", "trigger", "every_ms"]), "{refused}");
    let refused = post(stream("lost", "nowhere")).by(ADMIN).at(&rev).await.expect(422);
    assert_eq!(refused["detail"][0]["loc"], json!(["streams", "lost", "sink", "connection"]), "{refused}");
    assert!(refused["message"].as_str().unwrap().contains("known: historian"), "{refused}");
    post(json!({"id": "x", "bogus": 1})).by(ADMIN).at(&rev).await.expect(422);
    assert_eq!(a.revision().await, rev);

    let made = post(new.clone()).by(ADMIN).at(&rev).await;
    assert_eq!(made.header("Location"), "/api/v1/streams/plant-a");
    let etag = made.header("ETag").to_string();
    let made = made.expect(201);
    let rev = revision(&made);
    assert_eq!(etag, format!("\"{rev}\""));
    assert_eq!(
        (&made["action"], &made["target"], &made["files"]),
        (&json!("stream.create"), &json!("plant-a"), &json!(["project.json"]))
    );
    assert_eq!(made["data"]["delivery"]["durable"], true, "with the defaults");
    let warnings = made["warnings"].as_array().unwrap();
    assert!(!warnings.iter().any(|w| w.as_str().unwrap().starts_with("stream ")), "it is one that runs: {made}");
    post(new).by(ADMIN).at(&rev).await.expect(409);

    let one = a.get("/api/v1/streams/plant-a").by(VIEWER).await;
    assert_eq!(one.header("ETag"), format!("\"{rev}\""));
    assert_eq!(one.expect(200)["id"], "plant-a");
    a.get("/api/v1/streams/nope").by(VIEWER).await.expect(404);
    let stored = d.project();
    assert_eq!((&stored["channels"], &stored["streams"][0]["id"]), (&project()["channels"], &json!("plant-a")));
    assert_eq!(d.versions(), 2, "the version before is kept");
}

#[tokio::test]
async fn a_stream_is_replaced_and_deleted_and_the_node_says_how_many_there_can_be() {
    let (d, a) = setup();
    let one = "/api/v1/streams/plant-a";
    let post = |rev: String, id: &str| a.post(STREAMS).by(ADMIN).at(&rev).json(stream(id, "historian"));
    let first = revision(&post(a.revision().await, "plant-a").await.expect(201));

    // the id may be left out of the body, and it cannot become another; an unknown one is not created
    let mut off = stream("plant-a", "historian");
    off["enabled"] = json!(false);
    off.as_object_mut().unwrap().shift_remove("id");
    let up = a.put(one).by(ADMIN).at(&first).json(off).await.expect(200);
    assert_eq!((&up["data"]["enabled"], &up["action"]), (&json!(false), &json!("stream.update")));
    let rev = revision(&up);
    let refused = a.put(one).by(ADMIN).at(&rev).json(stream("other", "historian")).await.expect(422);
    assert_eq!(refused["detail"][0]["loc"], json!(["body", "id"]), "{refused}");
    let ghost = stream("ghost", "historian");
    a.put("/api/v1/streams/ghost").by(ADMIN).at(&rev).json(ghost).await.expect(404);
    let same = || a.put(one).json(stream("plant-a", "historian"));
    same().by(VIEWER).at(&rev).await.expect(403);
    same().by(ADMIN).at(&first).await.expect(412);

    // streams.max_streams is 2
    post(rev, "b").await.expect(201);
    let rev = a.revision().await;
    let refused = post(rev.clone(), "c").await.expect(422);
    assert!(refused["message"].as_str().unwrap().contains("max_streams"), "{refused}");

    let b = "/api/v1/streams/b";
    a.delete(b).by(ADMIN).await.expect(428);
    a.delete(b).by(VIEWER).at(&rev).await.expect(403);
    let gone = a.delete(b).by(ADMIN).at(&rev).await.expect(200);
    assert_eq!(gone["action"], "stream.delete");
    a.delete(b).by(ADMIN).at(&revision(&gone)).await.expect(404);

    // an edit of something else leaves the streams alone
    let made = a.post("/api/v1/channels").by(ADMIN).at(&revision(&gone)).json(json!({"name": "B"})).await.expect(201);
    assert_eq!(made["files"], json!(["project.json"]));
    let stored = d.project();
    assert!(stored["channels"].as_array().unwrap().iter().any(|channel| channel["name"] == "B"), "{stored}");
    assert_eq!(stored["streams"].as_array().map(Vec::len), Some(1), "{stored}");
    assert_eq!(d.actions(), ["stream.create", "stream.update", "stream.create", "stream.delete", "channel.create"]);
    assert!(d.audited().iter().all(|entry| entry["who"] == "boss"));
}

#[tokio::test]
async fn a_dry_run_shows_what_would_be_sent_now_and_stores_nothing() {
    let (channel, name) = DEV.split_once('/').unwrap();
    let project = json!({"version": 2, "revision": 1, "name": "p", "channels": [{"name": channel, "devices": [
        {"id": DEV, "channel": channel, "name": name, "driver": "simulator", "host": "192.0.2.1", "port": 502,
         "tags": [{"name": "FLOW_1", "address": "1", "dtype": "float32", "scale": {"units": "m3/h"}}]}]}]});
    let d = Dir::with_project(&project, "instance: t\nconnections:\n  historian: {type: mqtt, host: 192.0.2.30}\n");
    let a = Api::of(Arc::new(Engine::default()), &d);
    let before = d.text("project.json");
    let preview = |body: Value| a.post("/api/v1/streams/_preview").json(body);
    let draft = json!({"id": "draft", "select": {"include": [format!("{DEV}/*")]}, "trigger": {"kind": "on_change"},
        "shape": {"kind": "template", "template": "{\"v\":{{value}},\"u\":\"{{unit}}\"}"},
        "sink": {"type": "mqtt", "connection": "historian", "topic": "t/{{tag | slug}}"}});

    preview(json!({"stream": draft})).by(VIEWER).await.expect(403);
    let out = preview(json!({"stream": draft})).by(ADMIN).await.expect(200);
    assert_eq!((&out["ok"], &out["frame_source"]), (&json!(true), &json!("live")), "{out}");
    let message = &out["messages"][0];
    assert_eq!((&message["topic"], &message["payload"]), (&json!("t/flow_1"), &json!("{\"v\":1.5,\"u\":\"m3/h\"}")));
    // with a frame in place of the values of now
    let frame = json!({"samples": [{"channel": "c", "device": "d", "tag": "t", "value": 7}]});
    let out = preview(json!({"stream": draft, "frame": frame})).by(ADMIN).await.expect(200);
    assert_eq!(out["messages"][0]["payload"], "{\"v\":7,\"u\":\"\"}");

    // a mistake in the draft is an answer for the editor: where it is
    let mut bad = draft.clone();
    bad["shape"]["template"] = json!("{{value | nosuch}}");
    let out = preview(json!({"stream": bad})).by(ADMIN).await.expect(200);
    assert_eq!(
        (&out["ok"], &out["errors"][0]["stage"], &out["errors"][0]["line"]),
        (&json!(false), &json!("shape"), &json!(1))
    );
    let out = preview(json!({"stream": {"id": "x", "bogus": 1}})).by(ADMIN).await.expect(200);
    assert_eq!((&out["ok"], &out["errors"][0]["stage"]), (&json!(false), &json!("spec")));
    preview(json!({"nope": 1})).by(ADMIN).await.expect(422);

    assert_eq!((d.text("project.json"), d.audited().len()), (before, 0));
}
