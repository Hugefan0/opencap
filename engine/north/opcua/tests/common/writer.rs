//! A stand-in for the engine's write pipeline: it says what can be written, keeps what it was given and answers what the test wants.
//! The real one is tested with this server in `opentag-engine` (`runtime/client_write_tests.rs`).
#![allow(dead_code)]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use opcua::client::{ClientBuilder, IdentityToken, Session};
use opcua::types::MessageSecurityMode;
use serde_json::{json, Value as Json};
use tokio::sync::Semaphore;

use opentag_core::config::{Device, OpcUaUserCfg, Tag};
use opentag_core::store::DeviceWriter;
use opentag_core::value::Value;
use opentag_north_opcua::clientwrite::{Client, Refused, TagWriter, Why};

use super::{rig_with, url, Dir, Rig};

/// The value that makes [`FakeWriter`] panic.
pub const DEFECT: i16 = 666;
/// The role that may write.
pub const ROLE: &str = "operator";

/// One write that the server handed over: who, with which role, the tag, and the value or why there is none.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub who: String,
    pub role: Option<String>,
    pub tag: String,
    pub value: Result<Json, Refused>,
}

pub struct FakeWriter {
    pub calls: Mutex<Vec<Call>>,
    /// What each write answers, in order; `Ok` when there is nothing left.
    pub answers: Mutex<VecDeque<Result<(), Refused>>>,
    /// What the client is right after it was let through [`gate`](Self::gate).
    pub stood: Mutex<Vec<Result<(), Refused>>>,
    /// A write waits here for a permit.
    pub gate: Semaphore,
    /// Where a value goes that is written.
    pub plc: OnceLock<DeviceWriter>,
}

impl FakeWriter {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::default(),
            answers: Mutex::default(),
            stood: Mutex::default(),
            gate: Semaphore::new(1000),
            plc: OnceLock::new(),
        })
    }

    pub fn take(&self) -> Vec<Call> {
        std::mem::take(&mut self.calls.lock().unwrap())
    }
}

#[async_trait]
impl TagWriter for FakeWriter {
    fn is_writable(&self, _: &Device, tag: &Tag) -> bool {
        tag.write.is_some()
    }

    fn may_write(&self, role: &str, _: &Device, tag: &Tag) -> bool {
        role == ROLE && tag.write.is_some()
    }

    async fn write(
        &self,
        client: Arc<Client>,
        _: &str,
        tag: &str,
        value: Result<Json, Refused>,
    ) -> Result<(), Refused> {
        self.calls.lock().unwrap().push(Call {
            who: client.name().into(),
            role: client.role().map(String::from),
            tag: tag.into(),
            value: value.clone(),
        });
        let value = value?;
        assert!(value != DEFECT, "a test of a defect");
        self.gate.acquire().await.unwrap().forget();
        let stands = client.stands();
        self.stood.lock().unwrap().push(stands.clone());
        stands?;
        if client.role() != Some(ROLE) {
            return Err(Refused::new(Why::Denied, "not this role"));
        }
        self.answers.lock().unwrap().pop_front().unwrap_or(Ok(()))?;
        if let (Some(plc), Some(v)) = (self.plc.get(), value.as_i64()) {
            plc.update([(tag, &super::good(Value::Int(v)))]);
        }
        Ok(())
    }
}

/// The tags of [`super::device`], of which `Raw` can be written.
pub fn device(n: usize) -> Device {
    let mut device = super::device(n);
    let raw = device.tags.iter_mut().find(|t| t.name == "Raw").unwrap();
    let grant = json!({"roles": [ROLE], "interfaces": ["opcua_server"], "min": 0, "max": 100, "confirm": "single"});
    raw.write = Some(serde_json::from_value(grant).unwrap());
    device
}

pub const SECURE: (&str, MessageSecurityMode) = ("Basic256Sha256", MessageSecurityMode::SignAndEncrypt);
/// The application URI in the certificate of the client.
pub const CLIENT_URI: &str = "urn:hmi";

/// A server with that writer that trusts one client.
pub struct Plant {
    pub rig: Rig,
    pub writer: Arc<FakeWriter>,
    /// The PKI folder of the client.
    pub keys: PathBuf,
    /// The one of the server.
    pub pki: PathBuf,
    _dirs: [Dir; 2],
}

fn builder(keys: &Path) -> ClientBuilder {
    ClientBuilder::new()
        .application_name("HMI 7")
        .application_uri(CLIENT_URI)
        .product_uri(CLIENT_URI)
        .trust_server_certs(true)
        .create_sample_keypair(true)
        .pki_dir(keys)
        .session_retry_limit(0)
}

/// The users of the server: `hmi` may write, `boss` has a role that may not, `viewer` has none, and `old` is the single one.
fn env(name: &str) -> Option<String> {
    let user = name.strip_prefix("U_").map(str::to_lowercase);
    user.or_else(|| (name == "PW").then(|| "pw".into()))
}

impl Plant {
    pub async fn start(name: &str, writes: bool) -> Self {
        let dirs = [Dir::new(&format!("writes-{name}-s")), Dir::new(&format!("writes-{name}-c"))];
        let (pki, keys) = (dirs[0].0.clone(), dirs[1].0.clone());
        drop(builder(&keys).client().unwrap());
        let der = std::fs::read(keys.join("own/cert.der")).unwrap();
        let cert = opcua::crypto::X509::from_der(&der).unwrap();
        std::fs::create_dir_all(pki.join("trusted")).unwrap();
        std::fs::write(pki.join("trusted").join(opcua::crypto::CertificateStore::cert_file_name(&cert)), der).unwrap();
        let writer = FakeWriter::new();
        let mut rig = rig_with(
            vec![device(1)],
            |c| {
                c.anonymous = true;
                c.username_env = Some("U_OLD".into());
                c.password_env = Some("PW".into());
                let user = |name: &str, role: Option<&str>| OpcUaUserCfg {
                    username_env: format!("U_{name}"),
                    password_env: "PW".into(),
                    write_role: role.map(String::from),
                };
                c.users = vec![user("HMI", Some(ROLE)), user("BOSS", Some("engineer")), user("VIEWER", None)];
                c.pki_dir = Some(pki.to_string_lossy().into());
                c.security_policies =
                    ["None", "Basic256Sha256_Sign", "Basic256Sha256_SignAndEncrypt"].map(String::from).to_vec();
            },
            &env,
            None,
            |north| if writes { north.with_writer(writer.clone()) } else { north },
        )
        .await;
        let _ = writer.plc.set(rig.writers.remove(0));
        Self { rig, writer, keys, pki, _dirs: dirs }
    }

    pub async fn connect(&self, (policy, mode): (&str, MessageSecurityMode), who: Option<&str>) -> Arc<Session> {
        self.connect_for(policy, mode, who, Duration::from_secs(60)).await
    }

    pub async fn connect_for(
        &self,
        policy: &str,
        mode: MessageSecurityMode,
        who: Option<&str>,
        patience: Duration,
    ) -> Arc<Session> {
        let who = who.map_or(IdentityToken::Anonymous, |who| IdentityToken::UserName(who.into(), "pw".into()));
        let mut client = builder(&self.keys).request_timeout(patience).client().unwrap();
        let url = url(self.rig.port);
        let (session, events) = client.connect_to_matching_endpoint((url.as_str(), policy, mode), who).await.unwrap();
        events.spawn();
        let up = tokio::time::timeout(Duration::from_secs(60), session.wait_for_connection()).await;
        assert!(up.unwrap(), "no session");
        session
    }
}

/// What the clients of other stacks do with their scenario `write`, which writes 7: the security mode, the user, the tag, and the status
/// they have to get.
pub const WRITES: [(&str, &str, &str, &str); 5] = [
    ("Sign", "hmi", "Raw", "0x801F0000"),
    ("None", "anonymous", "Raw", "0x801F0000"),
    ("SignAndEncrypt", "viewer", "Raw", "0x801F0000"),
    ("SignAndEncrypt", "hmi", "Level", "0x803B0000"),
    ("SignAndEncrypt", "hmi", "Raw", "0x00000000"),
];

impl Plant {
    /// The result of one of [`WRITES`] is what it has to be, for the client and for the tag.
    pub fn judge(&self, result: &Json, (mode, user, tag, status): (&str, &str, &str, &str)) {
        let what = format!("{mode} {user} {tag}: {result}");
        assert_eq!(result["status"], status, "{what}");
        assert_eq!(result["service_fault"], false, "{what}");
        let written = status == "0x00000000";
        // clients see it with the next look of the server at the tag store, which can be after this client has read it again
        let value = self.rig.store.get("SITE/PLC", tag).and_then(|v| v.value?.as_f64());
        assert_eq!(value == Some(7.0), written, "{what}: {value:?}");
        assert!(written || result["after"] == result["before"], "{what}");
        let calls = self.writer.take();
        assert_eq!((calls.len(), calls[0].who.as_str(), calls[0].tag.as_str()), (1, user, tag), "{what}");
        assert_eq!(calls[0].value.is_ok(), written, "{what}: {calls:?}");
    }
}
