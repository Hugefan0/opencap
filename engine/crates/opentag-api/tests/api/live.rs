//! The live feed (`/api/v1/ws`) over a real socket: who may open it and until when, origin, snapshots, conflated changes,
//! tag filters, devices that are not polled, resync of a slow reader (#164).

use std::collections::HashMap;
use std::future::{pending, Future, IntoFuture};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::prelude::{Engine as _, BASE64_STANDARD};
use futures_util::{SinkExt, StreamExt};
use opentag_api::{router, serve, ApiOptions, Auth, EngineView, LiveCfg};
use opentag_core::accounts::{By, Patch};
use opentag_core::config::audit::AuditLog;
use opentag_core::config::{Role, Stations};
use opentag_core::time::Timestamp;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::MaybeTlsStream;

use crate::client::{
    accounts_in, add, auth_in, empty_project, password, people, people_in, Answer, Api, Dir, ADMIN, OPERATOR, VIEWER,
};

/// The values of the devices, with the counter that says when they changed.
#[derive(Default)]
struct Devices(Mutex<HashMap<String, (u64, Value)>>);

impl Devices {
    fn set(&self, device: &str, values: Value) {
        let mut devices = self.0.lock().unwrap();
        let version = devices.get(device).map_or(0, |(version, _)| *version) + 1;
        devices.insert(device.into(), (version, values));
    }

    fn remove(&self, device: &str) {
        self.0.lock().unwrap().remove(device);
    }
}

impl EngineView for Devices {
    fn device_values(&self, device: &str) -> Option<Value> {
        self.0.lock().unwrap().get(device).map(|(_, values)| values.clone())
    }

    fn live_version(&self, device: &str) -> Option<u64> {
        self.0.lock().unwrap().get(device).map(|(version, _)| *version)
    }
}

fn tv(v: i64) -> Value {
    json!({"value": v, "quality": "good", "source_ts": "2026-01-01T00:00:00Z"})
}

/// A server, and its API to be asked without a socket.
async fn start(devices: Arc<Devices>, auth: Arc<Auth>, cors: &[&str], live: LiveCfg) -> (SocketAddr, Api) {
    let cors_origins = cors.iter().map(|s| s.to_string()).collect();
    let app = router(devices, auth, ApiOptions { cors_origins, live, ..Default::default() });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(serve(l, app.clone(), pending()));
    (addr, Api::new(app))
}

/// The protocols a page offers for its session.
fn protocols(session: &str) -> String {
    format!("opentag.v1, opentag.session.{session}")
}

fn basic(name: &str, password: &str) -> String {
    format!("Basic {}", BASE64_STANDARD.encode(format!("{name}:{password}")))
}

fn quick() -> LiveCfg {
    LiveCfg { conflate: Duration::from_millis(60), tick: Duration::from_millis(10), ..LiveCfg::default() }
}

/// A connection of a viewer to a server with these devices.
async fn connected(devices: &Arc<Devices>, live: LiveCfg) -> Ws {
    let (addr, a) = start(devices.clone(), people(), &[], live).await;
    connect(addr, &protocols(&a.session(VIEWER).await), &[]).await.unwrap()
}

type Ws = tokio_tungstenite::WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(addr: SocketAddr, protocols: &str, extra: &[(&str, &str)]) -> Result<Ws, u16> {
    let mut req = format!("ws://{addr}/api/v1/ws").into_client_request().unwrap();
    req.headers_mut().insert("Sec-WebSocket-Protocol", HeaderValue::from_str(protocols).unwrap());
    for (k, v) in extra {
        req.headers_mut().insert(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
    }
    match tokio_tungstenite::connect_async(req).await {
        Ok((ws, _)) => Ok(ws),
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => Err(r.status().as_u16()),
        Err(e) => panic!("{e}"),
    }
}

async fn next(ws: &mut Ws) -> Value {
    // generous bound: only a hung feed trips it
    let m = tokio::time::timeout(Duration::from_secs(10), ws.next()).await.expect("no message").unwrap().unwrap();
    serde_json::from_str(m.to_text().unwrap()).unwrap()
}

async fn sub(ws: &mut Ws, v: Value) {
    ws.send(Message::Text(v.to_string().into())).await.unwrap();
}

fn names(m: &Value) -> Vec<String> {
    let mut n: Vec<String> =
        m["changes"].as_array().unwrap().iter().map(|c| c["tag"].as_str().unwrap().into()).collect();
    n.sort();
    n
}

#[tokio::test]
async fn subscribe_snapshot_then_only_changes() {
    let devices = Arc::new(Devices::default());
    devices.set("S/D", json!({"a": tv(1), "b": tv(2)}));
    let mut ws = connected(&devices, quick()).await;
    sub(&mut ws, json!({"subscribe": {"devices": ["S/D"]}})).await;
    let ack = next(&mut ws).await;
    assert_eq!(ack["type"], "subscribed");
    assert_eq!(ack["devices"], json!(["S/D"]));
    assert_eq!(ack["conflate_ms"], 60);
    let snap = next(&mut ws).await;
    assert_eq!((snap["type"].as_str(), names(&snap)), (Some("snapshot"), vec!["a".into(), "b".into()]));
    assert_eq!(snap["changes"][0]["quality"], "good");

    devices.set("S/D", json!({"a": tv(1), "b": tv(3)}));
    let ch = next(&mut ws).await;
    assert_eq!((ch["type"].as_str(), names(&ch)), (Some("changes"), vec!["b".into()]));
    assert_eq!(ch["changes"][0]["value"], 3);
}

#[tokio::test]
async fn tag_filter_only_sends_the_tags_asked_for() {
    let devices = Arc::new(Devices::default());
    devices.set("S/D", json!({"a": tv(1), "b": tv(2)}));
    let mut ws = connected(&devices, quick()).await;
    sub(&mut ws, json!({"subscribe": {"tags": [{"device": "S/D", "tag": "a"}, {"device": "S/D", "tag": "nope"}]}}))
        .await;
    assert_eq!(next(&mut ws).await["type"], "subscribed");
    let snap = next(&mut ws).await;
    assert_eq!(names(&snap), vec!["a"]);
    assert_eq!(snap["missing"], json!(["nope"]));
    devices.set("S/D", json!({"a": tv(1), "b": tv(9)})); // b is not ours: nothing arrives
    devices.set("S/D", json!({"a": tv(5), "b": tv(9)}));
    let ch = next(&mut ws).await;
    assert_eq!((ch["type"].as_str(), names(&ch)), (Some("changes"), vec!["a".into()]));
}

#[tokio::test]
async fn a_device_that_is_not_polled_is_unavailable_and_recovers() {
    let devices = Arc::new(Devices::default());
    let mut ws = connected(&devices, quick()).await;
    sub(&mut ws, json!({"subscribe": {"devices": ["S/GHOST"]}})).await;
    assert_eq!(next(&mut ws).await["type"], "subscribed");
    assert_eq!(next(&mut ws).await["type"], "unavailable");
    devices.set("S/GHOST", json!({"a": tv(1)}));
    let snap = next(&mut ws).await;
    assert_eq!((snap["type"].as_str(), names(&snap)), (Some("snapshot"), vec!["a".into()]));
    devices.remove("S/GHOST");
    assert_eq!(next(&mut ws).await["type"], "unavailable");
}

/// A device of another station is answered like one that is not there, whatever it does.
#[tokio::test]
async fn only_the_values_of_the_own_stations_are_fed() {
    let d = Dir::with_project(&empty_project(), "");
    drop(people_in(&d));
    let stations = Stations::from_json(&json!({"S": ["read"]})).unwrap();
    add(&accounts_in(&d), "zoe", Role::at(stations));
    let devices = Arc::new(Devices::default());
    devices.set("S/D", json!({"a": tv(1)}));
    devices.set("OTHER/D", json!({"a": tv(1)}));
    let (addr, a) = start(devices.clone(), auth_in(&d), &[], quick()).await;
    let mut ws = connect(addr, &protocols(&a.session("zoe").await), &[]).await.unwrap();
    let tag = json!({"device": "OTHER/E", "tag": "a"});
    sub(&mut ws, json!({"subscribe": {"devices": ["OTHER/D", "S/D"], "tags": [tag]}})).await;
    assert_eq!(next(&mut ws).await["type"], "subscribed");
    let mut first = Vec::new();
    for _ in 0..3 {
        let message = next(&mut ws).await;
        first.push((message["device"].as_str().unwrap().to_string(), message["type"].as_str().unwrap().to_string()));
    }
    first.sort();
    let of = |device: &str, kind: &str| (device.to_string(), kind.to_string());
    assert_eq!(first, [of("OTHER/D", "unavailable"), of("OTHER/E", "unavailable"), of("S/D", "snapshot")]);
    // the other one changes first, and only the own one is heard of
    devices.set("OTHER/D", json!({"a": tv(2)}));
    devices.set("S/D", json!({"a": tv(3)}));
    let change = next(&mut ws).await;
    assert_eq!((&change["device"], &change["changes"][0]["value"]), (&json!("S/D"), &json!(3)));
}

#[tokio::test]
async fn bad_messages_get_an_error_and_the_connection_stays() {
    let mut ws = connected(&Arc::default(), quick()).await;
    ws.send(Message::Text("not json".into())).await.unwrap();
    let e = next(&mut ws).await;
    assert_eq!(e["type"], "error");
    assert!(e["detail"].as_str().unwrap().contains("subscribe"), "{e}");
    sub(&mut ws, json!({"subscribe": {"devices": []}})).await;
    assert_eq!(next(&mut ws).await["type"], "subscribed");
}

#[tokio::test]
async fn who_asks_and_the_origin_are_checked_before_the_upgrade() {
    let (addr, a) = start(Arc::default(), people(), &["https://app.example"], quick()).await;
    let session = a.session(VIEWER).await;
    let mine = protocols(&session);
    assert_eq!(connect(addr, "opentag.v1", &[]).await.err(), Some(401));
    for wrong in ["opentag.v1, opentag.session.0123", "opentag.v1, opentag.session.", "opentag.v1, opentag.bearer.dG9r"]
    {
        assert_eq!(connect(addr, wrong, &[]).await.err(), Some(401), "{wrong}");
    }
    assert!(connect(addr, "opentag.v1", &[("X-OpenTag-Session", &session)]).await.is_ok());
    let right = basic(VIEWER, &password(VIEWER));
    assert!(connect(addr, "opentag.v1", &[("Authorization", &right)]).await.is_ok());
    assert_eq!(connect(addr, "opentag.v1", &[("Authorization", &basic(VIEWER, "wrong"))]).await.err(), Some(401));
    // a proxy with a login of its own
    assert!(connect(addr, &mine, &[("Authorization", "Basic cHJveHk6cHJveHk=")]).await.is_ok());
    let own = format!("http://{addr}");
    assert!(connect(addr, &mine, &[("Origin", "https://app.example")]).await.is_ok());
    assert!(connect(addr, &mine, &[("Origin", own.as_str())]).await.is_ok());
    assert_eq!(connect(addr, &mine, &[("Origin", "https://evil.example")]).await.err(), Some(403));
}

#[tokio::test]
async fn without_accounts_the_feed_is_for_loopback_names_only() {
    let (addr, _) = start(Arc::default(), auth_in(&Dir::new()), &[], quick()).await;
    assert!(connect(addr, "opentag.v1", &[]).await.is_ok());
    assert_eq!(connect(addr, "opentag.v1", &[("Host", "plc.example")]).await.err(), Some(403));
}

/// The code of the close frame, after whatever else is still sent, if it comes within the 2 seconds of RFC 0005.
async fn close_code(ws: &mut Ws) -> u16 {
    let closed = async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Close(Some(frame)))) => return u16::from(frame.code),
                Some(Ok(_)) => {}
                other => panic!("the feed ended without a close code: {other:?}"),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(2), closed).await.expect("the feed ends within 2 s")
}

const SIGNED_OUT: u16 = 4401;

/// The page asks for the password then. A feed that was opened with Basic has no session and ends all the same.
#[tokio::test]
async fn a_feed_ends_with_its_session_or_its_account() {
    type End = for<'a> fn(&'a Api, &'a str) -> Pin<Box<dyn Future<Output = Answer> + Send + 'a>>;
    let sign_out: End = |a, session| Box::pin(a.post("/api/v1/logout").in_session(session).into_future());
    let disable: End = |a, _| Box::pin(a.patch(WALL).by(ADMIN).json(json!({"enabled": false})).into_future());
    let demote: End = |a, _| Box::pin(a.patch(WALL).by(ADMIN).json(json!({"role": "operator"})).into_future());
    let password_of: End =
        |a, _| Box::pin(a.patch(WALL).by(ADMIN).json(json!({"password": "another long one"})).into_future());
    let delete: End = |a, _| Box::pin(a.delete(WALL).by(ADMIN).into_future());
    for (end, ends_basic) in [(sign_out, false), (disable, true), (demote, true), (password_of, true), (delete, true)] {
        let d = Dir::new();
        let (addr, a) = start(Arc::default(), people_in(&d), &[], quick()).await;
        let session = a.session(VIEWER).await;
        let mut of_session = connect(addr, &protocols(&session), &[]).await.unwrap();
        let right = basic(VIEWER, &password(VIEWER));
        let mut of_basic = connect(addr, "opentag.v1", &[("Authorization", &right)]).await.unwrap();
        let mut of_other = connect(addr, &protocols(&a.session(OPERATOR).await), &[]).await.unwrap();

        end(&a, &session).await.expect(200);
        assert_eq!(close_code(&mut of_session).await, SIGNED_OUT);
        if ends_basic {
            assert_eq!(close_code(&mut of_basic).await, SIGNED_OUT);
        }
        for goes_on in [Some(&mut of_other), (!ends_basic).then_some(&mut of_basic)].into_iter().flatten() {
            sub(goes_on, json!({"subscribe": {"devices": []}})).await;
            assert_eq!(next(goes_on).await["type"], "subscribed");
        }
    }
}

const WALL: &str = "/api/v1/users/wall";

#[tokio::test]
async fn a_feed_goes_on_when_its_own_session_changes_the_password_and_others_end() {
    let d = Dir::new();
    let (addr, a) = start(Arc::default(), people_in(&d), &[], quick()).await;
    let mine = a.session(VIEWER).await;
    let other = a.login(VIEWER, &password(VIEWER)).await.expect(200)["session"].as_str().unwrap().to_string();
    let mut feeds =
        [connect(addr, &protocols(&mine), &[]).await.unwrap(), connect(addr, &protocols(&other), &[]).await.unwrap()];
    let own = json!({"current": password(VIEWER), "new": "my own long one"});
    a.put("/api/v1/account/password").in_session(&mine).json(own).await.expect(200);
    assert_eq!(close_code(&mut feeds[1]).await, SIGNED_OUT);
    sub(&mut feeds[0], json!({"subscribe": {"devices": []}})).await;
    assert_eq!(next(&mut feeds[0]).await["type"], "subscribed");
}

/// What the command line did is seen by the look at the file that the engine makes once a second.
#[tokio::test]
async fn a_feed_ends_when_the_command_line_changes_its_account() {
    for is_deleted in [true, false] {
        let d = Dir::new();
        let auth = people_in(&d);
        let (addr, a) = start(Arc::default(), auth.clone(), &[], quick()).await;
        let of_a_session = protocols(&a.session(VIEWER).await);
        let of_a_script = basic(VIEWER, &password(VIEWER));
        let mut feeds = [
            connect(addr, &of_a_session, &[]).await.unwrap(),
            connect(addr, "opentag.v1", &[("Authorization", &of_a_script)]).await.unwrap(),
        ];
        let (by, shell) = (By::CommandLine { user: "root", now: Timestamp::now() }, accounts_in(&d));
        if is_deleted {
            shell.delete(&by, VIEWER, &|_, _| Ok(())).unwrap();
        } else {
            for enabled in [Some(false), Some(true)] {
                shell.change(&by, VIEWER, &Patch { enabled, ..Patch::default() }, &|_, _| Ok(())).unwrap();
            }
        }
        auth.refresh(&AuditLog::new(None));
        for feed in &mut feeds {
            assert_eq!(close_code(feed).await, SIGNED_OUT, "deleted: {is_deleted}");
        }
    }
}

/// It was open for everybody on this computer, and is not any more.
#[tokio::test]
async fn a_feed_of_nobody_ends_when_the_first_account_is_made() {
    for on_the_command_line in [false, true] {
        let d = Dir::with_project(&empty_project(), "instance: t\n");
        let auth = auth_in(&d);
        let options = ApiOptions { config_dir: Some(d.to_path_buf()), ..Default::default() };
        let app = router(Arc::new(Devices::default()), auth.clone(), options);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(serve(l, app.clone(), pending()));
        let mut feed = connect(addr, "opentag.v1", &[]).await.unwrap();
        if on_the_command_line {
            add(&accounts_in(&d), ADMIN, Role::Admin);
            auth.refresh(&AuditLog::new(None));
        } else {
            let ask = Api::new(app).post("/api/v1/setup").header("X-OpenTag-Client", "ui");
            let ask = ask.header("Content-Type", "application/json");
            ask.json(json!({"name": "anna", "password": "a long password"})).await.expect(200);
        }
        assert_eq!(close_code(&mut feed).await, SIGNED_OUT);
    }
}

/// It holds a place, and nobody would end it: what is being sent waits for a client that does not read.
#[tokio::test]
async fn a_feed_ends_also_while_its_client_does_not_read() {
    let devices = Arc::new(Devices::default());
    let much: serde_json::Map<String, Value> =
        (0..200).map(|n| (format!("tag {n}"), json!({"value": "x".repeat(1000)}))).collect();
    for n in 0..100 {
        devices.set(&format!("S/{n}"), Value::Object(much.clone()));
    }
    let cfg = LiveCfg { max_connections: 1, ..quick() };
    let (addr, a) = start(devices, people(), &[], cfg).await;
    let session = a.session(VIEWER).await;
    let mut deaf = connect(addr, &protocols(&session), &[]).await.unwrap();
    let all: Vec<String> = (0..100).map(|n| format!("S/{n}")).collect();
    sub(&mut deaf, json!({"subscribe": {"devices": all}})).await;
    // the 20 MB do not fit between the two ends: once the first of it is here, the rest waits
    let mut first_byte = [0; 1];
    let MaybeTlsStream::Plain(socket) = deaf.get_ref() else { panic!("no TLS here") };
    socket.peek(&mut first_byte).await.unwrap();
    let started = Instant::now();
    a.post("/api/v1/logout").in_session(&session).await.expect(200);
    let other = protocols(&a.session(OPERATOR).await);
    while connect(addr, &other, &[]).await.is_err() {
        assert!(started.elapsed() < Duration::from_secs(2), "its place is free within 2 s");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(deaf);
}

#[tokio::test]
async fn the_connection_cap_refuses_with_503() {
    let cfg = LiveCfg { max_connections: 1, ..quick() };
    let (addr, a) = start(Arc::default(), people(), &[], cfg).await;
    let mine = protocols(&a.session(VIEWER).await);
    // many at once: one of them gets the place
    let tries = futures_util::future::join_all((0..8).map(|_| connect(addr, &mine, &[]))).await;
    let (open, refused): (Vec<_>, Vec<_>) = tries.into_iter().partition(Result::is_ok);
    assert_eq!((open.len(), refused.len()), (1, 7));
    assert!(refused.into_iter().all(|r| r.err() == Some(503)));
    // and leaves it to the next one
    drop(open);
    let mut next = connect(addr, &mine, &[]).await;
    for _ in 0..500 {
        if next.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        next = connect(addr, &mine, &[]).await;
    }
    assert!(next.is_ok(), "the place of a client that has left is free");
}

/// The cap of a message counts for what a frame announces, not only for what has come: the rest of it may never come.
#[tokio::test]
async fn a_frame_over_the_cap_is_refused_by_its_head() {
    let mut ws = connected(&Arc::default(), quick()).await;
    let announced = 2 * 1024 * 1024u64;
    let mut head = vec![0x81, 0xff];
    head.extend(announced.to_be_bytes());
    head.extend([0; 4]);
    ws.get_mut().write_all(&head).await.unwrap();
    let ended = async { while let Some(Ok(_)) = ws.next().await {} };
    tokio::time::timeout(Duration::from_secs(10), ended).await.expect("the engine closes the connection");
}

#[tokio::test]
async fn a_reader_that_falls_behind_ends_on_the_newest_value() {
    let devices = Arc::new(Devices::default());
    devices.set("S/D", json!({"a": tv(0)}));
    let mut ws = connected(&devices, LiveCfg { conflate: Duration::ZERO, max_queue_bytes: 200, ..quick() }).await;
    sub(&mut ws, json!({"subscribe": {"devices": ["S/D"]}})).await;
    assert_eq!(next(&mut ws).await["type"], "subscribed");
    assert_eq!(next(&mut ws).await["type"], "snapshot");
    for i in 1..=50 {
        devices.set("S/D", json!({"a": tv(i)}));
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let mut last = 0;
    while last != 50 {
        let m = next(&mut ws).await;
        if let Some(c) = m["changes"].as_array().and_then(|c| c.first()) {
            last = c["value"].as_i64().unwrap();
        }
    }
}
