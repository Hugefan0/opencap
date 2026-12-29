//! A Write of a client on its way to a PLC (RFC 0002 section 9). This server decides nothing about it but who the client is, how it is
//! connected and whether what it sent is a value of the variable; the engine, which has the write pipeline, does the rest behind
//! [`TagWriter`]. Without one ([`OpcUaNorth::with_writer`](crate::OpcUaNorth::with_writer)) every variable is read-only.
//!
//! Only a user with a write role whose session was activated over `SignAndEncrypt` and whose client certificate is trusted gets as far as
//! the pipeline with a value. Everybody else is handed over with the reason instead, so that the audit log has them as well.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use opcua::crypto::{CertificateStore, X509};
use opcua::server::address_space::AccessLevel;
use opcua::server::authenticator::UserToken;
use opcua::server::node_manager::RequestContext;
use opcua::types::{DataTypeId, DataValue, MessageSecurityMode, NodeId, StatusCode, Variant};
use serde_json::{json, Map, Value as Json};
use tokio_util::sync::CancellationToken;
use tracing::{error, warn};

use opentag_core::config::{Device, Tag};

use crate::values::default_variant;

/// Why a write was not made, or not for certain. Each has a status code of its own for the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// The tag cannot be written over this server by anybody.
    NotWritable,
    /// The engine does not have the device or the tag any more.
    Gone,
    /// This client may not write it.
    Denied,
    /// No value of the type of the variable.
    Type,
    /// A part of an array, a time or a status: only the value of a variable is written.
    NotSupported,
    /// Not one of the values that the tag may be given.
    Range,
    /// The node, the device or the process does not take it now.
    NotNow,
    /// More writes than the limits allow.
    TooMany,
    /// It cannot be recorded, so it is not made.
    NotRecorded,
    /// The device cannot be reached. Nothing was sent.
    NotSent,
    /// The device refused it.
    Rejected,
    /// The device did not answer: nobody knows whether it was written.
    NoAnswer,
    /// It was written, and the device has another value after it.
    NotTaken,
}

impl Why {
    pub fn status(self) -> StatusCode {
        match self {
            Self::NotWritable => StatusCode::BadNotWritable,
            Self::Gone => StatusCode::BadNodeIdUnknown,
            Self::Denied => StatusCode::BadUserAccessDenied,
            Self::Type => StatusCode::BadTypeMismatch,
            Self::NotSupported => StatusCode::BadWriteNotSupported,
            Self::Range => StatusCode::BadOutOfRange,
            Self::NotNow => StatusCode::BadInvalidState,
            Self::TooMany => StatusCode::BadTooManyOperations,
            Self::NotRecorded => StatusCode::BadResourceUnavailable,
            Self::NotSent => StatusCode::BadNoCommunication,
            Self::Rejected => StatusCode::BadDeviceFailure,
            Self::NoAnswer => StatusCode::BadTimeout,
            Self::NotTaken => StatusCode::Uncertain,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Refused {
    pub why: Why,
    pub message: String,
}

impl Refused {
    pub fn new(why: Why, message: impl Into<String>) -> Self {
        Self { why, message: message.into() }
    }
}

/// The write pipeline of the engine.
#[async_trait]
pub trait TagWriter: Send + Sync {
    /// Somebody can write this tag over this server: its `AccessLevel`.
    fn is_writable(&self, device: &Device, tag: &Tag) -> bool;
    /// Somebody with the role of this name can: the `UserAccessLevel`.
    fn may_write(&self, role: &str, device: &Device, tag: &Tag) -> bool;
    /// Write `value` to a tag, or record why this server refuses to.
    async fn write(
        &self,
        client: Arc<Client>,
        device: &str,
        tag: &str,
        value: Result<Json, Refused>,
    ) -> Result<(), Refused>;
}

/// Who sent a Write, for as long as it takes.
pub struct Client {
    name: String,
    role: Option<String>,
    application: String,
    identity: Map<String, Json>,
    /// Its session is open and is still the one of this user.
    is_open: Box<dyn Fn() -> bool + Send + Sync>,
    /// Its certificate where the trusted ones are, and what it has to be.
    certificate: Option<(PathBuf, Vec<u8>)>,
    /// It does not wait for the answer any more.
    left: Arc<AtomicBool>,
    asked_at: Instant,
    stop: CancellationToken,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client").field("name", &self.name).field("identity", &self.identity).finish_non_exhaustive()
    }
}

impl Client {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The name of the role it writes with.
    pub fn role(&self) -> Option<&str> {
        self.role.as_deref()
    }

    /// What the client says it is. Nothing proves it.
    pub fn application(&self) -> &str {
        &self.application
    }

    /// For the audit log.
    pub fn identity(&self) -> &Map<String, Json> {
        &self.identity
    }

    /// The client waits for the answer, its session is open and is still the one of this user, and its certificate is still trusted.
    pub fn stands(&self) -> Result<(), Refused> {
        let no = |why: Why, message: &str| Err(Refused::new(why, message));
        if self.stop.is_cancelled() {
            return no(Why::NotNow, "the OPC UA server stops");
        }
        if self.left.load(SeqCst) {
            return no(Why::NotNow, "the client does not wait for the answer any more");
        }
        if self.asked_at.elapsed() > LATEST {
            return no(Why::NotNow, "it could not be sent within 10 s of the request");
        }
        if !(self.is_open)() {
            return no(Why::Denied, "the session of the client has ended, or is the one of another user now");
        }
        let Some((file, certificate)) = &self.certificate else {
            return no(Why::Denied, "the client has no certificate");
        };
        if std::fs::read(file).is_ok_and(|trusted| trusted == *certificate) {
            return Ok(());
        }
        no(Why::Denied, "the certificate of the client is not trusted any more")
    }
}

/// Nothing is sent later than this after the client has asked for it. The stack tells nobody when a connection ends, and then forgets the
/// time that the client gave the request too: somebody whose connection broke, or who does not say how long they wait, is not heard of again, and a PLC must not get a value that an operator has given up on.
const LATEST: Duration = Duration::from_secs(10);

/// What a client says about itself, short enough for a line of the log.
fn short(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(200).collect()
}

/// Of a user of the server.
#[derive(Debug, Clone)]
pub(crate) struct User {
    pub name: String,
    pub role: Option<String>,
}

/// A variable that can be written.
struct Target {
    device: usize,
    tag: usize,
    data_type: DataTypeId,
}

/// The variables as they are when the server has built them.
struct Variables {
    targets: HashMap<NodeId, Target>,
    /// The node of each device and the device, the longest first: what is below it is one of its tags.
    devices: Vec<(String, usize)>,
}

/// One Value that a client wants written.
pub(crate) struct Asked {
    pub node: NodeId,
    pub value: DataValue,
    pub in_part: bool,
}

/// The users that may write, the variables that can be written, and the way to the PLCs.
pub(crate) struct ClientWrites {
    writer: Arc<dyn TagWriter>,
    /// By the id of their token.
    users: BTreeMap<String, User>,
    devices: Arc<Vec<Device>>,
    trusted: PathBuf,
    stop: CancellationToken,
    variables: OnceLock<Variables>,
    /// One for each device: a client that sends two requests without waiting gets them written in the order that they came in.
    turns: Vec<tokio::sync::Mutex<()>>,
}

/// Ends the token of a user whose session was activated over an encrypted connection. A token is given anew with every activation, so
/// a session that goes on over another connection does not keep it.
const ENCRYPTED: &str = " (encrypted)";

/// The id of the user, without how they are connected.
pub(crate) fn user_id(token: &UserToken) -> &str {
    token.0.strip_suffix(ENCRYPTED).unwrap_or(&token.0)
}

impl ClientWrites {
    pub fn new(
        writer: Arc<dyn TagWriter>,
        users: BTreeMap<String, User>,
        devices: Arc<Vec<Device>>,
        pki: &std::path::Path,
        stop: CancellationToken,
    ) -> Self {
        let turns = devices.iter().map(|_| tokio::sync::Mutex::default()).collect();
        Self { writer, users, devices, trusted: pki.join("trusted"), stop, variables: OnceLock::new(), turns }
    }

    pub fn is_writable(&self, device: &Device, tag: &Tag) -> bool {
        tag.write.is_some() && self.writer.is_writable(device, tag)
    }

    /// The address space is built: `nodes` are the variables with a tag that can be written, `devices` the path of each device.
    pub fn bind<'a>(
        &self,
        nodes: impl Fn(&str, &str) -> Option<(NodeId, DataTypeId)>,
        paths: impl Iterator<Item = (usize, &'a str)>,
    ) {
        let mut targets = HashMap::new();
        for (d, device) in self.devices.iter().enumerate() {
            for (t, tag) in device.tags.iter().enumerate().filter(|(_, tag)| self.is_writable(device, tag)) {
                if let Some((node, data_type)) = nodes(&device.id, &tag.name) {
                    targets.insert(node, Target { device: d, tag: t, data_type });
                }
            }
        }
        let mut devices: Vec<(String, usize)> = paths.map(|(d, path)| (format!("{path}."), d)).collect();
        devices.sort_by_key(|(path, _)| std::cmp::Reverse(path.len()));
        let _ = self.variables.set(Variables { targets, devices });
    }

    /// The token of a user whose session is activated with this security.
    pub fn token(&self, token: UserToken, mode: MessageSecurityMode) -> UserToken {
        let writes = self.users.get(&token.0).is_some_and(|user| user.role.is_some());
        if writes && mode == MessageSecurityMode::SignAndEncrypt {
            UserToken(format!("{}{ENCRYPTED}", token.0))
        } else {
            token
        }
    }

    /// The level that a user has: `CurrentWrite` goes from whoever cannot write the variable.
    pub fn level(&self, token: &UserToken, level: AccessLevel, node: &NodeId) -> AccessLevel {
        if !level.contains(AccessLevel::CURRENT_WRITE) {
            return level;
        }
        let role = self.users.get(user_id(token)).and_then(|user| user.role.as_deref());
        let target = self.variables.get().and_then(|variables| variables.targets.get(node));
        let may = match (role, target) {
            (Some(role), Some(at)) if token.0.ends_with(ENCRYPTED) => {
                let device = &self.devices[at.device];
                self.writer.may_write(role, device, &device.tags[at.tag])
            }
            _ => false,
        };
        if may {
            level
        } else {
            level - AccessLevel::CURRENT_WRITE
        }
    }

    /// Who sends this request, and why they write nothing when they do not.
    fn client(&self, context: &RequestContext, left: Arc<AtomicBool>) -> (Client, Result<(), Refused>) {
        let session = context.session.read();
        let user = self.users.get(user_id(&context.token));
        let certificate = session.client_certificate();
        let about = session.application_description();
        let mut identity = Map::new();
        let mut put = |key: &str, value: &str| {
            if !value.is_empty() {
                identity.insert(key.into(), json!(short(value)));
            }
        };
        put("session", &session.session_id().to_string());
        put("session_name", session.session_name());
        put("application", about.application_name.text.as_ref());
        put("application_uri", about.application_uri.as_ref());
        put("certificate", &certificate.map(|c| c.thumbprint().as_hex_string()).unwrap_or_default());
        let denied = |why: &str| Err(Refused::new(Why::Denied, why));
        let may = match user {
            None => denied("an anonymous client writes nothing"),
            Some(User { role: None, .. }) => denied("the user has no write role in the settings of the OPC UA server"),
            // the session was made over an encrypted connection, and activated over one last
            Some(_)
                if !context.token.0.ends_with(ENCRYPTED)
                    || session.message_security_mode() != MessageSecurityMode::SignAndEncrypt =>
            {
                denied("nothing is written over a connection that is not signed and encrypted")
            }
            Some(_) => Ok(()),
        };
        let client = Client {
            name: user.map_or_else(|| "anonymous".into(), |user| short(&user.name)),
            role: user.and_then(|user| user.role.clone()),
            application: short(about.application_name.text.as_ref()),
            identity,
            is_open: Box::new({
                let (session, token) = (context.session.clone(), context.token.clone());
                move || {
                    let session = session.read();
                    // a session that was closed keeps its token
                    session.is_activated()
                        && session.user_token() == Some(&token)
                        && session.deadline() >= Instant::now()
                }
            }),
            certificate: certificate.and_then(|c| self.trusted_file(c)),
            left,
            asked_at: Instant::now(),
            stop: self.stop.clone(),
        };
        (client, may)
    }

    fn trusted_file(&self, certificate: &X509) -> Option<(PathBuf, Vec<u8>)> {
        Some((self.trusted.join(CertificateStore::cert_file_name(certificate)), certificate.to_der().ok()?))
    }

    /// The device and the name of the tag of a variable, and its type when it can be written.
    fn names(&self, node: &NodeId) -> Option<(usize, String, Option<DataTypeId>)> {
        let variables = self.variables.get()?;
        if let Some(at) = variables.targets.get(node) {
            return Some((at.device, self.devices[at.device].tags[at.tag].name.clone(), Some(at.data_type)));
        }
        let path = node.identifier.to_string();
        let path = path.strip_prefix("s=").unwrap_or(&path);
        let (base, device) = variables.devices.iter().find(|(base, _)| path.starts_with(base.as_str()))?;
        Some((*device, path[base.len()..].to_string(), None))
    }

    /// Write these values, one after the other. What has begun ends whether the client waits for it or not: the server drops this
    /// future when the time that the client gave it is over, and the audit log has to have the outcome all the same.
    pub async fn write(self: &Arc<Self>, context: &RequestContext, items: Vec<Asked>) -> Vec<StatusCode> {
        let left = Arc::new(AtomicBool::new(false));
        let _leaves = Leaves(left.clone());
        let (client, may) = self.client(context, left.clone());
        let (this, client, asked) = (self.clone(), Arc::new(client), items.len());
        let work = tokio::spawn(async move {
            let mut answers = Vec::with_capacity(asked);
            for item in items {
                if left.load(SeqCst) {
                    // nobody asks for the rest any more, and nothing of it was begun
                    warn!(user = %client.name, begun = answers.len(), asked, "opcua_server.write_abandoned");
                    break;
                }
                answers.push(this.write_one(&client, may.as_ref(), item).await);
            }
            answers
        });
        match work.await {
            Ok(answers) => answers,
            Err(e) => {
                error!(error = %e, "opcua_server.write_failed");
                vec![StatusCode::BadInternalError; asked]
            }
        }
    }

    async fn write_one(&self, client: &Arc<Client>, may: Result<&(), &Refused>, item: Asked) -> StatusCode {
        let Some((device, tag, data_type)) = self.names(&item.node) else { return StatusCode::BadNotWritable };
        let value = match (data_type, may) {
            (None, _) => Err(Refused::new(Why::NotWritable, "the tag is not writable over the OPC UA server")),
            (_, Err(why)) => Err(why.clone()),
            (Some(data_type), Ok(())) => value_of(data_type, &item),
        };
        // refusals wait for nothing
        let _turn = match &value {
            Ok(_) => Some(self.turns[device].lock().await),
            Err(_) => None,
        };
        match self.writer.write(client.clone(), &self.devices[device].id, &tag, value).await {
            Ok(()) => StatusCode::Good,
            Err(refused) => refused.why.status(),
        }
    }
}

/// Notes that the client has left when it goes.
struct Leaves(Arc<AtomicBool>);

impl Drop for Leaves {
    fn drop(&mut self) {
        self.0.store(true, SeqCst);
    }
}

/// The value of an [`Asked`], which has to be of the very type of the variable (Part 4, 5.11.4).
fn value_of(data_type: DataTypeId, item: &Asked) -> Result<Json, Refused> {
    let not_supported = |what: &str| Err(Refused::new(Why::NotSupported, what));
    if item.in_part {
        return not_supported("a part of a value is not written");
    }
    let sent = &item.value;
    if sent.source_timestamp.is_some() || sent.server_timestamp.is_some() {
        return not_supported("a timestamp is not written with a value");
    }
    if sent.status.is_some_and(|status| status != StatusCode::Good) {
        return not_supported("a status is not written with a value");
    }
    let wrong = |what: String| Err(Refused::new(Why::Type, what));
    let Some(value) = &sent.value else { return wrong("there is no value".into()) };
    if value.type_id() != default_variant(data_type).type_id() {
        return wrong(format!("a {data_type:?} is needed"));
    }
    let json = match value {
        Variant::Boolean(v) => json!(v),
        Variant::SByte(v) => json!(v),
        Variant::Byte(v) => json!(v),
        Variant::Int16(v) => json!(v),
        Variant::UInt16(v) => json!(v),
        Variant::Int32(v) => json!(v),
        Variant::UInt32(v) => json!(v),
        Variant::Int64(v) => json!(v),
        Variant::UInt64(v) => json!(v),
        // the shortest number that is this float, which is what a person means by the limits of the tag: 0.1, not 0.10000000149
        Variant::Float(v) => v.to_string().parse::<f64>().map_or(Json::Null, |v| json!(v)),
        Variant::Double(v) => json!(v),
        Variant::String(v) => v.value().as_deref().map_or(Json::Null, |v| json!(v)),
        _ => Json::Null,
    };
    // JSON has no infinity and nothing that is not a number, and a string can be none at all
    if json.is_null() {
        return wrong("it is not a value that can be written".into());
    }
    Ok(json)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(value: Variant) -> Asked {
        Asked { node: NodeId::null(), value: DataValue::value_only(value), in_part: false }
    }

    #[test]
    fn a_value_is_taken_when_it_has_the_type_of_the_variable() {
        let long = "x".repeat(300);
        let cases = [
            (DataTypeId::Boolean, Variant::from(true), json!(true)),
            (DataTypeId::SByte, Variant::from(-8i8), json!(-8)),
            (DataTypeId::Byte, Variant::from(200u8), json!(200)),
            (DataTypeId::Int16, Variant::from(i16::MIN), json!(i16::MIN)),
            (DataTypeId::UInt16, Variant::from(u16::MAX), json!(u16::MAX)),
            (DataTypeId::Int32, Variant::from(i32::MIN), json!(i32::MIN)),
            (DataTypeId::UInt32, Variant::from(u32::MAX), json!(u32::MAX)),
            (DataTypeId::Int64, Variant::from(i64::MIN), json!(i64::MIN)),
            (DataTypeId::UInt64, Variant::from(u64::MAX), json!(u64::MAX)),
            (DataTypeId::Float, Variant::from(0.1f32), json!(0.1)),
            (DataTypeId::Double, Variant::from(0.1f64), json!(0.1)),
            (DataTypeId::String, Variant::from(long.as_str()), json!(long)),
        ];
        for (data_type, value, json) in &cases {
            assert_eq!(value_of(*data_type, &asked(value.clone())), Ok(json.clone()), "{data_type:?}");
            for (other, ..) in cases.iter().filter(|(other, ..)| other != data_type) {
                let refused = value_of(*other, &asked(value.clone())).unwrap_err();
                assert_eq!(refused.why, Why::Type, "{value:?} as {other:?}");
            }
        }
    }

    #[test]
    fn what_is_no_value_is_refused() {
        let none = Variant::String(opcua::types::UAString::null());
        for (data_type, value) in [
            (DataTypeId::Double, Variant::from(f64::NAN)),
            (DataTypeId::Double, Variant::from(f64::INFINITY)),
            (DataTypeId::Float, Variant::from(f32::NAN)),
            (DataTypeId::Float, Variant::from(f32::NEG_INFINITY)),
            (DataTypeId::String, none),
            (DataTypeId::Int16, Variant::from(vec![1i16])),
            (DataTypeId::Int16, Variant::Empty),
        ] {
            assert_eq!(value_of(data_type, &asked(value.clone())).unwrap_err().why, Why::Type, "{value:?}");
        }
        let empty = Asked { value: DataValue::default(), ..asked(Variant::Empty) };
        assert_eq!(value_of(DataTypeId::Int16, &empty).unwrap_err().why, Why::Type);
        let good = DataValue { status: Some(StatusCode::Good), ..DataValue::value_only(1i16) };
        assert_eq!(value_of(DataTypeId::Int16, &Asked { value: good, ..asked(Variant::Empty) }), Ok(json!(1)));
    }

    #[test]
    fn only_the_token_of_a_user_who_may_write_over_an_encrypted_connection_says_so() {
        struct No;
        #[async_trait]
        impl TagWriter for No {
            fn is_writable(&self, _: &Device, _: &Tag) -> bool {
                false
            }
            fn may_write(&self, _: &str, _: &Device, _: &Tag) -> bool {
                false
            }
            async fn write(&self, _: Arc<Client>, _: &str, _: &str, _: Result<Json, Refused>) -> Result<(), Refused> {
                Ok(())
            }
        }
        let user = |role: Option<&str>| User { name: "u".into(), role: role.map(String::from) };
        let users = BTreeMap::from([("user0".into(), user(Some("operator"))), ("user1".into(), user(None))]);
        let pki = std::path::Path::new("pki");
        let writes = ClientWrites::new(Arc::new(No), users, Arc::default(), pki, CancellationToken::new());
        let secure = MessageSecurityMode::SignAndEncrypt;
        for (id, mode, marked) in [
            ("user0", secure, true),
            ("user0", MessageSecurityMode::Sign, false),
            ("user0", MessageSecurityMode::None, false),
            ("user1", secure, false),
            ("ANONYMOUS", secure, false),
        ] {
            let token = writes.token(UserToken(id.into()), mode);
            assert_eq!((user_id(&token), token.0.ends_with(ENCRYPTED)), (id, marked), "{id} {mode:?}");
        }
    }
}
