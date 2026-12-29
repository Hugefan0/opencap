//! OPC UA client driver (#46, D-124): reads the configured nodes with the Read service on
//! async-opcua, one request per block of up to `max_items` distinct nodes.
//!
//! Polled by default: the worker's scan period drives the reads, so staleness, the store and the
//! publishers behave as for every other driver. With the device param `update_mode: subscribe` the nodes
//! are monitored items of a subscription instead and the server's notifications reach the tag store through
//! the worker's push path between scans (`subscribe.rs`, D-460, D-461).
//!
//! Read-only (ADR-0008): this crate calls the Read, Browse, CreateSubscription and CreateMonitoredItems
//! services (and closes its session). `tests/read_only.rs` fails if its sources name `write`, `call`,
//! `history_update` or a node-management service.

pub mod browse;
mod connect;
pub mod keys;
pub mod params;
pub mod pin;
pub mod pki;
pub mod subscribe;
pub mod values;

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::TryStreamExt;
use opcua::client::{ClientBuilder, IdentityToken, Session, SessionPollResult};
use opcua::crypto::SecurityPolicy;
use opcua::types::{AttributeId, EndpointDescription, NodeId, ReadValueId, TimestampsToReturn};
use serde_json::{Map, Value as Json};
use tokio::task::JoinHandle;
use tracing::Instrument as _;
use tracing::{debug, warn};

use opentag_core::config::{Device, Tag};
use opentag_core::driver::{
    Block, BlockRef, BrowseRequest, BrowseResult, Driver, DriverError, Plan, PushSink, ReadResult, SubscribeRequest,
    Subscribed,
};
use opentag_core::net;
use opentag_core::secrets;
use opentag_core::sync::lock;
use opentag_core::value::{Quality, TagValue};

pub use params::OpcUaParams;
use values::{data_value_to_tag, Reading};

/// The largest message a subscribing session accepts from the server (as our own OPC UA server sends).
const MAX_MESSAGE_SIZE: usize = 16 * 1024 * 1024;

/// Resolves an environment variable name (the user name and password are never in a file).
pub type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// One node and every tag served by it.
#[derive(Debug, Clone)]
pub struct OpcUaItem {
    pub node: NodeId,
    /// canonical text, the dedupe key
    pub key: String,
    pub tags: Vec<(String, Reading)>,
}

#[derive(Debug)]
pub struct OpcUaBlock {
    pub items: Vec<OpcUaItem>,
    tags: Vec<String>,
    /// `update_mode: subscribe`: the nodes are monitored items; the block is read only for the nodes the
    /// server refused to monitor, and by a one-shot read.
    subscribed: bool,
}

impl OpcUaBlock {
    fn read_label(&self) -> String {
        format!("UA read {} nodes", self.items.len())
    }
}

impl Block for OpcUaBlock {
    fn tags(&self) -> &[String] {
        &self.tags
    }

    fn describe(&self) -> String {
        if self.subscribed {
            format!("UA monitor {} nodes", self.items.len())
        } else {
            self.read_label()
        }
    }

    /// A subscribed block sends nothing per scan.
    fn wire_requests(&self) -> usize {
        usize::from(!self.subscribed)
    }

    fn subscribed(&self) -> bool {
        self.subscribed
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// `ns=2;s=Name`, `i=2258`, `ns=4;g=<guid>`: async-opcua's NodeId grammar.
pub fn parse_node_id(text: &str) -> Result<NodeId, String> {
    let t = text.trim();
    if t.is_empty() {
        return Err("empty NodeId".into());
    }
    t.parse::<NodeId>()
        .map_err(|_| format!("NodeId {text:?}: expected a form like 'ns=7;s=NAME', 'i=2258', 'ns=4;g=<guid>'"))
}

/// Pure: distinct nodes in first-seen order, `max_items` per block; unparsable addresses go to `invalid`.
pub fn plan_tags<'a>(params: &OpcUaParams, tags: impl IntoIterator<Item = &'a Tag>) -> Plan {
    let mut plan = Plan::default();
    let mut items: Vec<OpcUaItem> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for tag in tags.into_iter().filter(|t| t.enabled) {
        if let Some(why) = values::no_opcua_form(tag.dtype) {
            plan.invalid.insert(tag.name.clone(), why.to_string());
            continue;
        }
        // an array tag (D-472): the node's value is an array of this shape
        let dims = match opentag_core::config::arrays::tag_dims("opcua_client", tag) {
            Ok(d) => d,
            Err(e) => {
                plan.invalid.insert(tag.name.clone(), e);
                continue;
            }
        };
        if let Some(why) = dims.as_deref().and_then(values::array_refusal) {
            plan.invalid.insert(tag.name.clone(), why);
            continue;
        }
        match parse_node_id(&tag.address) {
            Err(e) => {
                plan.invalid.insert(tag.name.clone(), e);
            }
            Ok(node) => {
                let key = node.to_string();
                let i = *index.entry(key.clone()).or_insert_with(|| {
                    items.push(OpcUaItem { node, key, tags: Vec::new() });
                    items.len() - 1
                });
                items[i].tags.push((tag.name.clone(), Reading { dtype: tag.dtype, dims }));
            }
        }
    }
    for chunk in items.chunks(params.max_items) {
        let mut names: Vec<String> = chunk.iter().flat_map(|i| i.tags.iter().map(|(n, _)| n.clone())).collect();
        names.sort();
        let block: BlockRef = Arc::new(OpcUaBlock { items: chunk.to_vec(), tags: names, subscribed: params.subscribe });
        plan.blocks.push(block);
    }
    plan
}

pub struct OpcUaClientDriver {
    device: Device,
    pub params: OpcUaParams,
    env: EnvFn,
    session: Option<Arc<Session>>,
    /// Where the session's connection went (D-781).
    reached: connect::Reached,
    event_loop: Option<JoinHandle<opcua::types::StatusCode>>,
    /// The sink of the session's subscriptions: the session's event loop reports its own end through it, so
    /// the worker reconnects at once instead of at the next scan.
    session_sink: Arc<Mutex<Option<PushSink>>>,
    /// Subscriptions were created on this session: `close()` closes the session so the server drops them.
    has_subscriptions: bool,
}

impl Drop for OpcUaClientDriver {
    fn drop(&mut self) {
        // a driver dropped without `close()` must not leave its session task running
        if let Some(h) = self.event_loop.take() {
            h.abort();
        }
    }
}

impl OpcUaClientDriver {
    pub fn new(device: &Device) -> Result<Self, String> {
        Self::with_env(device, Arc::new(secrets::value))
    }

    /// `env` resolves the user name and password variable names.
    pub fn with_env(device: &Device, env: EnvFn) -> Result<Self, String> {
        Ok(Self {
            device: device.clone(),
            params: OpcUaParams::from_device(device)?,
            env,
            session: None,
            reached: Default::default(),
            event_loop: None,
            session_sink: Arc::new(Mutex::new(None)),
            has_subscriptions: false,
        })
    }

    fn session_sink(&self) -> std::sync::MutexGuard<'_, Option<PushSink>> {
        lock(&self.session_sink)
    }

    fn timeout(&self) -> Duration {
        Duration::from_millis(self.device.timeout_ms.max(1) as u64)
    }

    fn where_(&self) -> String {
        format!("{} ({})", self.device.id, self.params.endpoint)
    }

    /// The status the session ended with, and for a refused certificate where to look.
    fn refusal_text(&self, status: opcua::types::StatusCode) -> String {
        use opcua::types::StatusCode as S;
        let certificate = matches!(
            status,
            S::BadSecurityChecksFailed
                | S::BadCertificateUntrusted
                | S::BadCertificateInvalid
                | S::BadCertificateUseNotAllowed
                | S::BadCertificateUriInvalid
                | S::BadCertificateHostNameInvalid
                | S::BadCertificateTimeInvalid
                | S::BadCertificateIssuerTimeInvalid
                | S::BadCertificateRevocationUnknown
        );
        if !certificate || self.params.policy == SecurityPolicy::None {
            return status.to_string();
        }
        if let Some(path) = &self.params.server_certificate {
            return pin::refusal(status, path);
        }
        let pki = self.pki_dir();
        format!(
            "{status} (a certificate was refused: this client keeps the server's certificate in {0}/rejected, move it to {0}/trusted to trust it, \
             or set trust_server_certs; if it is the server that refused this client's certificate, trust that certificate in the server's own list)",
            pki.display()
        )
    }

    fn pki_dir(&self) -> std::path::PathBuf {
        self.params.pki_dir.clone().map(std::path::PathBuf::from).unwrap_or_else(pki::default_dir)
    }

    /// `server_certificate` under security policy None: refused before a socket is opened (D-803).
    fn useless_pin(&self) -> Result<(), String> {
        if self.params.server_certificate.is_some() && self.params.policy == SecurityPolicy::None {
            return Err("server_certificate cannot be checked with security_policy None: the server does not prove there that the certificate \
                        is its own, so anybody could show it; set security_policy and message_mode, or remove server_certificate"
                .into());
        }
        Ok(())
    }

    /// The password of the private key. Without a security policy the key is not used.
    fn key_password(&self) -> Result<Option<String>, String> {
        let Some(name) =
            self.params.private_key_password_env.as_ref().filter(|_| self.params.policy != SecurityPolicy::None)
        else {
            return Ok(None);
        };
        let password = (self.env)(name).filter(|s| !s.is_empty());
        password.map(Some).ok_or_else(|| format!("private_key_password_env: environment variable {name} is not set"))
    }

    fn identity_token(&self) -> Result<IdentityToken, String> {
        match (&self.params.username_env, &self.params.password_env) {
            (None, None) => Ok(IdentityToken::Anonymous),
            // refused before a socket is opened (D-737)
            (Some(_), Some(_)) if self.params.policy == SecurityPolicy::None && !self.params.allow_insecure_password => {
                Err("the user name and password would travel unencrypted (security_policy None): set security_policy and \
                     message_mode, or allow_insecure_password: true to send them all the same"
                    .into())
            }
            (Some(u), Some(p)) => {
                let user = (self.env)(u)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("environment variable {u} is not set"))?;
                let pass = (self.env)(p)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("environment variable {p} is not set"))?;
                Ok(IdentityToken::UserName(user, pass.into()))
            }
            _ => Err("set both username_env and password_env, or neither".into()),
        }
    }
}

/// Work on files, away from the threads of the network.
async fn files<T: Send + 'static>(work: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.map_err(|e| e.to_string())?
}

#[async_trait]
impl Driver for OpcUaClientDriver {
    fn name(&self) -> &'static str {
        "opcua_client"
    }

    fn plan(&self, tags: &[&Tag]) -> Plan {
        plan_tags(&self.params, tags.iter().copied())
    }

    fn connected(&self) -> bool {
        self.session.is_some() && self.event_loop.as_ref().is_some_and(|h| !h.is_finished())
    }

    fn reports_connection(&self) -> bool {
        true
    }

    /// `source_ts` is the server's SourceTimestamp, the time the value last changed at its source, which says nothing
    /// about when it was last read: staleness is counted from the read (ADR-0006, D-326).
    fn stale_by_read_time(&self) -> bool {
        true
    }

    fn connect_timeout(&self) -> Option<Duration> {
        Some(self.timeout() * 2 + Duration::from_secs(2))
    }

    fn peer_address(&self) -> Option<std::net::SocketAddr> {
        self.session.as_ref().and_then(|_| *lock(&self.reached))
    }

    async fn connect(&mut self) -> Result<(), DriverError> {
        self.close().await;
        let lost =
            |this: &Self, why: String| DriverError::ConnectionLost(format!("{}: connect failed: {why}", this.where_()));
        let identity = self.identity_token().map_err(|e| lost(self, e))?;
        self.useless_pin().map_err(|e| lost(self, e))?;
        let password = self.key_password().map_err(|e| lost(self, e))?;
        let p = &self.params;
        let pinned = match p.server_certificate.clone() {
            Some(path) => Some(files(move || pin::read(&path)).await.map_err(|e| lost(self, e))?),
            None => None,
        };
        let pki = self.pki_dir();
        if p.pki_dir.is_none() {
            // the default store must be this user's own (D-658)
            let dir = pki.clone();
            files(move || pki::ensure_private(&dir)).await.map_err(|e| lost(self, e))?;
        }
        let mut b = ClientBuilder::new()
            .application_name("opentag")
            .application_uri(p.application_uri.clone())
            .product_uri(p.application_uri.clone())
            .pki_dir(pki.clone())
            .trust_server_certs(p.trust_server_certs)
            .session_retry_limit(0)
            .session_timeout(p.session_timeout_ms);
        if let Some(ms) = p.channel_lifetime_ms {
            b = b.channel_lifetime(ms);
        }
        if p.subscribe {
            // a Publish request waits at the server for up to one keep-alive: it must not time out first
            let quiet = u64::from(p.keepalive_ms.max(p.publishing_interval_ms.unwrap_or(0)));
            b = b.publish_timeout(Duration::from_millis(quiet.saturating_mul(3)).max(Duration::from_secs(60)));
            // a publish response carries up to 1000 values (`subscribe::MAX_NOTIFICATIONS_PER_PUBLISH`): the
            // stack's 5 chunks of 64 KiB do not hold that many strings
            b = b.max_message_size(MAX_MESSAGE_SIZE).max_chunk_count(MAX_MESSAGE_SIZE / 65_535 + 1);
        }
        let pair = match (&p.certificate, &p.private_key) {
            (Some(c), Some(k)) => {
                b = b.certificate_path(c.clone()).private_key_path(k.clone());
                Some((c.clone(), k.clone()))
            }
            // the places where the library keeps a pair of its own, which it would make without the password
            _ if password.is_some() => {
                let at = |file: &str| pki.join(file).display().to_string();
                Some((at("own/cert.der"), at("private/private.pem")))
            }
            _ => None,
        };
        match pair {
            // documented: a self-signed pair is made at both paths when both files are missing
            Some((c, k)) => {
                let (uri, password) = (p.application_uri.clone(), password.clone());
                files(move || keys::ensure_keypair(&c, &k, &uri, password.as_deref()))
                    .await
                    .map_err(|e| lost(self, e))?;
            }
            None => b = b.create_sample_keypair(p.policy != SecurityPolicy::None),
        }
        // under policy None there may be no certificate, and the library calls that an error at every connect: the engine's
        // log leaves those lines out where they come from inside this span (`logging.rs`)
        let span = match p.policy {
            SecurityPolicy::None => tracing::error_span!("opcua_without_certificate"),
            _ => tracing::Span::none(),
        };
        // the library reads the key itself as well and cannot when it is encrypted: that is no error here either
        let making = if password.is_some() { tracing::error_span!("opcua_without_certificate") } else { span.clone() };
        let client = making.in_scope(|| b.client()).map_err(|e| lost(self, e.join("; ")))?;
        if let Some(password) = password {
            let path = client.certificate_store().read().own_private_key_path();
            let unlocked = files(move || keys::unlock(&path, &password)).await.map_err(|e| lost(self, e))?;
            if unlocked.was_open {
                warn!(device = %self.device.id, "opcua_client.private_key_not_encrypted");
            }
            client.certificate_store().read().set_own_private_key(unlocked.key);
        }
        if let Some(pinned) = &pinned {
            client.certificate_store().read().set_pinned_cert(pinned.clone());
        }
        let policy = p.policy.to_str();
        let bind = net::bind_address(&self.device.params).map_err(|e| lost(self, e))?;
        // the stack would report a failed bind as a status code alone
        if let Some(why) = bind.and_then(|b| net::bind_problem(b, &self.device.host)) {
            return Err(lost(self, why));
        }
        let source = connect::Source { bind, reached: self.reached.clone() };
        // what `Client::connect_to_matching_endpoint` does, over the driver's own TCP connect (D-781)
        let refused = |e: opcua::types::Error| self.refusal_text(e.status());
        let started = tokio::time::timeout(
            self.timeout(),
            async {
                let mut endpoints =
                    client.get_server_endpoints_from_url(source.connector(&p.endpoint)).await.map_err(refused)?;
                if let (Some(pinned), Some(path)) = (&pinned, &p.server_certificate) {
                    let ours = |e: &EndpointDescription| {
                        e.security_policy_uri.as_ref() == p.policy.to_uri() && e.security_mode == p.mode
                    };
                    endpoints = pin::endpoints(endpoints, ours, pinned, path)?;
                }
                client
                    .session_builder()
                    .with_endpoints(endpoints)
                    .connect_to_matching_endpoint((p.endpoint.as_str(), policy, p.mode))
                    .map_err(refused)?
                    .with_connector(source)
                    .user_identity_token(identity)
                    .build(client.certificate_store().clone())
                    .map_err(refused)
            }
            .instrument(span.clone()),
        )
        .await;
        let (session, event_loop) = match started {
            Err(_) => return Err(lost(self, format!("no answer within {} ms", self.device.timeout_ms))),
            Ok(Err(why)) => return Err(lost(self, why)),
            Ok(Ok(x)) => x,
        };
        let session_sink = self.session_sink.clone();
        let mut handle = tokio::spawn(
            async move {
                // Ends the session at the first loss of the connection. The stack would try once to connect again by itself
                // (a fresh transport and channel, ActivateSession on the old session) before it gives up, even with
                // `session_retry_limit(0)`, and a subscription does not deliver after that for as long as the keep-alive
                // watchdog takes to notice (found by `subscriptions_secure.rs`, D-503: a value changed after a cut link
                // arrived 15 s late). The worker owns reconnecting: a new session, new subscriptions, every item's value.
                let stream = event_loop.enter();
                futures_util::pin_mut!(stream);
                let status = loop {
                    match stream.try_next().await {
                        Ok(None) => break opcua::types::StatusCode::Good,
                        Err(status) | Ok(Some(SessionPollResult::ConnectionLost(status))) => break status,
                        Ok(Some(_)) => {}
                    }
                };
                // the session is over (the server went away, the channel closed): its subscriptions are too
                if let Some(sink) = lock(&session_sink).take() {
                    sink.lost(format!("the session ended: {status}"));
                }
                status
            }
            .instrument(span),
        );
        // The session opens, or its event loop ends first with the reason (certificate refused, wrong user, ...): a
        // refusal is reported at once, not after the whole device timeout.
        let opened = tokio::select! {
            up = tokio::time::timeout(self.timeout(), session.wait_for_connection()) => Ok(up),
            ended = &mut handle => Err(ended.unwrap_or(opcua::types::StatusCode::BadInternalError)),
        };
        match opened {
            Ok(Ok(true)) => {
                self.session = Some(session);
                self.event_loop = Some(handle);
                Ok(())
            }
            Err(status) => Err(lost(self, self.refusal_text(status))),
            Ok(other) => {
                let why = match tokio::time::timeout(Duration::from_millis(500), &mut handle).await {
                    Ok(Ok(status)) => self.refusal_text(status),
                    _ => match other {
                        Err(_) => format!("no session within {} ms", self.device.timeout_ms),
                        _ => "the session did not open".into(),
                    },
                };
                handle.abort();
                Err(lost(self, why))
            }
        }
    }

    async fn close(&mut self) {
        // no report from a session this driver closes itself
        self.session_sink().take();
        if std::mem::take(&mut self.has_subscriptions) && self.connected() {
            // CloseSession with DeleteSubscriptions: the server frees the monitored items now instead of
            // when the subscription's lifetime or the session runs out. Bounded: a dead link is not waited for.
            if let Some(session) = &self.session {
                let limit = self.timeout().min(Duration::from_secs(2));
                let _ = tokio::time::timeout(limit, session.disconnect()).await;
            }
        }
        if let Some(h) = self.event_loop.take() {
            h.abort();
        }
        self.session = None;
    }

    /// `update_mode: subscribe` (D-461): monitored items for the blocks of the request, on the session
    /// `connect()` just opened. The worker calls this after every connect, so a returning server gets its
    /// subscriptions again.
    async fn subscribe(&mut self, request: &SubscribeRequest, sink: PushSink) -> Result<Subscribed, DriverError> {
        if request.groups.is_empty() {
            return Ok(Subscribed::default());
        }
        let where_ = self.where_();
        let Some(session) = self.session.clone().filter(|_| self.connected()) else {
            return Err(DriverError::ConnectionLost(format!("{where_}: not connected")));
        };
        self.has_subscriptions = true;
        let gone = || self.event_loop.as_ref().is_none_or(|h| h.is_finished());
        let outcome =
            subscribe::establish(&session, &self.params, request, &sink, self.timeout(), &where_, &gone).await?;
        *self.session_sink() = Some(sink.clone());
        if gone() {
            // the session ended while the subscriptions were made: its task may have looked before the sink was set
            sink.lost("the session ended");
        }
        Ok(outcome)
    }

    async fn read(&mut self, block: &dyn Block) -> ReadResult {
        let Some(block) = block.as_any().downcast_ref::<OpcUaBlock>() else {
            return Err(DriverError::Other("opcua_client cannot read a non-OPC UA block".into()));
        };
        let where_ = self.where_();
        let Some(session) = self.session.clone().filter(|_| self.connected()) else {
            return Err(DriverError::ConnectionLost(format!("{where_}: not connected")));
        };
        let nodes: Vec<ReadValueId> = block
            .items
            .iter()
            .map(|i| ReadValueId {
                node_id: i.node.clone(),
                attribute_id: AttributeId::Value as u32,
                ..Default::default()
            })
            .collect();
        let res = tokio::time::timeout(self.timeout(), session.read(&nodes, TimestampsToReturn::Both, 0.0)).await;
        let values = match res {
            Err(_) => {
                return Err(DriverError::Comm(format!(
                    "{where_} {}: no reply within {} ms",
                    block.read_label(),
                    self.device.timeout_ms
                )))
            }
            Ok(Err(e)) => {
                debug!(device = %self.device.id, error = %e, "opcua_client.read_failed");
                let gone = self.event_loop.as_ref().is_none_or(|h| h.is_finished());
                return Err(if gone {
                    DriverError::ConnectionLost(format!("{where_}: {e}"))
                } else {
                    DriverError::Comm(format!("{where_} {}: {e}", block.read_label()))
                });
            }
            Ok(Ok(v)) => v,
        };
        if values.len() != block.items.len() {
            return Err(DriverError::Comm(format!(
                "{where_}: asked for {} nodes, got {} values",
                block.items.len(),
                values.len()
            )));
        }
        let mut out: HashMap<String, TagValue> = HashMap::new();
        for (item, dv) in block.items.iter().zip(&values) {
            for (name, reading) in &item.tags {
                out.insert(name.clone(), data_value_to_tag(dv, reading));
            }
        }
        let _ = Quality::Good;
        Ok(out)
    }

    /// The server's nodes by the Browse service (hierarchical references from the Objects folder, or from
    /// `request.parent`), with the DataType and ValueRank of each variable read once per level: read and
    /// list services only.
    async fn browse(&mut self, request: &BrowseRequest) -> Result<BrowseResult, DriverError> {
        let where_ = self.where_();
        let Some(session) = self.session.clone().filter(|_| self.connected()) else {
            return Err(DriverError::ConnectionLost(format!("{where_}: not connected")));
        };
        let per_call = self.timeout().max(Duration::from_secs(10));
        browse::browse_session(&session, request, per_call, &where_).await
    }

    async fn identity(&mut self) -> Map<String, Json> {
        Map::new()
    }
}
