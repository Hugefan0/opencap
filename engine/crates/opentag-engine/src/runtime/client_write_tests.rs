//! What a client of the OPC UA server writes, from its session to the wire of the PLC: the engine, its server, the write pipeline and
//! the Modbus TCP driver are the real ones, over a slave on loopback behind a proxy that counts what is written.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex as StdMutex};
use std::time::Duration;

use ::opcua::client::{ClientBuilder, IdentityToken, Session};
use ::opcua::types::{
    AttributeId, DataValue, MessageSecurityMode, NodeId, NumericRange, ReadValueId, StatusCode, TimestampsToReturn,
    Variant, WriteValue,
};
use opentag_api::EngineView;
use opentag_core::config::audit::{AuditFilter, AuditLog};
use opentag_core::config::{Permission, Permissions, Role};
use opentag_core::value::Quality;
use opentag_core::writes::service::WriteService;
use opentag_testkit::wait::eventually;
use opentag_testkit::{CountingProxy, ModbusSlave};

use super::tests::Rig;
use super::*;

const DEV: &str = "Plant/PLC1";
const SECURE: (&str, MessageSecurityMode) = ("Basic256Sha256", MessageSecurityMode::SignAndEncrypt);
const SIGNED: (&str, MessageSecurityMode) = ("Basic256Sha256", MessageSecurityMode::Sign);
const PLAIN: (&str, MessageSecurityMode) = ("None", MessageSecurityMode::None);

/// The keys of the client and of the servers, made once: that is slow.
static KEYS: LazyLock<PathBuf> = LazyLock::new(|| keys("client", builder));
static SERVER_KEYS: LazyLock<PathBuf> = LazyLock::new(|| {
    let uri = opentag_core::config::OpcUaServerCfg::default().application_uri;
    keys("server", |dir| builder(dir).application_uri(uri))
});

fn keys(whose: &str, make: impl FnOnce(&std::path::Path) -> ClientBuilder) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("opentag-ua-{whose}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    drop(make(&dir).client().unwrap());
    dir
}

fn builder(keys: &std::path::Path) -> ClientBuilder {
    ClientBuilder::new()
        .application_name("SCADA")
        .application_uri("urn:scada")
        .product_uri("urn:scada")
        .trust_server_certs(true)
        .create_sample_keypair(true)
        .pki_dir(keys)
        .session_retry_limit(0)
}

fn user(name: &str) -> IdentityToken {
    IdentityToken::UserName(name.into(), "pw".into())
}

/// The settings that a test changes.
struct Settings {
    writes: &'static str,
    grant: Value,
    device_on: bool,
    /// The device answers after this time at the latest.
    timeout_ms: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            writes: "enabled: true, interfaces: [rest, opcua_server]",
            grant: json!({"roles": ["operator"], "interfaces": ["opcua_server"], "confirm": "single", "min": 0,
                          "max": 1000, "max_per_minute": 100, "interlocks": ["REMOTE == 1"]}),
            device_on: true,
            timeout_ms: 30_000,
        }
    }
}

struct Plant {
    rig: Rig,
    audit: Arc<AuditLog>,
    plc: Arc<ModbusSlave>,
    wire: CountingProxy,
    port: u16,
    roles: Arc<StdMutex<HashMap<String, Role>>>,
    /// The PLC takes its time from the last look before a write is sent: the write has the wire then, so that nothing else gets there.
    held_from_the_last_look: Arc<AtomicBool>,
}

impl Plant {
    async fn start(name: &str, settings: Settings) -> Self {
        for who in ["HMI", "READER", "OWN"] {
            std::env::set_var(format!("OPENTAG_TEST_UA_{who}"), who.to_lowercase());
            std::env::set_var("OPENTAG_TEST_UA_PW", "pw");
        }
        let plc = Arc::new(ModbusSlave::start().await.unwrap());
        plc.set_holding(0, 100);
        plc.set_holding(1, 1); // REMOTE
        plc.set_holding(2, 7);
        let wire = CountingProxy::start(plc.addr()).await.unwrap();
        let mut tags = json!([
            {"name": "Loop.SP", "address": "400001", "dtype": "uint16", "write": settings.grant},
            {"name": "REMOTE", "address": "400002", "dtype": "uint16"},
            {"name": "PV", "address": "400003", "dtype": "uint16"}]);
        if settings.grant.is_null() {
            tags[0].as_object_mut().unwrap().remove("write");
        }
        let project = json!({"version": 2, "revision": 1, "name": "ua-writes", "channels": [{"name": "Plant", "devices": [
            {"id": DEV, "channel": "Plant", "name": "PLC1", "driver": "modbus_tcp", "host": "127.0.0.1",
             "port": wire.addr().port(), "scan_ms": 100, "min_scan_ms": 100, "timeout_ms": settings.timeout_ms, "retries": 0,
             "publish": {"sub_device_id": "PLC1"}, "writes": {"enabled": settings.device_on, "identity": "none"},
             "tags": tags}]}]});
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let node = |dir: &str| {
            let pki = PathBuf::from(dir).join("pki");
            for (from, to) in [
                (KEYS.join("own/cert.der"), "trusted/client.der"),
                (SERVER_KEYS.join("own/cert.der"), "own/cert.der"),
                (SERVER_KEYS.join("private/private.pem"), "private/private.pem"),
            ] {
                std::fs::create_dir_all(pki.join(to).parent().unwrap()).unwrap();
                std::fs::copy(from, pki.join(to)).unwrap();
            }
            let one = |who: &str, role: &str| {
                format!("{{username_env: OPENTAG_TEST_UA_{who}, password_env: OPENTAG_TEST_UA_PW{role}}}")
            };
            let users = [one("HMI", ", write_role: operator"), one("READER", ""), one("OWN", ", write_role: ua-own")]
                .join(", ");
            format!(
                "opcua_server:\n  enabled: true\n  endpoint: \"opc.tcp://127.0.0.1:{port}/opentag\"\n  anonymous: true\n  \
                 pki_dir: \"{dir}/pki\"\n  users: [{users}]\n  \
                 security_policies: [None, Basic256Sha256_Sign, Basic256Sha256_SignAndEncrypt]\n\
                 writes: {{{}, limits: {{refusals_before_suspension: 100000, per_device_per_min: 1000, \
                 per_principal_per_min: 1000, per_node_per_min: 1000}}}}\n",
                settings.writes
            )
        };
        let rig = Rig::start(name, &project, node).await;
        let poller = rig.poller.clone();
        let audit = Arc::new(AuditLog::new(Some(rig.dir().join("audit.jsonl"))));
        let kill_file = rig.dir().join("config/writes.disabled");
        // whoever has an account asks over the API, which nobody does here
        let people = Arc::new(|_: &_| false);
        let writes = WriteService::new(poller.clone(), people, audit.clone(), poller.writes_cfg(), kill_file, None);
        let roles = Arc::new(StdMutex::new(HashMap::new()));
        let held_from_the_last_look = Arc::new(AtomicBool::new(false));
        let (own, holds, log, slave) = (roles.clone(), held_from_the_last_look.clone(), audit.clone(), plc.clone());
        let role_of = move |name: &str| {
            let sending = AuditFilter { action: Some("write.sending".into()), ..Default::default() };
            if holds.load(SeqCst) && !log.tail(1, 0, &sending).is_empty() {
                slave.hold();
            }
            Role::built_in(name).or_else(|| own.lock().unwrap().get(name).copied())
        };
        poller.set_write_service(writes, Arc::new(role_of));
        eventually("the device is polled", 30, || {
            let good = |tag: &str| poller.store.get(DEV, tag).is_some_and(|v| v.quality == Quality::Good);
            good("Loop.SP") && good("REMOTE") && good("PV")
        })
        .await;
        Self { rig, audit, plc, wire, port, roles, held_from_the_last_look }
    }

    async fn connect(&self, (policy, mode): (&str, MessageSecurityMode), who: IdentityToken) -> Arc<Session> {
        self.connect_for(policy, mode, who, Duration::from_secs(60)).await
    }

    /// `patience`: how long the client waits for an answer, which it tells the server.
    async fn connect_for(
        &self,
        policy: &str,
        mode: MessageSecurityMode,
        who: IdentityToken,
        patience: Duration,
    ) -> Arc<Session> {
        let port = self.port;
        eventually("the server listens", 60, || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()).await;
        let mut client = builder(&KEYS).request_timeout(patience).client().unwrap();
        let url = format!("opc.tcp://127.0.0.1:{}/opentag", self.port);
        let (session, events) = client.connect_to_matching_endpoint((url.as_str(), policy, mode), who).await.unwrap();
        events.spawn();
        let up = tokio::time::timeout(Duration::from_secs(60), session.wait_for_connection()).await;
        assert!(up.unwrap(), "no session");
        session
    }

    /// Frames that write something, as the device got them.
    fn frames(&self) -> usize {
        self.wire.non_read_frames().len()
    }

    fn lines(&self, action: &str) -> Vec<Value> {
        self.audit.tail(1000, 0, &AuditFilter { action: Some(action.into()), ..Default::default() })
    }

    async fn finish(self) {
        self.rig.finish().await;
    }
}

fn node(tag: &str) -> NodeId {
    NodeId::new(2, format!("Plant.PLC1.{tag}"))
}

fn value(tag: &str, value: impl Into<Variant>) -> WriteValue {
    WriteValue {
        node_id: node(tag),
        attribute_id: AttributeId::Value as u32,
        index_range: NumericRange::None,
        value: DataValue::value_only(value),
    }
}

async fn write(session: &Session, values: &[WriteValue]) -> Vec<StatusCode> {
    session.write(values).await.unwrap()
}

async fn read(session: &Session, tag: &str, attribute: AttributeId) -> Option<Variant> {
    let what = ReadValueId { node_id: node(tag), attribute_id: attribute as u32, ..Default::default() };
    session.read(&[what], TimestampsToReturn::Neither, 0.0).await.unwrap().remove(0).value
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_writes_a_granted_tag_and_is_refused_everywhere_else() {
    let plant = Plant::start("ua-write", Settings::default()).await;
    let hmi = plant.connect(SECURE, user("hmi")).await;
    let (read_only, both) = (Some(Variant::Byte(1)), Some(Variant::Byte(3)));
    for (tag, level) in [("Loop.SP", &both), ("REMOTE", &read_only), ("PV", &read_only)] {
        assert_eq!(&read(&hmi, tag, AttributeId::AccessLevel).await, level, "{tag}");
        assert_eq!(&read(&hmi, tag, AttributeId::UserAccessLevel).await, level, "{tag}");
    }
    assert_eq!(write(&hmi, &[value("Loop.SP", 500u16)]).await, [StatusCode::Good]);
    assert_eq!((plant.plc.holding(0), plant.frames()), (500, 1));
    eventually("clients read what was written", 30, || {
        plant.rig.poller.store.get(DEV, "Loop.SP").and_then(|v| v.value?.as_f64()) == Some(500.0)
    })
    .await;

    // the values of one request each have an answer of their own
    let dated = WriteValue { value: DataValue::new_now(600u16), ..value("Loop.SP", 0u16) };
    let part = WriteValue { index_range: NumericRange::Index(0), ..value("Loop.SP", 600u16) };
    let name = WriteValue { attribute_id: AttributeId::DisplayName as u32, ..value("Loop.SP", "x") };
    let answers = write(
        &hmi,
        &[
            value("Loop.SP", 600i16),
            value("Loop.SP", 600f32),
            value("Loop.SP", "600"),
            value("Loop.SP", vec![600u16]),
            value("Loop.SP", 1001u16),
            dated,
            part,
            value("PV", 600u16),
            value("Nowhere", 600u16),
            value("Loop.SP", 601u16),
            name,
        ],
    )
    .await;
    let expected = [
        StatusCode::BadTypeMismatch,
        StatusCode::BadTypeMismatch,
        StatusCode::BadTypeMismatch,
        StatusCode::BadTypeMismatch,
        StatusCode::BadOutOfRange,
        StatusCode::BadWriteNotSupported,
        StatusCode::BadWriteNotSupported,
        StatusCode::BadNotWritable,
        StatusCode::BadNodeIdUnknown,
        StatusCode::Good,
        StatusCode::BadNotWritable,
    ];
    assert_eq!(answers, expected);
    assert_eq!((plant.plc.holding(0), plant.plc.holding(2), plant.frames()), (601, 7, 2));

    // the interlock of the tag
    plant.plc.set_holding(1, 0);
    eventually("the interlock is read", 30, || {
        plant.rig.poller.store.get(DEV, "REMOTE").and_then(|v| v.value?.as_f64()) == Some(0.0)
    })
    .await;
    assert_eq!(write(&hmi, &[value("Loop.SP", 700u16)]).await, [StatusCode::BadInvalidState]);
    assert_eq!(plant.frames(), 2);

    // who it was
    let done = plant.lines("write.done");
    assert_eq!(done.len(), 2);
    let (line, caller) = (&done[0], &done[0]["detail"]["caller"]);
    assert_eq!(
        (&line["who"], &line["via"], &line["role"]),
        (&json!("hmi"), &json!("opcua_server"), &json!("operator"))
    );
    assert_eq!(
        (&line["detail"]["client"], &caller["application_uri"]),
        (&json!("SCADA"), &json!("urn:scada")),
        "{line}"
    );
    let trusted = plant.rig.poller.opcua_certificates().unwrap()["trusted"][0]["thumbprint"].clone();
    assert_eq!(caller["certificate"], trusted, "{line}");
    assert!(caller["session"].is_string(), "{line}");
    // 4 types, 1 range, 2 that are not supported, 1 without a grant and 1 interlock
    assert_eq!(plant.lines("write.refused").len(), 9);
    plant.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_a_user_with_a_role_over_an_encrypted_connection_writes() {
    let plant = Plant::start("ua-who", Settings::default()).await;
    let denied = [
        (SECURE, IdentityToken::Anonymous, "anonymous", "an anonymous client writes nothing"),
        (SECURE, user("reader"), "reader", "no write role"),
        // its role is not one of the node yet
        (SECURE, user("own"), "own", "no role of the name"),
        (SIGNED, user("hmi"), "hmi", "not signed and encrypted"),
        (PLAIN, user("hmi"), "hmi", "not signed and encrypted"),
    ];
    let count = denied.len();
    for (n, (how, who, name, why)) in denied.into_iter().enumerate() {
        let session = plant.connect(how, who).await;
        assert_eq!(read(&session, "Loop.SP", AttributeId::AccessLevel).await, Some(Variant::Byte(3)), "{name}");
        assert_eq!(read(&session, "Loop.SP", AttributeId::UserAccessLevel).await, Some(Variant::Byte(1)), "{name}");
        assert_eq!(write(&session, &[value("Loop.SP", 500u16)]).await, [StatusCode::BadUserAccessDenied], "{name}");
        let lines = plant.lines("write.refused");
        assert_eq!(lines.len(), n + 1);
        let (line, detail) = (&lines[0], &lines[0]["detail"]);
        assert_eq!((&line["who"], &detail["reason"]), (&json!(name), &json!("write.role")), "{line}");
        assert!(detail["message"].as_str().unwrap().contains(why), "{line}");
        let _ = session.disconnect().await;
    }
    assert_eq!(plant.frames(), 0);

    // a role of the node's own, from the moment that it is there and for as long
    let own = plant.connect(SECURE, user("own")).await;
    let may = |role: Role| plant.roles.lock().unwrap().insert("ua-own".into(), role);
    may(Role::new("ua-own", Permissions::of(&[Permission::WritePlc])).unwrap());
    // the grant does not name it
    assert_eq!(write(&own, &[value("Loop.SP", 500u16)]).await, [StatusCode::BadUserAccessDenied]);
    may(Role::Operator);
    assert_eq!(read(&own, "Loop.SP", AttributeId::UserAccessLevel).await, Some(Variant::Byte(3)));
    assert_eq!(write(&own, &[value("Loop.SP", 500u16)]).await, [StatusCode::Good]);
    plant.roles.lock().unwrap().clear();
    assert_eq!(write(&own, &[value("Loop.SP", 600u16)]).await, [StatusCode::BadUserAccessDenied]);
    assert_eq!((plant.frames(), plant.lines("write.refused").len()), (1, count + 2));

    // a certificate that is not trusted any more ends the writes of the sessions that are open
    let thumbprint = plant.rig.poller.opcua_certificates().unwrap()["trusted"][0]["thumbprint"].clone();
    let hmi = plant.connect(SECURE, user("hmi")).await;
    assert_eq!(write(&hmi, &[value("Loop.SP", 610u16)]).await, [StatusCode::Good]);
    let reject = opentag_api::CertAction::Reject;
    plant.rig.poller.opcua_certificate_action(thumbprint.as_str().unwrap(), reject).unwrap();
    assert_eq!(write(&hmi, &[value("Loop.SP", 620u16)]).await, [StatusCode::BadUserAccessDenied]);
    assert_eq!((plant.frames(), plant.plc.holding(0)), (2, 610));
    plant.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_switch_alone_keeps_every_write_from_the_wire() {
    let grant = |change: Value| {
        let mut grant = Settings::default().grant;
        grant.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
        grant
    };
    let off = "enabled: false, interfaces: [rest, opcua_server]";
    let two = json!({"interfaces": ["rest"], "confirm": "two_person"});
    let cases: [(&str, Settings, StatusCode); 6] = [
        ("node", Settings { writes: off, ..Default::default() }, StatusCode::BadNotWritable),
        (
            "interface",
            Settings {
                writes: "enabled: true, interfaces: [rest]",
                grant: grant(json!({"interfaces": ["rest"]})),
                ..Default::default()
            },
            StatusCode::BadNotWritable,
        ),
        (
            "grant",
            Settings { grant: grant(json!({"interfaces": ["rest"]})), ..Default::default() },
            StatusCode::BadNotWritable,
        ),
        ("two-people", Settings { grant: grant(two), ..Default::default() }, StatusCode::BadNotWritable),
        ("no-grant", Settings { grant: Value::Null, ..Default::default() }, StatusCode::BadNotWritable),
        ("device", Settings { device_on: false, ..Default::default() }, StatusCode::BadNotWritable),
    ];
    let plants = cases.into_iter().map(|(name, settings, expected)| async move {
        let plant = Plant::start(&format!("ua-off-{name}"), settings).await;
        let hmi = plant.connect(SECURE, user("hmi")).await;
        assert_eq!(read(&hmi, "Loop.SP", AttributeId::AccessLevel).await, Some(Variant::Byte(1)), "{name}");
        assert_eq!(write(&hmi, &[value("Loop.SP", 500u16)]).await, [expected], "{name}");
        assert_eq!((plant.frames(), plant.plc.holding(0)), (0, 100), "{name}");
        plant.finish().await;
    });
    for plant in plants {
        plant.await;
    }

    // the kill switch holds from one write to the next
    let plant = Plant::start("ua-off-kill", Settings::default()).await;
    let hmi = plant.connect(SECURE, user("hmi")).await;
    assert_eq!(write(&hmi, &[value("Loop.SP", 500u16)]).await, [StatusCode::Good]);
    std::fs::write(plant.rig.dir().join("config/writes.disabled"), "").unwrap();
    assert_eq!(write(&hmi, &[value("Loop.SP", 600u16)]).await, [StatusCode::BadInvalidState]);
    assert_eq!((plant.frames(), plant.plc.holding(0)), (1, 500));
    plant.finish().await;
}

/// The settings are read anew: what can be written is in the address space.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turning_the_writes_of_the_server_off_takes_a_reload_and_no_restart() {
    let plant = Plant::start("ua-reload", Settings::default()).await;
    let hmi = plant.connect(SECURE, user("hmi")).await;
    assert_eq!(write(&hmi, &[value("Loop.SP", 500u16)]).await, [StatusCode::Good]);
    let file = plant.rig.dir().join("config/node.yaml");
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, text.replace("writes: {enabled: true", "writes: {enabled: false")).unwrap();
    plant.rig.poller.reload().await.expect("reload");
    let hmi = plant.connect(SECURE, user("hmi")).await;
    assert_eq!(read(&hmi, "Loop.SP", AttributeId::AccessLevel).await, Some(Variant::Byte(1)));
    assert_eq!(write(&hmi, &[value("Loop.SP", 600u16)]).await, [StatusCode::BadNotWritable]);
    assert_eq!((plant.frames(), plant.plc.holding(0)), (1, 500));
    plant.finish().await;
}

/// A reload takes its time before it comes to this server, which goes on with the users that it was started with until then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_user_who_has_lost_the_role_writes_nothing_while_a_reload_goes_on() {
    let plant = Plant::start("ua-reloading", Settings::default()).await;
    let hmi = plant.connect(SECURE, user("hmi")).await;
    assert_eq!(write(&hmi, &[value("Loop.SP", 500u16)]).await, [StatusCode::Good]);
    // the new project is loaded, and nothing of it is applied yet
    plant.rig.poller.loaded.write().unwrap().poller.opcua_server.users[0].write_role = None;
    assert_eq!(write(&hmi, &[value("Loop.SP", 600u16)]).await, [StatusCode::BadInvalidState]);
    assert_eq!((plant.frames(), plant.plc.holding(0)), (1, 500));
    plant.finish().await;
}

/// The node stops while the PLC takes its time over a write that nobody waits for any more: its end is on record when the node has stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_that_stops_waits_for_the_outcome_of_a_write() {
    let plant = Plant::start("ua-stopping", Settings::default()).await;
    let hmi = plant.connect(SECURE, user("hmi")).await;
    plant.held_from_the_last_look.store(true, SeqCst);
    let asked = tokio::spawn(async move { hmi.write(&[value("Loop.SP", 500u16)]).await });
    eventually("the write is on the wire", 30, || plant.frames() == 1).await;
    asked.abort();
    let poller = plant.rig.poller.clone();
    let stopping = tokio::spawn(async move { poller.stop().await });
    eventually("the node stops", 30, || plant.rig.poller.stopping.load(SeqCst)).await;
    plant.held_from_the_last_look.store(false, SeqCst);
    plant.plc.release();
    stopping.await.unwrap();
    assert_eq!(plant.lines("write.done").len(), 1);
    plant.finish().await;
}

/// The client gives up while its write waits for the wire: it is not sent later, when nobody expects it any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_whose_client_gave_up_before_it_was_sent_is_never_sent() {
    let plant = Plant::start("ua-left", Settings::default()).await;
    let hmi = plant.connect_for(SECURE.0, SECURE.1, user("hmi"), Duration::from_secs(5)).await;
    plant.plc.hold();
    eventually("a poll holds the wire", 30, || plant.plc.waiting() > 0).await;
    let answer = hmi.write(&[value("Loop.SP", 500u16), value("Loop.SP", 501u16)]).await;
    assert!(answer.is_err(), "{answer:?}");
    // the server ends the request after the time that the client gave it, which can be a moment later than the client does
    let another = plant.connect(SECURE, user("hmi")).await;
    assert!(read(&another, "PV", AttributeId::Value).await.is_some());
    plant.plc.release();
    eventually("the end of the write is on record", 30, || !plant.lines("write.refused").is_empty()).await;
    let line = &plant.lines("write.refused")[0];
    assert_eq!(line["detail"]["reason"], "write.cancelled", "{line}");
    assert_eq!((plant.frames(), plant.plc.holding(0)), (0, 100));
    plant.finish().await;
}

/// The connection of the client breaks, which nobody tells the server: its write is too old when the wire is free.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_of_a_client_that_is_gone_is_not_sent_later() {
    let plant = Plant::start("ua-gone", Settings::default()).await;
    let hmi = plant.connect(SECURE, user("hmi")).await;
    plant.plc.hold();
    eventually("a poll holds the wire", 30, || plant.plc.waiting() > 0).await;
    let asked = tokio::spawn(async move { hmi.write(&[value("Loop.SP", 500u16)]).await });
    let since = std::time::Instant::now();
    eventually("the write is too old", 30, || since.elapsed() > Duration::from_secs(11)).await;
    asked.abort();
    plant.plc.release();
    eventually("the end of the write is on record", 30, || !plant.lines("write.refused").is_empty()).await;
    let line = &plant.lines("write.refused")[0];
    assert!(line["detail"]["message"].as_str().unwrap().contains("within 10 s"), "{line}");
    assert_eq!((plant.frames(), plant.plc.holding(0)), (0, 100));
    plant.finish().await;
}

/// The client gives up while the PLC takes its time: what became of the write is on record all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_outcome_of_a_write_is_recorded_when_its_client_gave_up_meanwhile() {
    let plant = Plant::start("ua-gave-up", Settings::default()).await;
    let hmi = plant.connect_for(SECURE.0, SECURE.1, user("hmi"), Duration::from_secs(5)).await;
    plant.held_from_the_last_look.store(true, SeqCst);
    let answer = hmi.write(&[value("Loop.SP", 500u16)]).await;
    assert!(answer.is_err(), "{answer:?}");
    assert_eq!((plant.frames(), plant.lines("write.done").len()), (1, 0));
    plant.held_from_the_last_look.store(false, SeqCst);
    plant.plc.release();
    eventually("the end of the write is on record", 30, || !plant.lines("write.done").is_empty()).await;
    let line = &plant.lines("write.done")[0];
    assert_eq!((&line["detail"]["outcome"], plant.plc.holding(0)), (&json!("written"), 500), "{line}");
    assert_eq!(plant.frames(), 1, "it is sent once");
    plant.finish().await;
}
