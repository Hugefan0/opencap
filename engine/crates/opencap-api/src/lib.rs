//! Admin REST API: the same routes, auth and status codes as `src/opencap/api/server.py`.
//! Bind to localhost or the VPN only.
//!
//! - `GET /health`, `GET /metrics`: open (monitoring).
//! - `GET /channels`, `GET /devices/{id}`, `GET /devices/{id}/values`,
//!   `POST /devices/{id}/read-once`, `POST /reload`: `Authorization: Bearer <token>`.
//! - Tokens (`src/opencap/api/auth.py`, D-019, D-040): `api.token_env` is the legacy token
//!   "default" with role admin; `api.tokens` adds named tokens with role `viewer` (GET/HEAD
//!   only) or `admin` (also `POST`: reload, read-once). Secrets come from env vars.
//! - With no token at all the API refuses to start unless bound to a loopback address, and
//!   is read-only: every caller is the viewer "anonymous", and only requests addressed to a
//!   loopback host name are answered (DNS rebinding).
//! - Device ids contain `/` (`<channel>/<device>`), so the `/values` and `/read-once`
//!   suffixes are matched first, as in the Python routes.
//!
//! The engine implements [`EngineView`]; handlers never wait on PLC I/O except
//! `read-once`, which is the one route that is supposed to.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, HttpBody};
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use serde_json::{json, Value};

pub mod alarms_api;
pub mod config_api;
pub mod events;
pub mod live;
pub mod logger_api;
pub mod north_api;
pub mod opcua_api;
pub mod outbox_api;
pub mod setup;
mod ui;
#[cfg(feature = "writes")]
pub mod writes_api;
pub use events::{Refusal, RefusalLog};

#[derive(Debug)]
pub enum ReadOnceError {
    UnknownDevice,
    Failed(String),
}

/// What `POST /api/v1/devices/{id}/field-check` asks for.
#[derive(Debug, Clone)]
pub struct FieldCheckRequest {
    /// Read cycles to run and time, 1 to [`FIELD_CHECK_MAX_CYCLES`].
    pub cycles: u32,
    /// The text of an expected-values file (CSV, as `field-check --expect` takes it), if the caller has one.
    pub expect: Option<String>,
    /// Replace the channel, device and tag names in the report too (addresses and credentials are always replaced).
    pub redact_names: bool,
}

/// The most cycles a web request may ask for (the command line allows more): the request waits for the check.
pub const FIELD_CHECK_MAX_CYCLES: u32 = 100;

/// Why a field check gave no report (the route turns each into its status).
#[derive(Debug)]
pub enum FieldCheckFailure {
    /// 404: no such device in the project.
    UnknownDevice,
    /// 409: this engine does not offer the check.
    Unsupported(String),
    /// 422: the expected values do not parse.
    Invalid(String),
}

/// What a browse is asked about: a device of the project, or one the wizard has not saved yet.
#[derive(Debug, Clone)]
pub enum BrowseTarget {
    Device(String),
    Unsaved(Value),
}

/// Why a browse gave nothing (the route turns each into its status).
#[derive(Debug)]
pub enum BrowseFailure {
    /// 404: no such device in the project.
    UnknownDevice,
    /// 409: the driver has no browse service (the text says why).
    Unsupported(String),
    /// 422: the device config of an unsaved browse does not load.
    Invalid(String),
    /// 502: the device could not be reached or did not answer.
    Failed(String),
}

/// What `POST /api/v1/north/{agent}/outbox/<action>` asks of an outbox (SAF-16).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboxOp {
    /// Hold back forwarding; messages keep queueing.
    Pause,
    Resume,
    /// Delete the queue, if it holds exactly `expect` messages.
    Purge {
        expect: u64,
    },
}

impl OutboxOp {
    pub fn name(&self) -> &'static str {
        match self {
            OutboxOp::Pause => "pause",
            OutboxOp::Resume => "resume",
            OutboxOp::Purge { .. } => "purge",
        }
    }
}

/// What `POST /api/v1/streams/{id}/{pause,resume,test-publish}` asks of a running stream (RFC 0006).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamOp {
    /// Stop sending what the stream makes (it is dropped and counted) until a resume, a reload keeps the pause.
    Pause,
    Resume,
    /// One message, rendered by a dry run, through the stream's own connection.
    TestPublish {
        topic: String,
        /// A Kafka sink's record key.
        key: Option<String>,
        payload: Vec<u8>,
    },
    /// Delete the stream's dead letters (messages its sink could never send).
    ClearDead,
}

impl StreamOp {
    pub fn name(&self) -> &'static str {
        match self {
            StreamOp::Pause => "pause",
            StreamOp::Resume => "resume",
            StreamOp::TestPublish { .. } => "test_publish",
            StreamOp::ClearDead => "clear_dead",
        }
    }
}

/// Why the reset of a totalizer's total (`POST /api/v1/derived/{id}/reset-total`) did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DerivedFailure {
    /// 404: no such derived tag in the running configuration.
    NotFound,
    /// 409: the tag exists and is not a totalizer (only a totalizer has a total).
    NotATotalizer(String),
    /// 422: the new total is not a finite number.
    Invalid(String),
    /// 503: the audit log could not be written, nothing was done.
    Audit(String),
    /// 500: the total was changed, but the state file could not be written (the next periodic write tries again).
    Persist(String),
}

/// Why a stream action did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamFailure {
    /// 404: no such stream in the running configuration.
    NotFound,
    /// 409: it exists but cannot do this now (not running, or has no connection).
    Unavailable(String),
    /// 503: the audit record could not be written, so nothing was done.
    Audit(String),
    /// 422: the topic is one a broker refuses.
    Invalid(String),
}

/// Why an outbox action did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboxFailure {
    /// 404: no such agent (or it has no outbox).
    NotFound,
    /// 412: the queue holds another number of messages than `If-Match` said.
    Changed { current: u64 },
    /// 409: the outbox cannot do it now (its file is unavailable).
    Unavailable(String),
    /// 503: the audit record could not be written, so nothing was done.
    Audit(String),
    /// 500
    Failed(String),
}

/// What a certificate action does to the OPC UA server's trust list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CertAction {
    /// rejected -> trusted
    Trust,
    /// trusted -> rejected
    Reject,
    /// remove from either
    Delete,
}

/// Why a certificate action was not done.
#[derive(Debug)]
pub enum CertFailure {
    /// 404
    NotFound,
    /// 422
    BadThumbprint,
    /// 409: the server is not running, or its trust list is managed elsewhere (the text says why)
    Conflict(String),
    /// 500
    Failed(String),
}

#[async_trait]
pub trait EngineView: Send + Sync + 'static {
    fn health(&self) -> Value;
    fn channels_summary(&self) -> Value;
    /// None = unknown device (404).
    fn device_detail(&self, device_id: &str) -> Option<Value>;
    fn device_values(&self, device_id: &str) -> Option<Value>;
    /// The device's `_System.*` and `_Statistics.*` tags keyed by device-relative path
    /// (`values?include_system=true`, spec section 10). `None` = no system tags.
    fn device_system_values(&self, _device_id: &str) -> Option<Value> {
        None
    }
    /// The dtype of each tag `values` can return, by tag name (configured tags, and with
    /// `include_system` the system tags). `None` = unknown device.
    fn device_dtypes(&self, _device_id: &str, _include_system: bool) -> Option<serde_json::Map<String, Value>> {
        None
    }
    /// `GET /api/v1/drivers`: the catalogue entries of the drivers this engine can poll (name, transport,
    /// `supports_identity`, `supports_browse`, `params_schema`, `dtypes`, `address_examples`).
    fn drivers(&self) -> Vec<Value> {
        Vec::new()
    }
    /// The tags of `device` (a device object as `devices.json` has it) that its driver cannot plan:
    /// `(tag name, reason)`, what would be `bad_config` after a reload. Empty = all fine or unknown.
    fn check_device_tags(&self, _device: &Value) -> Vec<(String, String)> {
        Vec::new()
    }
    /// Why the driver of `device` (a device object as `devices.json` has it) refuses it, `None` when it accepts it or this
    /// build has no such driver. Device writes answer 422 with it (field `params`).
    fn check_device_config(&self, _device: &Value) -> Option<String> {
        None
    }
    /// `GET /api/v1/system/tags[?prefix=]`: `{"items": [{path, dtype, value, quality, source_ts}], "revision"}`.
    fn system_tags(&self, _prefix: &str) -> Value {
        serde_json::json!({"items": [], "revision": ""})
    }
    async fn read_once(&self, device_id: &str) -> Result<Value, ReadOnceError>;
    /// `GET /api/v1/derived/_state`: `{"running", "problems": [{id, message}], "tags": [{id, engine, evaluations, errors,
    /// last_error}]}` of the derived tags this engine runs.
    fn derived_state(&self) -> Value {
        json!({"running": false, "problems": [], "tags": []})
    }
    /// `POST /api/v1/derived/{id}/reset-total`: put the total of the totalizer `id` of the running configuration back to
    /// `value` (0 for a plain reset), write the state file at once and make the tag show it. `audit` is called with what is about
    /// to be done (`{id, previous, value}`) before it is done; its `Err` stops the action. The answer is
    /// `{id, previous, value, persists, saved}`.
    fn derived_reset_total(
        &self,
        _id: &str,
        _value: f64,
        _audit: &mut dyn FnMut(&Value) -> Result<(), String>,
    ) -> Result<Value, DerivedFailure> {
        Err(DerivedFailure::NotFound)
    }
    /// `GET /api/v1/logger/status`: `{"running", "reason"?, "destinations": [...], "groups": [...]}` of the data logger
    /// this engine runs (docs/spec/data-logger.md section 7).
    fn logger_status(&self) -> Value {
        json!({"running": false, "reason": "the data logger is not offered by this engine", "destinations": [],
               "groups": []})
    }
    /// `GET /api/v1/logger/backlog?destination=`: the firings still waiting in the outbox of one destination (at most
    /// `limit`), `None` when the running logger has no such destination.
    /// `GET /api/v1/streams/_status`: `{running, reason, streams: [{id, state, frames, messages, ...}]}`.
    fn streams_status(&self) -> Value {
        json!({"running": false, "reason": "this engine runs no streams", "streams": []})
    }

    /// `GET /api/v1/streams/{id}/metrics`: the numbers of one declared stream (state, counters, rate, lag, backlog,
    /// last error), `None` for an id the running configuration does not declare.
    fn stream_metrics(&self, _id: &str) -> Option<Value> {
        None
    }
    /// `GET /api/v1/streams/{id}/outbox`: the outbox of the stream's connection, how many dead letters the stream
    /// has, and the newest `limit` of them; `None` for an id the running configuration does not declare.
    fn stream_outbox(&self, _id: &str, _limit: usize) -> Option<Value> {
        None
    }
    /// `GET /api/v1/streams/{id}/dead`: the stream's dead letters, newest first.
    fn stream_dead(&self, _id: &str, _limit: usize) -> Option<Value> {
        None
    }

    fn logger_backlog(&self, _destination: &str, _limit: usize) -> Option<Value> {
        None
    }
    /// `GET /api/v1/outboxes`: the outbox of every durable agent (`SafStatus::to_json` each, plus `kind`) under `items`.
    fn outboxes(&self) -> Value {
        json!({"items": []})
    }
    /// `GET /api/v1/north/{agent}/outbox`: one agent's outbox, `None` when there is none.
    fn outbox(&self, _agent: &str) -> Option<Value> {
        None
    }
    /// `POST /api/v1/north/{agent}/outbox/{pause,resume,purge}`. `audit` is called with what is about to be done
    /// (`{agent, action, messages, ...}`) before it is done; its `Err` stops the action.
    fn outbox_control(
        &self,
        _agent: &str,
        _op: &OutboxOp,
        _audit: &mut dyn FnMut(&Value) -> Result<(), String>,
    ) -> Result<Value, OutboxFailure> {
        Err(OutboxFailure::NotFound)
    }
    /// `POST /api/v1/streams/{id}/{pause,resume,test-publish}`. `audit` is called with what is about to be done before
    /// it is done; its `Err` stops the action.
    fn stream_control(
        &self,
        _id: &str,
        _op: &StreamOp,
        _audit: &mut dyn FnMut(&Value) -> Result<(), String>,
    ) -> Result<Value, StreamFailure> {
        Err(StreamFailure::NotFound)
    }
    /// The node's running alarms (`/api/v1/alarms`); `Err` says why there are none.
    fn alarms(&self) -> Result<Arc<opencap_alarms::Service>, String> {
        Err("alarms are not offered by this engine".into())
    }
    /// The host of the active node while this node is a standby that copies the project (RFC 0003 §8): a change of the
    /// project is refused here (409) and made there. `None` on an active node and on a node without a pair.
    fn standby_peer(&self) -> Option<String> {
        None
    }
    /// `POST /api/v1/redundancy/switchover` (admin): hand the duty to the peer. `Err` says why not.
    async fn redundancy_switchover(&self, _who: &str) -> Result<Value, String> {
        Err("this node has no pair".into())
    }
    /// `GET /api/v1/redundancy`: this node's place in its pair (RFC 0003): the role, the epoch, the peer, the counters.
    fn redundancy(&self) -> Value {
        json!({"enabled": false, "role": "active"})
    }
    /// `GET /api/v1/opcua-server/status`: the OPC UA server's live numbers (`enabled`, `running`, `last_error`, sessions,
    /// subscriptions, monitored items with their limits, refusals, the limits and the security settings in force).
    fn opcua_server(&self) -> Value {
        json!({"enabled": false, "running": false, "last_error": null})
    }
    /// `GET /api/v1/{modbus,iec104,dnp3}-server/status`: the live numbers of one of the read-only socket servers. `name` is
    /// `modbus`, `iec104` or `dnp3`; `None` for a server this engine does not have. A server that is off answers with its
    /// settings and zeros, one that failed to start says why in `last_error`.
    fn north_server_status(&self, _name: &str) -> Option<Value> {
        None
    }
    /// `GET /api/v1/north-servers`: `{items: [{name, enabled, running, port, connections, ...}]}` for the OPC UA server and the
    /// three socket servers, in that order.
    fn north_servers(&self) -> Value {
        json!({"items": []})
    }
    /// `GET /api/v1/opcua-server/certificates`: `{pki_dir, own, trusted, rejected}`; `Err` says why there is no list
    /// (the server is off, or has no PKI folder).
    fn opcua_certificates(&self) -> Result<Value, String> {
        Err("this engine has no OPC UA server".into())
    }
    /// Trust, reject or delete one client certificate by its thumbprint; the answer is the certificate as listed.
    fn opcua_certificate_action(&self, _thumbprint: &str, _action: CertAction) -> Result<Value, CertFailure> {
        Err(CertFailure::Conflict("this engine has no OPC UA server".into()))
    }
    /// Err = the new config was rejected; the old one is kept.
    async fn reload(&self) -> Result<Value, String>;
    /// A reload asked for through the API: `who` is the token name and `via` `api` or `ui`, for the
    /// `config_reloaded` line. Engines that do not log them can leave the default.
    async fn reload_by(&self, _who: &str, _via: &str) -> Result<Value, String> {
        self.reload().await
    }
    /// Prometheus text exposition.
    fn metrics(&self) -> String;
    /// `/health/ready` (D-075): `{"ready", "waiting": [device ids], "reason"?}`.
    fn readiness(&self) -> Value;
    /// `/api/v1/about`: build facts only, open.
    fn about(&self) -> Value;
    /// `/api/v1/support`: the support summary (viewer), as `opencap-engine info`.
    fn support(&self) -> Value;
    /// `GET /api/v1/project/pending` and `status.config`: does the config on disk differ from the
    /// running one? `{"available", "pending_reload", "revision"}`.
    fn config_status(&self) -> Value {
        json!({"available": false, "pending_reload": false})
    }
    /// The device's change counter, `None` while it is not polled (unknown, its channel disabled
    /// or not selected). The live feed (`/api/v1/ws`) diffs a device when this moves.
    fn live_version(&self, _device_id: &str) -> Option<u64> {
        None
    }
    /// `GET /api/v1/project/validate`: the `check` report of the config on disk. `None` = not offered.
    fn validate(&self, _site: Option<&str>, _verbose: bool) -> Option<Value> {
        None
    }
    /// `POST /api/v1/devices/test`: connect with a device config that is not in the project and read
    /// it once (never writes). `Err` carries the message of a refusal (400/422).
    async fn test_device(&self, _device: Value) -> Result<Value, String> {
        Err("testing a device is not offered by this engine".into())
    }
    /// `POST /api/v1/devices/{id}/field-check`: the first-contact check of `opencap-engine field-check` (config, connect,
    /// identity, read cycles, expected values, reconnect, browse), run against the device and answered as its JSON report
    /// `{"report": {..}, "markdown": "..", "log": [..]}`. Reads only.
    async fn field_check(&self, _device_id: &str, _request: FieldCheckRequest) -> Result<Value, FieldCheckFailure> {
        Err(FieldCheckFailure::Unsupported("the field check is not offered by this engine".into()))
    }
    /// `GET|POST /api/v1/devices/{id}/browse` and `POST /api/v1/devices/browse`: list the device's address space
    /// over its connection (one attempt to connect when it is not open). Read and list services only.
    async fn browse_device(
        &self,
        _target: BrowseTarget,
        _request: opencap_core::driver::BrowseRequest,
    ) -> Result<opencap_core::driver::BrowseResult, BrowseFailure> {
        Err(BrowseFailure::Failed("browsing a device is not offered by this engine".into()))
    }
    /// `GET /api/v1/events` (G6): the engine's recent log lines, newest first.
    fn events(&self, _query: &opencap_core::eventlog::EventQuery) -> Value {
        json!({"items": [], "next_before": null})
    }
    /// `GET /api/v1/devices/{id}/plan`: the block plan of the running config; `None` = not polled.
    fn device_plan(&self, _device_id: &str) -> Option<Value> {
        None
    }
    /// `GET /api/v1/devices/{id}/dynamic-tags` (TAG-13, D-650): the dynamic tags OPC UA clients hold on the device now,
    /// `{"enabled", "max", "idle_s", "count", "items": [...]}`; `None` = the device has the feature off (or is not polled).
    fn device_dynamic_tags(&self, _device_id: &str) -> Option<Value> {
        None
    }
    /// `GET /api/v1/devices/{id}/identity`: `{"connected", "identity"}` over the device's
    /// open connection (never opens one). `Err(UnknownDevice)` = not polled.
    async fn device_identity(&self, _device_id: &str) -> Result<Value, ReadOnceError> {
        Err(ReadOnceError::UnknownDevice)
    }
}

pub const METRICS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// A loopback bind address (Python `server._is_loopback`): `localhost` or any loopback IP,
/// all of 127.0.0.0/8 included.
pub fn is_loopback(host: &str) -> bool {
    host == "localhost" || host.parse::<IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false)
}

/// The `Host` names open mode answers (Python `auth.LOOPBACK_HOSTS`): exactly these, so the
/// check is the same in both engines (the bind check above is wider, as in Python).
pub const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "localhost", "::1"];

/// Python `create_app()`'s start-up rule.
pub fn check_bind(bind: &str, auth: &Auth, token_env: &str) -> Result<(), String> {
    if auth.is_open() && !is_loopback(bind) {
        return Err(format!("API bound to {bind} without a token: set {token_env} or bind to 127.0.0.1"));
    }
    Ok(())
}

/// Read the token from the env var (empty = unset, as Python's `os.environ.get(...) or None`).
pub fn token_from_env(token_env: &str) -> Option<String> {
    std::env::var(token_env).ok().filter(|t| !t.is_empty())
}

/// What a token may do (Python `Role`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Safe methods only (GET/HEAD).
    Viewer,
    /// Safe methods, plus the value-write routes on tags whose grant lists the role (RFC 0002; no such
    /// route exists in a build without the `writes` feature, so today it reads like a viewer).
    Operator,
    /// Also reload, read-once and configuration changes.
    Admin,
}

/// One entry of `api.tokens`: the secret is read from the env var `token_env`.
#[derive(Debug, Clone)]
pub struct TokenSpec {
    pub name: String,
    pub role: Role,
    pub token_env: String,
}

/// The legacy `api.token_env` token's name.
pub const LEGACY_NAME: &str = "default";
const OPEN_READ_ONLY: &str = "no API token is configured, so the API is read-only: \
                              set api.tokens (or api.token_env) in poller.yaml to make changes";

/// Who is calling (Python `Principal`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub name: String,
    pub role: Role,
}

/// The role as the API names it (`whoami`, the audit line's `role`, the refusal text).
pub fn role_name(role: Role) -> &'static str {
    match role {
        Role::Viewer => "viewer",
        Role::Operator => "operator",
        Role::Admin => "admin",
    }
}

/// One token: its secret, its name and its role.
type TokenEntry = (Vec<u8>, String, Role);

/// The API's tokens (Python `Auth`): built once at start-up from the env.
#[derive(Debug, Clone, Default)]
pub struct Auth {
    /// Shared between clones: the first-login setup adds the admin token while the server runs.
    tokens: Arc<std::sync::RwLock<Vec<TokenEntry>>>,
}

impl Auth {
    /// `legacy` is the `api.token_env` secret (if set). A listed token whose env var is unset,
    /// or two tokens with the same secret, stop the start (same messages as Python).
    pub fn new(
        legacy: Option<String>,
        specs: &[TokenSpec],
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let mut tokens = Vec::new();
        if let Some(secret) = legacy.filter(|t| !t.is_empty()) {
            tokens.push((secret.into_bytes(), LEGACY_NAME.to_string(), Role::Admin));
        }
        for (i, spec) in specs.iter().enumerate() {
            let Some(secret) = env(&spec.token_env).filter(|t| !t.is_empty()) else {
                return Err(format!("api.tokens[{i}] {}: env var {} is not set", py_repr(&spec.name), spec.token_env));
            };
            tokens.push((secret.into_bytes(), spec.name.clone(), spec.role));
        }
        // a principal is its token name (the audit's "who", the two-person rule's identity): one name, one token
        let mut names: Vec<&str> = tokens.iter().map(|t| t.1.as_str()).collect();
        names.sort_unstable();
        if let Some(w) = names.windows(2).find(|w| w[0] == w[1]) {
            return Err(format!("api tokens: two tokens are named {}; each needs its own name", py_repr(w[0])));
        }
        let mut secrets: Vec<&[u8]> = tokens.iter().map(|t| t.0.as_slice()).collect();
        secrets.sort();
        if secrets.windows(2).any(|w| w[0] == w[1]) {
            return Err("api tokens: two tokens have the same secret; give each its own".into());
        }
        Ok(Self { tokens: Arc::new(std::sync::RwLock::new(tokens)) })
    }

    /// One admin token (tests, tools).
    pub fn single(token: &str) -> Self {
        let t = vec![(token.as_bytes().to_vec(), LEGACY_NAME.to_string(), Role::Admin)];
        Self { tokens: Arc::new(std::sync::RwLock::new(t)) }
    }

    /// First-login setup: the admin token `default`, only while no token exists (`false` = one exists already).
    pub fn set_first_admin(&self, secret: &str) -> bool {
        let mut t = self.tokens.write().unwrap_or_else(|e| e.into_inner());
        if !t.is_empty() {
            return false;
        }
        t.push((secret.as_bytes().to_vec(), LEGACY_NAME.to_string(), Role::Admin));
        true
    }

    /// How many tokens are configured (the legacy one included).
    pub fn token_count(&self) -> usize {
        self.tokens.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// No token configured: read-only, loopback only.
    pub fn is_open(&self) -> bool {
        self.tokens.read().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// The token's name and role. Compares against every token (constant time).
    fn check_token(&self, given: &str) -> Option<(String, Role)> {
        let mut found = None;
        let tokens = self.tokens.read().unwrap_or_else(|e| e.into_inner());
        for (secret, name, role) in tokens.iter() {
            if ct_eq(given.as_bytes(), secret) && found.is_none() {
                found = Some((name.clone(), *role));
            }
        }
        found
    }

    /// Authorize a request (Python `Auth.principal`): Err is the 401/403 response and whom the
    /// log names for it.
    #[allow(clippy::result_large_err)] // the Err is the response itself, built once per request
    pub fn principal(&self, method: &Method, headers: &HeaderMap) -> Result<Principal, Refused> {
        self.principal_for(method, "", headers)
    }

    /// [`Auth::principal`] for a request to `path`: in a build with the `writes` feature an `operator` may also POST to
    /// the write routes (the pipeline decides what it may write). Every other POST is admin only.
    #[allow(clippy::result_large_err)]
    pub fn principal_for(&self, method: &Method, path: &str, headers: &HeaderMap) -> Result<Principal, Refused> {
        let safe = matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
        if self.is_open() {
            let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
            if !LOOPBACK_HOSTS.contains(&host_name(host).as_str()) {
                return Err(Refused::new(
                    detail(
                        StatusCode::FORBIDDEN,
                        "no API token is configured: only requests to localhost are answered",
                    ),
                    Some("anonymous"),
                ));
            }
            if !safe {
                return Err(Refused::new(detail(StatusCode::FORBIDDEN, OPEN_READ_ONLY), Some("anonymous")));
            }
            return Ok(Principal { name: "anonymous".into(), role: Role::Viewer });
        }
        let value = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("");
        let (scheme, given) = value.split_once(' ').unwrap_or((value, ""));
        let given = given.trim();
        let found =
            if scheme.eq_ignore_ascii_case("bearer") && !given.is_empty() { self.check_token(given) } else { None };
        let Some((name, role)) = found else {
            let mut resp = detail(StatusCode::UNAUTHORIZED, "missing or bad bearer token");
            resp.headers_mut().insert(header::WWW_AUTHENTICATE, header::HeaderValue::from_static("Bearer"));
            return Err(Refused::new(resp, None));
        };
        #[cfg(feature = "writes")]
        let writes_route = role == Role::Operator && writes_api::is_write_path(path);
        #[cfg(not(feature = "writes"))]
        let writes_route = false;
        let ack_route = role == Role::Operator && alarms_api::is_ack_path(method, path);
        if !safe && role != Role::Admin && !writes_route && !ack_route {
            return Err(Refused::new(
                detail(
                    StatusCode::FORBIDDEN,
                    format!("token {} has role {}: read-only", py_repr(&name), role_name(role)),
                ),
                Some(&name),
            ));
        }
        Ok(Principal { name, role })
    }
}

/// A refused request: the response, and the token name the log gives for it (`None` = unknown).
pub struct Refused {
    pub response: Response,
    pub who: Option<String>,
}

impl Refused {
    fn new(response: Response, who: Option<&str>) -> Self {
        Self { response, who: who.map(str::to_string) }
    }
}

/// The name part of a Host header: `[::1]:8080` -> `::1`, `localhost:8080` -> `localhost`.
pub fn host_name(host: &str) -> String {
    let host = host.trim().to_ascii_lowercase();
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("").to_string();
    }
    if host.matches(':').count() == 1 {
        host.rsplit_once(':').map(|(h, _)| h.to_string()).unwrap_or(host)
    } else {
        host
    }
}

struct AppState {
    view: Arc<dyn EngineView>,
    /// The body cap of the import routes.
    import_max: usize,
    auth: Auth,
    refusals: RefusalLog,
    config: Option<Arc<opencap_core::config::reader::ConfigReader>>,
    /// One first-login setup at a time.
    setup_lock: tokio::sync::Mutex<()>,
    live: Arc<live::LiveHub>,
    cors_origins: Vec<String>,
    /// The write pipeline (RFC 0002, `writes` feature); `None` when the engine gave none.
    #[cfg(feature = "writes")]
    writes: Option<Arc<opencap_core::writes::service::WriteService>>,
    /// `device id -> (when, answer)` of connected identity answers: asking can cost a request
    /// on the wire, so it is asked at most once per [`IDENTITY_TTL`] (Python `IDENTITY_TTL_S`).
    identity_cache: std::sync::Mutex<HashMap<String, (std::time::Instant, Value)>>,
}

/// How long a connected identity answer is served from the cache.
pub const IDENTITY_TTL: Duration = Duration::from_secs(300);

type St = State<Arc<AppState>>;

fn detail(code: StatusCode, text: impl Into<String>) -> Response {
    (code, Json(json!({ "detail": text.into() }))).into_response()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Paths answered without a token (Python `guard.OPEN_PATHS` / `OPEN_PREFIXES`): the health
/// and metrics routes, `/api/v1/about`, `/api/v1/auth-info` and the UI bundle.
const OPEN_PATHS: [&str; 9] = [
    "/health",
    "/health/ready",
    "/health/live",
    "/metrics",
    "/api/v1/auth-info",
    "/api/v1/about",
    "/api/v1/setup",
    "/",
    "/ui",
];
const OPEN_PREFIX: &str = "/ui/";
/// Request body cap (Python `guard.MAX_BODY`).
pub const MAX_BODY: usize = 1024 * 1024;
/// The cap of the project import routes (`api.max_import_bytes` overrides it): a KEPServerEX export of a plant is
/// several MiB. Only an authenticated admin gets this far, and the body is held in memory up to the cap.
pub const DEFAULT_IMPORT_MAX: usize = 64 * 1024 * 1024;

/// Is this one of the import routes (`POST /api/v1/project/import[/...]`)?
fn is_import_route(method: &Method, path: &str) -> bool {
    *method == Method::POST && (path == "/api/v1/project/import" || path.starts_with("/api/v1/project/import/"))
}
/// How much of a refused body is still read and dropped so the client gets the 413 (see
/// [`drain`]); a body declared larger is refused without reading it.
pub const DRAIN_MAX: u64 = 8 * 1024 * 1024;
/// How long a refused body is drained at most.
pub const DRAIN_TIME: Duration = Duration::from_secs(5);

pub fn is_open_path(path: &str) -> bool {
    OPEN_PATHS.contains(&path) || path.starts_with(OPEN_PREFIX)
}

/// Python `ApiGuard`: authenticate from the headers before a single body byte is read, then
/// cap the body: a `Content-Length` over the cap, or a chunked body passing it, gets 413 and
/// the rest is drained, never kept (see [`drain`]). The open paths and `OPTIONS` (no token)
/// take no body at all: any body is refused at once, unread. Runs in front of every route and
/// the fallback.
async fn guard(State(st): St, req: Request, next: Next) -> Response {
    let (parts, mut body) = req.into_parts();
    if parts.uri.path() == live::PATH {
        // the handler authenticates: a browser cannot set Authorization on a WebSocket, so the
        // token may come as a subprotocol (checked there, before the upgrade)
        return next.run(Request::from_parts(parts, Body::empty())).await;
    }
    let client = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map_or_else(|| events::UNKNOWN.to_string(), |c| c.0.ip().to_string());
    let via =
        if parts.headers.get("x-opencap-client").and_then(|v| v.to_str().ok()) == Some("ui") { "ui" } else { "api" };
    let refuse = |status: StatusCode, who: Option<&str>| {
        st.refusals.refused(parts.method.as_str(), parts.uri.path(), status.as_u16(), who, &client, via);
    };
    let declared = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    // the first-login setup (no token yet): the one open route that takes a small JSON body
    if parts.uri.path() == setup::PATH && parts.method == Method::POST && st.auth.is_open() {
        if let Err(resp) = setup::check_headers(&parts.headers) {
            refuse(resp.status(), None);
            return resp;
        }
        if declared.is_some_and(|n| n > setup::MAX_BODY as u64) {
            refuse(StatusCode::PAYLOAD_TOO_LARGE, None);
            return closing(detail(StatusCode::PAYLOAD_TOO_LARGE, "the setup request is larger than 16 KiB"));
        }
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(frame) = body.frame().await {
            let Ok(frame) = frame else {
                return detail(StatusCode::BAD_REQUEST, "could not read the request body");
            };
            if let Ok(data) = frame.into_data() {
                if bytes.len() + data.len() > setup::MAX_BODY {
                    refuse(StatusCode::PAYLOAD_TOO_LARGE, None);
                    return closing(detail(StatusCode::PAYLOAD_TOO_LARGE, "the setup request is larger than 16 KiB"));
                }
                bytes.extend_from_slice(&data);
            }
        }
        let mut parts = parts;
        parts.extensions.insert(Caller { who: "setup".into(), via });
        return next.run(Request::from_parts(parts, Body::from(bytes))).await;
    }
    let is_setup_post = parts.uri.path() == setup::PATH && parts.method == Method::POST;
    if (is_open_path(parts.uri.path()) && !is_setup_post) || parts.method == Method::OPTIONS {
        // no token here, so no body is read either: an anonymous caller cannot make the
        // server buffer or drain anything
        let has_body = declared.is_some_and(|n| n > 0)
            || parts.headers.contains_key(header::TRANSFER_ENCODING)
            || (!body.is_end_stream() && body.size_hint().exact() != Some(0));
        if has_body {
            refuse(StatusCode::PAYLOAD_TOO_LARGE, None);
            return closing(detail(StatusCode::PAYLOAD_TOO_LARGE, "this request takes no body"));
        }
        return next.run(Request::from_parts(parts, Body::empty())).await;
    }
    let principal = match st.auth.principal_for(&parts.method, parts.uri.path(), &parts.headers) {
        Ok(p) => p,
        Err(refused) => {
            refuse(refused.response.status(), refused.who.as_deref());
            return refused.response;
        }
    };
    let who = Some(principal.name.as_str());
    // a standby copies the project of the active node: an edit here would be overwritten, so it is refused
    if is_project_edit(&parts.method, parts.uri.path()) {
        if let Some(peer) = st.view.standby_peer() {
            refuse(StatusCode::CONFLICT, who);
            if declared.is_some_and(|n| n <= DRAIN_MAX) {
                drain(body).await;
            }
            return closing(detail(
                StatusCode::CONFLICT,
                format!("this node is a standby and copies the project of the active node: change it on the active node ({peer})"),
            ));
        }
    }
    // the import routes may carry a plant's export; an import is an admin's POST, so the token was checked above
    let limit = if is_import_route(&parts.method, parts.uri.path()) && principal.role == Role::Admin {
        st.import_max
    } else {
        MAX_BODY
    };
    if let Some(declared) = declared.filter(|n| *n > limit as u64) {
        refuse(StatusCode::PAYLOAD_TOO_LARGE, who);
        if declared <= DRAIN_MAX {
            drain(body).await;
        }
        return too_large(limit);
    }
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            return detail(StatusCode::BAD_REQUEST, "could not read the request body");
        };
        if let Ok(data) = frame.into_data() {
            if bytes.len() + data.len() > limit {
                refuse(StatusCode::PAYLOAD_TOO_LARGE, who);
                drain(body).await;
                return too_large(limit);
            }
            bytes.extend_from_slice(&data);
        }
    }
    let mut parts = parts;
    parts.extensions.insert(Caller { who: principal.name.clone(), via });
    #[cfg(feature = "writes")]
    parts.extensions.insert(writes_api::ClientAddr(client.clone()));
    parts.extensions.insert(principal);
    next.run(Request::from_parts(parts, Body::from(bytes))).await
}

/// Does this request change the project (`project.json`, which a standby copies from the active node)? Per-node controls
/// (an outbox, a paused stream, a test message, a browse) are not edits.
fn is_project_edit(method: &Method, path: &str) -> bool {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return false;
    }
    let under = |prefix: &str| path == prefix || path.strip_prefix(prefix).is_some_and(|r| r.starts_with('/'));
    if under("/api/v1/channels")
        || under("/api/v1/project/import")
        || under("/api/v1/alarms/definitions")
        || under("/api/v1/logger/groups")
    {
        return true;
    }
    if under("/api/v1/derived") {
        // a preview and the reset of a total (an action on this node's own state file) are not edits of the project
        return !(path.ends_with("/_preview") || path.ends_with("/reset-total"));
    }
    if under("/api/v1/streams") {
        return !(path.ends_with("/pause")
            || path.ends_with("/resume")
            || path.ends_with("/test-publish")
            || path.ends_with("/_preview")
            || path.ends_with("/dead"));
    }
    // a device's own routes: a change of its config; its reads, its tests and its browse are not
    under("/api/v1/devices") && matches!(*method, Method::PUT | Method::PATCH | Method::DELETE)
}

/// Who made the request, for the handlers' log lines (`config_reloaded` carries it).
#[derive(Debug, Clone)]
pub struct Caller {
    pub who: String,
    pub via: &'static str,
}

/// 413 for a body over the cap, closing the connection. The message names the cap that applied.
fn too_large(limit: usize) -> Response {
    let hint = if limit == MAX_BODY {
        ""
    } else {
        " (set api.max_import_bytes in node.yaml to change the limit of the import routes)"
    };
    closing(detail(StatusCode::PAYLOAD_TOO_LARGE, format!("request body larger than {limit} bytes{hint}")))
}

/// `Connection: close`: the request's unread body cannot be skipped, so the connection ends.
fn closing(mut resp: Response) -> Response {
    resp.headers_mut().insert(header::CONNECTION, header::HeaderValue::from_static("close"));
    resp
}

/// Read and drop the rest of a refused body, up to `DRAIN_MAX` bytes or `DRAIN_TIME`. A server
/// that closes a socket with unread request bytes makes the kernel send a reset, and the
/// client then sees "connection reset" instead of the 413 (nginx: lingering close). Nothing
/// is kept, and only an authenticated caller gets this far.
async fn drain(mut body: Body) {
    let mut seen: u64 = 0;
    let _ = tokio::time::timeout(DRAIN_TIME, async {
        while let Some(Ok(frame)) = body.frame().await {
            if let Ok(data) = frame.into_data() {
                seen += data.len() as u64;
                if seen > DRAIN_MAX {
                    break;
                }
            }
        }
    })
    .await;
}

fn unknown(device_id: &str) -> Response {
    detail(StatusCode::NOT_FOUND, format!("unknown device {}", py_repr(device_id)))
}

/// Python `repr(str)` for the 404 text (`unknown device 'X'`).
fn py_repr(s: &str) -> String {
    if s.contains('\'') && !s.contains('"') {
        format!("\"{s}\"")
    } else {
        format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

async fn health(State(st): St) -> Response {
    Json(st.view.health()).into_response()
}

/// Open: 200 while the process serves requests (a liveness probe).
async fn health_live() -> Response {
    Json(serde_json::json!({"status": "live"})).into_response()
}

/// Open: 200 once the config is loaded, the north side is started and every enabled device has
/// finished one cycle (or is demoted); 503 with the devices still waiting. Sticky (D-075).
async fn health_ready(State(st): St) -> Response {
    let state = st.view.readiness();
    let code = if state["ready"] == true { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    (code, Json(state)).into_response()
}

async fn about(State(st): St) -> Response {
    Json(st.view.about()).into_response()
}

/// `POST /api/v1/redundancy/switchover` (admin, as every POST): hand the duty to the peer.
async fn redundancy_switchover(State(st): St, caller: Option<axum::Extension<Caller>>) -> Response {
    let who = caller.map_or_else(|| UNKNOWN_WHO.to_string(), |axum::Extension(c)| c.who);
    tracing::info!(who = %who, "pair.switchover_asked");
    match st.view.redundancy_switchover(&who).await {
        Ok(v) => Json(v).into_response(),
        Err(why) => detail(StatusCode::CONFLICT, why),
    }
}

/// `GET /api/v1/redundancy` (viewer): this node's place in its pair.
async fn redundancy_status(State(st): St) -> Response {
    Json(st.view.redundancy()).into_response()
}

async fn support(State(st): St) -> Response {
    Json(st.view.support()).into_response()
}

async fn metrics(State(st): St) -> Response {
    ([(header::CONTENT_TYPE, METRICS_CONTENT_TYPE)], st.view.metrics()).into_response()
}

async fn channels(State(st): St) -> Response {
    Json(st.view.channels_summary()).into_response()
}

async fn system_tags(State(st): St, Query(q): Query<HashMap<String, String>>) -> Response {
    Json(st.view.system_tags(q.get("prefix").map(String::as_str).unwrap_or(""))).into_response()
}

/// The configuration API's own `/api/v1` routes (the legacy ones above keep their paths).
async fn v1_auth_info(State(st): St) -> Response {
    Json(json!({"open": st.auth.is_open()})).into_response()
}

async fn v1_whoami(State(st): St, principal: Option<axum::Extension<Principal>>) -> Response {
    let (name, role) = principal.map_or(("unknown".to_string(), Role::Viewer), |p| (p.0.name, p.0.role));
    // writable: the configuration API has a directory (v1 files or a project v2) and the caller is an admin
    let (writable, reason) = match (&st.config, role) {
        (None, _) => (false, Some("the API runs without a config directory")),
        (Some(_), Role::Viewer | Role::Operator) => (
            false,
            Some(if st.auth.is_open() {
                "no API token is configured, so the API is read-only: set api.tokens (or api.token_env) in poller.yaml to make changes"
            } else if role == Role::Operator {
                "this token has the operator role: configuration changes need the admin role"
            } else {
                "this token has the viewer role: configuration changes need the admin role"
            }),
        ),
        (Some(_), Role::Admin) => (true, None),
    };
    // streams (RFC 0006) are the one part of a project v2 the API may change: admin, with a config directory
    let streams_writable = st.config.is_some() && role == Role::Admin;
    // the KEPServerEX import works on a v1 config and, as a merge, on a project v2 (D-412): admin, with a config directory
    let import_writable = st.config.is_some() && role == Role::Admin;
    let mut body = json!({
        "name": name,
        "role": role_name(role),
        "open": st.auth.is_open(),
        "config_writable": writable,
        "streams_writable": streams_writable,
        "import_writable": import_writable,
    });
    if let Some(r) = reason {
        body["config_writable_reason"] = json!(r);
    }
    body["writes"] = writes_capability(&st, role);
    Json(body).into_response()
}

/// What the caller can do with PLC writes (RFC 0002), so a client shows or hides write controls without guessing:
/// `built` (the build has the `writes` feature), `enabled` (the node's `writes.enabled`), `kill_switch`, the node's
/// `interfaces`, `can_write` (the token's role may request and confirm writes: operator or admin, and writes are built,
/// enabled and not killed) and `can_maintain` (admin: may open a maintenance window). A tag still needs its own grant:
/// ask the pipeline, not this object, whether one value may be written.
fn writes_capability(st: &AppState, role: Role) -> Value {
    #[cfg(feature = "writes")]
    if let Some(svc) = &st.writes {
        let s = svc.status();
        let on = s["enabled"] == true && s["kill_switch"] == false;
        return json!({"built": true, "enabled": s["enabled"], "kill_switch": s["kill_switch"], "interfaces": s["interfaces"],
                      "can_write": on && matches!(role, Role::Operator | Role::Admin),
                      "can_maintain": on && role == Role::Admin});
    }
    let _ = (st, role);
    json!({"built": cfg!(feature = "writes"), "enabled": false, "kill_switch": false, "interfaces": [], "can_write": false, "can_maintain": false})
}

async fn v1_status(State(st): St) -> Response {
    Json(json!({"health": st.view.health(), "channels": st.view.channels_summary(), "config": st.view.config_status()}))
        .into_response()
}

/// `GET /api/v1/drivers` (viewer): name, transport and abilities of every driver this engine can poll.
async fn v1_drivers(State(st): St) -> Response {
    let rows: Vec<Value> = st
        .view
        .drivers()
        .iter()
        .map(|e| {
            json!({"name": e["name"], "transport": e["transport"],
                        "supports_identity": e["supports_identity"], "supports_browse": e["supports_browse"]})
        })
        .collect();
    Json(json!({"drivers": rows})).into_response()
}

/// `GET /api/v1/drivers/{name}` (viewer): one entry with the JSON Schema of its `params`.
async fn v1_driver(State(st): St, Path(name): Path<String>) -> Response {
    match st.view.drivers().into_iter().find(|e| e["name"] == name.as_str()) {
        Some(e) => Json(e).into_response(),
        None => detail(StatusCode::NOT_FOUND, format!("unknown driver {name:?}")),
    }
}

/// `GET /api/v1/project/schema` (viewer): the JSON Schemas of the documents a client edits, from the frozen
/// `schema/*.json`: `channel`, `device`, `tag`, `publish`.
async fn v1_project_schema() -> Response {
    static SCHEMAS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    Json(SCHEMAS.get_or_init(project_schemas).clone()).into_response()
}

fn project_schemas() -> Value {
    let project: Value =
        serde_json::from_str(include_str!("../../../../schema/project.schema.json")).expect("project schema");
    // one self-contained schema per name: the definition with the document's `$defs` beside it, so `$ref`s resolve
    let one = |doc: &Value, def: &str| {
        let mut s = doc["$defs"][def].clone();
        if let (Some(o), Some(defs)) = (s.as_object_mut(), doc.get("$defs")) {
            o.insert("$defs".into(), defs.clone());
        }
        s
    };
    json!({
        "channel": one(&project, "Channel"),
        "device": one(&project, "Device"),
        "tag": one(&project, "Tag"),
        "publish": one(&project, "PublishCfg"),
    })
}

/// `GET /api/v1/events?since=&severity=&source=&limit=&before=` (G6, viewer).
async fn v1_events(State(st): St, Query(q): Query<HashMap<String, String>>) -> Response {
    use opencap_core::eventlog::{rank, EventQuery};
    let bad = |name: &str| detail(StatusCode::UNPROCESSABLE_ENTITY, format!("bad {name}"));
    let num = |name: &str| q.get(name).map(|v| v.parse::<u64>());
    let (limit, before) = (num("limit"), num("before"));
    if limit.as_ref().is_some_and(Result::is_err) {
        return bad("limit");
    }
    if before.as_ref().is_some_and(Result::is_err) {
        return bad("before");
    }
    let (limit, before) = (limit.and_then(Result::ok), before.and_then(Result::ok));
    if q.get("severity").is_some_and(|s| rank(s).is_none()) {
        return bad("severity");
    }
    if q.get("since").is_some_and(|s| chrono::DateTime::parse_from_rfc3339(s).is_err()) {
        return bad("since");
    }
    let query = EventQuery {
        // normalised to the log's own format so the text comparison holds
        since: q
            .get("since")
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&chrono::Utc).format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()),
        severity: q.get("severity").cloned(),
        source: q.get("source").filter(|s| !s.is_empty()).cloned(),
        limit: limit.map(|l| l as usize),
        before,
    };
    Json(st.view.events(&query)).into_response()
}

/// `GET /api/v1/project/validate?site=&verbose=` (viewer): `opencap check` as JSON.
async fn v1_validate(State(st): St, Query(q): Query<HashMap<String, String>>) -> Response {
    let verbose = matches!(q.get("verbose").map(String::as_str), Some("true" | "1"));
    let site = q.get("site").filter(|s| !s.is_empty()).map(String::as_str);
    match st.view.validate(site, verbose) {
        Some(report) => Json(report).into_response(),
        None => config_api::not_yet(),
    }
}

/// `POST /api/v1/devices/test` (admin): a device config in the body, read once, nothing stored.
async fn v1_device_test(State(st): St, caller: Option<axum::Extension<Caller>>, body: axum::body::Bytes) -> Response {
    let device: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return detail(StatusCode::UNPROCESSABLE_ENTITY, format!("invalid JSON: {e}")),
    };
    let who = caller.map_or_else(|| UNKNOWN_WHO.to_string(), |axum::Extension(c)| c.who);
    tracing::info!(who = %who, "device.test_requested");
    match st.view.test_device(device).await {
        Ok(report) => Json(report).into_response(),
        Err(message) => detail(StatusCode::UNPROCESSABLE_ENTITY, message),
    }
}

/// The numbers of a browse request, from the query (GET) or the body (POST).
fn browse_request(get: impl Fn(&str) -> Option<Value>) -> Result<opencap_core::driver::BrowseRequest, String> {
    use opencap_core::driver::{BrowseRequest, BROWSE_LIMIT, BROWSE_MAX_DEPTH};
    let number = |key: &str, default: u64, max: u64| -> Result<u64, String> {
        match get(key) {
            None | Some(Value::Null) => Ok(default),
            Some(Value::Number(n)) if n.as_u64().is_some_and(|v| (1..=max).contains(&v)) => {
                Ok(n.as_u64().unwrap_or(default))
            }
            Some(Value::String(t)) if t.parse::<u64>().is_ok_and(|v| (1..=max).contains(&v)) => {
                Ok(t.parse().unwrap_or(default))
            }
            Some(_) => Err(format!("{key} must be a whole number from 1 to {max}")),
        }
    };
    let parent = match get("parent") {
        None | Some(Value::Null) => None,
        Some(Value::String(t)) if t.is_empty() => None,
        Some(Value::String(t)) => Some(t),
        Some(_) => return Err("parent must be a node id (text)".into()),
    };
    Ok(BrowseRequest {
        parent,
        depth: number("depth", 1, u64::from(BROWSE_MAX_DEPTH))? as u32,
        limit: number("limit", BROWSE_LIMIT as u64, 20_000)? as usize,
    })
}

/// Adds `present`/`tag` to the tag nodes whose address a tag of the device already reads.
fn mark_present(st: &AppState, device_id: &str, nodes: &mut [Value]) {
    let Some(config) = st.config.as_ref() else { return };
    let Ok(dev) = config.get_device(device_id) else { return };
    let by_address: HashMap<&str, &str> = dev["device"]["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| Some((t["address"].as_str()?, t["name"].as_str()?)))
        .collect();
    for n in nodes {
        let existing = n["address"].as_str().and_then(|a| by_address.get(a)).copied();
        if let (Some(name), Value::Object(o)) = (existing, n) {
            o.insert("present".into(), json!(true));
            o.insert("tag".into(), json!(name));
        }
    }
}

async fn run_browse(
    st: &AppState,
    principal: Option<axum::Extension<Principal>>,
    caller: Option<axum::Extension<Caller>>,
    target: BrowseTarget,
    request: opencap_core::driver::BrowseRequest,
) -> Response {
    if !principal.as_ref().is_some_and(|p| p.0.role == Role::Admin) {
        return detail(StatusCode::FORBIDDEN, "browsing a device needs the admin role");
    }
    let who = caller.map_or_else(|| UNKNOWN_WHO.to_string(), |axum::Extension(c)| c.who);
    let device = match &target {
        BrowseTarget::Device(id) => id.clone(),
        BrowseTarget::Unsaved(_) => String::new(),
    };
    tracing::info!(who = %who, device = %device, parent = ?request.parent, depth = request.depth, "device.browse_requested");
    let echo = (request.parent.clone(), request.depth);
    match st.view.browse_device(target, request).await {
        Ok(result) => {
            let mut nodes: Vec<Value> = result.nodes.iter().filter_map(|n| serde_json::to_value(n).ok()).collect();
            if !device.is_empty() {
                mark_present(st, &device, &mut nodes);
            }
            Json(json!({"device": device, "parent": echo.0, "depth": echo.1, "nodes": nodes,
                        "truncated": result.truncated, "notes": result.notes}))
            .into_response()
        }
        Err(BrowseFailure::UnknownDevice) => {
            detail(StatusCode::NOT_FOUND, format!("unknown device {}", py_repr(&device)))
        }
        Err(BrowseFailure::Unsupported(why)) => detail(StatusCode::CONFLICT, why),
        Err(BrowseFailure::Invalid(why)) => detail(StatusCode::UNPROCESSABLE_ENTITY, why),
        Err(BrowseFailure::Failed(why)) => detail(StatusCode::BAD_GATEWAY, why),
    }
}

/// `POST /api/v1/devices/{id}/field-check` (admin): body `{cycles?, expect?, redact_names?}`. Reads only; the
/// answer carries the whole report, its Markdown and the progress lines.
async fn run_field_check(
    st: &AppState,
    principal: Option<axum::Extension<Principal>>,
    caller: Option<axum::Extension<Caller>>,
    device: &str,
    body: axum::body::Bytes,
) -> Response {
    if !principal.as_ref().is_some_and(|p| p.0.role == Role::Admin) {
        return detail(StatusCode::FORBIDDEN, "running a field check needs the admin role");
    }
    let body: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return detail(StatusCode::UNPROCESSABLE_ENTITY, format!("invalid JSON: {e}")),
        }
    };
    let cycles = match body.get("cycles") {
        None | Some(Value::Null) => 10,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=u64::from(FIELD_CHECK_MAX_CYCLES)).contains(&n) => n as u32,
            _ => {
                return detail(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("cycles must be a whole number from 1 to {FIELD_CHECK_MAX_CYCLES}"),
                )
            }
        },
    };
    let expect = match body.get("expect") {
        None | Some(Value::Null) => None,
        Some(Value::String(t)) if t.trim().is_empty() => None,
        Some(Value::String(t)) if t.len() <= 256 * 1024 => Some(t.clone()),
        Some(Value::String(_)) => return detail(StatusCode::UNPROCESSABLE_ENTITY, "expect is over 256 KiB"),
        Some(_) => {
            return detail(StatusCode::UNPROCESSABLE_ENTITY, "expect must be the text of an expected-values file")
        }
    };
    let redact_names = match body.get("redact_names") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return detail(StatusCode::UNPROCESSABLE_ENTITY, "redact_names must be true or false"),
    };
    let who = caller.map_or_else(|| UNKNOWN_WHO.to_string(), |axum::Extension(c)| c.who);
    tracing::info!(who = %who, device = %device, cycles, "device.field_check_requested");
    match st.view.field_check(device, FieldCheckRequest { cycles, expect, redact_names }).await {
        Ok(v) => Json(v).into_response(),
        Err(FieldCheckFailure::UnknownDevice) => {
            detail(StatusCode::NOT_FOUND, format!("unknown device {}", py_repr(device)))
        }
        Err(FieldCheckFailure::Unsupported(why)) => detail(StatusCode::CONFLICT, why),
        Err(FieldCheckFailure::Invalid(why)) => detail(StatusCode::UNPROCESSABLE_ENTITY, why),
    }
}

/// `POST /api/v1/devices/browse` (admin): browse a device config the wizard has not saved yet.
/// Body `{"device": {...}, "parent"?, "depth"?, "limit"?}`.
async fn v1_device_browse_unsaved(
    State(st): St,
    principal: Option<axum::Extension<Principal>>,
    caller: Option<axum::Extension<Caller>>,
    body: axum::body::Bytes,
) -> Response {
    let body: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return detail(StatusCode::UNPROCESSABLE_ENTITY, format!("invalid JSON: {e}")),
    };
    let Some(device) = body.get("device").filter(|d| d.is_object()).cloned() else {
        return detail(StatusCode::UNPROCESSABLE_ENTITY, "the body needs a \"device\" object");
    };
    let request = match browse_request(|k| body.get(k).cloned()) {
        Ok(r) => r,
        Err(e) => return detail(StatusCode::UNPROCESSABLE_ENTITY, e),
    };
    run_browse(&st, principal, caller, BrowseTarget::Unsaved(device), request).await
}

const UNKNOWN_WHO: &str = "unknown";

async fn v1_pending(State(st): St) -> Response {
    Json(st.view.config_status()).into_response()
}

async fn v1_device_get(
    State(st): St,
    Path(path): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    principal: Option<axum::Extension<Principal>>,
    caller: Option<axum::Extension<Caller>>,
) -> Response {
    // tag groups (TAG-15) first: a group may be named like one of the suffixes below
    if let Some((id, group)) = config_api::group_route(&path) {
        return config_api::groups_read(&st.config, &id, group.as_deref(), &q);
    }
    if let Some(id) = path.strip_suffix("/status") {
        return match st.view.device_detail(id) {
            Some(v) => Json(v).into_response(),
            None => detail(StatusCode::NOT_FOUND, format!("device {} is not polled", py_repr(id))),
        };
    }
    if let Some(id) = path.strip_suffix("/values") {
        // G10: `include_system=true` adds the `_System.*` and `_Statistics.*` tags; every entry
        // carries its `dtype` (the configured one, or the system tag's).
        let sys = matches!(q.get("include_system").map(String::as_str), Some("true" | "1"));
        return match st.view.device_values(id) {
            Some(mut v) => {
                if sys {
                    if let (Value::Object(o), Some(Value::Object(extra))) = (&mut v, st.view.device_system_values(id)) {
                        o.extend(extra);
                    }
                }
                if let (Value::Object(o), Some(types)) = (&mut v, st.view.device_dtypes(id, sys)) {
                    for (name, entry) in o.iter_mut() {
                        if let (Value::Object(e), Some(t)) = (entry, types.get(name)) {
                            e.insert("dtype".into(), t.clone());
                        }
                    }
                }
                Json(v).into_response()
            }
            None => detail(StatusCode::NOT_FOUND, format!("device {} is not polled", py_repr(id))),
        };
    }
    if let Some(id) = path.strip_suffix("/plan") {
        return match st.view.device_plan(id) {
            Some(v) => Json(v).into_response(),
            None => detail(StatusCode::NOT_FOUND, format!("device {} is not polled", py_repr(id))),
        };
    }
    if let Some(id) = path.strip_suffix("/dynamic-tags") {
        return match st.view.device_dynamic_tags(id) {
            Some(v) => Json(v).into_response(),
            None => detail(
                StatusCode::NOT_FOUND,
                format!("device {} is not polled or has no dynamic tags (dynamic_tags.enabled)", py_repr(id)),
            ),
        };
    }
    if let Some(id) = path.strip_suffix("/browse") {
        let request = match browse_request(|k| q.get(k).map(|v| Value::String(v.clone()))) {
            Ok(r) => r,
            Err(e) => return detail(StatusCode::UNPROCESSABLE_ENTITY, e),
        };
        return run_browse(&st, principal, caller, BrowseTarget::Device(id.to_string()), request).await;
    }
    if let Some(id) = path.strip_suffix("/identity") {
        let refresh = matches!(q.get("refresh").map(String::as_str), Some("true" | "1"));
        let admin = principal.is_some_and(|p| p.0.role == Role::Admin);
        return device_identity(&st, id, refresh, admin).await;
    }
    config_api::device_read(&st.config, &path, &q)
}

/// Identity over the open connection, cached for [`IDENTITY_TTL`]; `?refresh=true` (admin) asks again now.
async fn device_identity(st: &AppState, id: &str, refresh: bool, admin: bool) -> Response {
    if refresh && !admin {
        return detail(StatusCode::FORBIDDEN, "refreshing the identity needs the admin role");
    }
    let cached = {
        let cache = st.identity_cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.get(id).filter(|(at, _)| !refresh && at.elapsed() < IDENTITY_TTL).cloned()
    };
    if let Some((at, mut v)) = cached {
        if let Value::Object(o) = &mut v {
            o.insert("cached".into(), json!(true));
            o.insert("age_s".into(), json!(at.elapsed().as_secs()));
        }
        return Json(v).into_response();
    }
    match st.view.device_identity(id).await {
        Ok(mut v) => {
            if v["connected"] == true {
                st.identity_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id.to_string(), (std::time::Instant::now(), v.clone()));
            }
            if let Value::Object(o) = &mut v {
                o.insert("cached".into(), json!(false));
            }
            Json(v).into_response()
        }
        Err(ReadOnceError::UnknownDevice) => {
            detail(StatusCode::NOT_FOUND, format!("device {} is not polled", py_repr(id)))
        }
        // e.g. the safety timeout: report it, do not fail the request (as Python)
        Err(ReadOnceError::Failed(e)) => Json(json!({"connected": true, "identity": {}, "error": e})).into_response(),
    }
}

#[allow(clippy::too_many_arguments)] // the extractors axum hands a handler
async fn v1_device_post(
    State(st): St,
    axum::Extension(w): axum::Extension<config_api::Writes>,
    axum::Extension(audit): axum::Extension<Arc<opencap_core::config::audit::AuditLog>>,
    principal: Option<axum::Extension<Principal>>,
    caller: Option<axum::Extension<Caller>>,
    headers: HeaderMap,
    Path(path): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    // tag groups (TAG-15) first, as in the GET: `POST …/groups` makes one, a group itself takes no POST
    match config_api::group_route(&path) {
        Some((id, None)) => return config_api::groups_create(w, audit, principal, caller, headers, id, body).await,
        Some((_, Some(_))) => return detail(StatusCode::METHOD_NOT_ALLOWED, "a tag group takes GET, PATCH, DELETE"),
        None => {}
    }
    if let Some(id) = path.strip_suffix("/tags") {
        return config_api::tags_create(w, audit, principal, caller, headers, id.to_string(), body).await;
    }
    if let Some(id) = path.strip_suffix("/tags:generate") {
        return config_api::tags_generate(w, audit, principal, caller, headers, q, id.to_string(), body).await;
    }
    if let Some(id) = path.strip_suffix("/browse") {
        let body: Value = if body.is_empty() {
            json!({})
        } else {
            match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => return detail(StatusCode::UNPROCESSABLE_ENTITY, format!("invalid JSON: {e}")),
            }
        };
        let request =
            match browse_request(|k| body.get(k).cloned().or_else(|| q.get(k).map(|v| Value::String(v.clone())))) {
                Ok(r) => r,
                Err(e) => return detail(StatusCode::UNPROCESSABLE_ENTITY, e),
            };
        return run_browse(&st, principal, caller, BrowseTarget::Device(id.to_string()), request).await;
    }
    if let Some(id) = path.strip_suffix("/field-check") {
        return run_field_check(&st, principal, caller, id, body).await;
    }
    let Some(id) = path.strip_suffix("/read-once") else {
        return config_api::not_yet();
    };
    match st.view.read_once(id).await {
        Ok(v) => Json(v).into_response(),
        Err(ReadOnceError::UnknownDevice) => {
            detail(StatusCode::NOT_FOUND, format!("device {} is not polled", py_repr(id)))
        }
        Err(ReadOnceError::Failed(e)) => detail(StatusCode::CONFLICT, e),
    }
}

async fn device_get(State(st): St, Path(path): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Some(id) = path.strip_suffix("/values") {
        return match st.view.device_values(id) {
            Some(mut v) => {
                if matches!(q.get("include_system").map(String::as_str), Some("true" | "1")) {
                    if let (Value::Object(o), Some(Value::Object(extra))) = (&mut v, st.view.device_system_values(id)) {
                        o.extend(extra);
                    }
                }
                Json(v).into_response()
            }
            None => unknown(id),
        };
    }
    match st.view.device_detail(&path) {
        Some(v) => Json(v).into_response(),
        None => unknown(&path),
    }
}

async fn device_post(State(st): St, Path(path): Path<String>) -> Response {
    let Some(id) = path.strip_suffix("/read-once") else {
        return detail(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
    };
    match st.view.read_once(id).await {
        Ok(v) => Json(v).into_response(),
        Err(ReadOnceError::UnknownDevice) => unknown(id),
        Err(ReadOnceError::Failed(e)) => detail(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn reload(State(st): St, caller: Option<axum::Extension<Caller>>) -> Response {
    let result = match caller {
        Some(axum::Extension(c)) => st.view.reload_by(&c.who, c.via).await,
        None => st.view.reload().await,
    };
    match result {
        Ok(v) => Json(v).into_response(),
        Err(e) => detail(StatusCode::BAD_REQUEST, format!("reload failed, old config kept: {e}")),
    }
}

/// `GET /api/v1/ws`: the live feed (viewer). See [`live`].
async fn v1_ws(
    State(st): St,
    headers: HeaderMap,
    ws: Result<axum::extract::WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    let header_str = |name| headers.get(name).and_then(|v| v.to_str().ok());
    if !live::origin_allowed(header_str(header::ORIGIN), header_str(header::HOST), &st.cors_origins) {
        return detail(StatusCode::FORBIDDEN, "this Origin may not open the live feed");
    }
    let offered: Vec<String> = header_str(header::SEC_WEBSOCKET_PROTOCOL)
        .map(|v| v.split(',').map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    let mut auth_headers = headers.clone();
    if let Some(token) = live::bearer_from_protocols(&offered) {
        if let Ok(v) = header::HeaderValue::from_str(&format!("Bearer {token}")) {
            auth_headers.insert(header::AUTHORIZATION, v);
        }
    }
    let principal = match st.auth.principal(&Method::GET, &auth_headers) {
        Ok(p) => p,
        Err(refused) => return refused.response,
    };
    let ws = match ws {
        Ok(ws) => ws,
        Err(_) => return detail(StatusCode::BAD_REQUEST, "this is a WebSocket endpoint: send an Upgrade request"),
    };
    if st.live.full() {
        return detail(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("at most {} live connections", st.live.max_connections()),
        );
    }
    let hub = st.live.clone();
    ws.protocols([live::PROTOCOL])
        .max_message_size(live::MAX_MESSAGE)
        .on_upgrade(move |socket| live::serve(hub, socket, principal.name))
}

async fn not_found() -> Response {
    detail(StatusCode::NOT_FOUND, "Not Found")
}

pub fn router(view: Arc<dyn EngineView>, auth: Auth) -> Router {
    router_with(view, auth, RefusalLog::default())
}

/// [`router`] with the refusal log given (tests inject a clock).
pub fn router_with(view: Arc<dyn EngineView>, auth: Auth, refusals: RefusalLog) -> Router {
    build(view, auth, refusals, ApiOptions::default())
}

/// [`router`] with the configuration API's reads served from `config_dir` (`None`: they answer 503).
pub fn router_with_config(view: Arc<dyn EngineView>, auth: Auth, config_dir: Option<std::path::PathBuf>) -> Router {
    build(view, auth, RefusalLog::default(), ApiOptions { config_dir, ..ApiOptions::default() })
}

/// [`router_with_config`] with the audit log kept at `audit_path` (`poller.yaml` `audit_log`).
pub fn router_with_audit(
    view: Arc<dyn EngineView>,
    auth: Auth,
    config_dir: Option<std::path::PathBuf>,
    audit_path: Option<std::path::PathBuf>,
) -> Router {
    build(view, auth, RefusalLog::default(), ApiOptions { config_dir, audit_path, ..ApiOptions::default() })
}

/// What the router needs beyond the engine view and the tokens.
#[derive(Default)]
pub struct ApiOptions {
    /// The configuration API's reads come from here (`None`: they answer 503).
    pub config_dir: Option<std::path::PathBuf>,
    /// The audit log's file (`poller.yaml` `audit_log`); `None`: nothing is recorded.
    pub audit_path: Option<std::path::PathBuf>,
    /// `api.cors_origins`: browser origins besides the API's own that may open the live feed.
    pub cors_origins: Vec<String>,
    /// `api.max_import_bytes`: the body cap of the import routes (`None`: [`DEFAULT_IMPORT_MAX`]).
    pub import_max_bytes: Option<usize>,
    pub live: live::LiveCfg,
    /// The audit log shared with the engine (the hash chain has one head, so every writer of the file uses the same
    /// instance). `None`: one is made from `audit_path`.
    pub audit_log: Option<Arc<opencap_core::config::audit::AuditLog>>,
    /// The write pipeline (RFC 0002, `writes` feature). `None`: the write routes are not mounted.
    #[cfg(feature = "writes")]
    pub writes: Option<Arc<opencap_core::writes::service::WriteService>>,
}

/// [`router_with_config`] with every option and the refusal log.
pub fn router_with_options(view: Arc<dyn EngineView>, auth: Auth, opts: ApiOptions) -> Router {
    build(view, auth, RefusalLog::default(), opts)
}

fn build(view: Arc<dyn EngineView>, auth: Auth, refusals: RefusalLog, opts: ApiOptions) -> Router {
    let view_for_writes = view.clone();
    let view_for_preview = view.clone();
    let audit = opts.audit_log.unwrap_or_else(|| Arc::new(opencap_core::config::audit::AuditLog::new(opts.audit_path)));
    #[cfg(feature = "writes")]
    let write_service = opts.writes;
    #[cfg(feature = "writes")]
    let writes_for_state = write_service.clone();
    let config = opts.config_dir.map(|d| Arc::new(opencap_core::config::reader::ConfigReader::new(d)));
    let live = live::LiveHub::new(view.clone(), opts.live);
    let state = Arc::new(AppState {
        view,
        import_max: opts.import_max_bytes.unwrap_or(DEFAULT_IMPORT_MAX),
        auth,
        refusals,
        config: config.clone(),
        setup_lock: Default::default(),
        live,
        cors_origins: opts.cors_origins,
        #[cfg(feature = "writes")]
        writes: writes_for_state,
        identity_cache: Default::default(),
    });
    let router = Router::new()
        .route("/health", get(health))
        .route("/health/live", get(health_live))
        .route("/health/ready", get(health_ready))
        .route("/api/v1/about", get(about))
        .route("/api/v1/support", get(support))
        .route("/api/v1/system/tags", get(system_tags))
        .route("/metrics", get(metrics))
        .route("/channels", get(channels))
        .route("/devices/{*path}", get(device_get).post(device_post))
        .route("/reload", post(reload))
        .route("/api/v1/reload", post(reload))
        .route("/api/v1/auth-info", get(v1_auth_info))
        .route("/api/v1/setup", get(setup::get_setup).post(setup::post_setup))
        .route("/api/v1/whoami", get(v1_whoami))
        .route("/api/v1/status", get(v1_status))
        .route("/api/v1/project/pending", get(v1_pending))
        .route(live::PATH, get(v1_ws))
        .route("/api/v1/events", get(v1_events))
        .route("/api/v1/redundancy", get(redundancy_status))
        .route("/api/v1/redundancy/switchover", axum::routing::post(redundancy_switchover))
        .route("/api/v1/drivers", get(v1_drivers))
        .route("/api/v1/drivers/{name}", get(v1_driver))
        .route("/api/v1/project/schema", get(v1_project_schema))
        .route("/api/v1/project/validate", get(v1_validate))
        .route("/api/v1/devices/test", post(v1_device_test))
        .route("/api/v1/devices/browse", post(v1_device_browse_unsaved))
        .route(
            "/api/v1/devices/{*path}",
            get(v1_device_get)
                .post(v1_device_post)
                .put(config_api::device_write)
                .patch(config_api::device_write)
                .delete(config_api::device_write),
        )
        .route("/", get(|| async { ui::to_ui() }))
        .route("/ui", get(|| async { ui::to_ui() }))
        .route("/ui/", get(|| async { ui::serve("") }))
        .route("/ui/{*path}", get(|Path(path): Path<String>| async move { ui::serve(&path) }))
        .fallback(not_found)
        .with_state(state.clone())
        .merge(config_api::routes(config.clone()))
        .merge(alarms_api::routes(config.clone()))
        .merge(logger_api::routes(config.clone()))
        .merge(north_api::routes())
        .merge(outbox_api::routes())
        .merge(opcua_api::routes(config.clone()));
    #[cfg(feature = "writes")]
    let router = match write_service {
        Some(svc) => router.merge(writes_api::routes(svc)),
        None => router,
    };
    router
        .layer(axum::Extension(audit))
        .layer(axum::Extension(config_api::Writes::new(&config, view_for_writes)))
        .layer(axum::Extension(config_api::PreviewView(view_for_preview)))
        // The guard below is the one body cap (1 MiB, or the import cap for the import routes) and has already
        // buffered the body. axum's `Bytes`/`Json` extractors would add their own 2 MiB default on top and answer
        // "Failed to buffer the request body: length limit exceeded" to a 7 MiB KEPServerEX export that the guard
        // let through, so that default is switched off here.
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(middleware::from_fn_with_state(state, guard))
}

/// Why the API could not bind (`api.bind_failed`, D-079): `reason` is one of `in_use`,
/// `permission_denied`, `address_unavailable`, `bad_address`, `config` and `io`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindError {
    pub reason: &'static str,
    pub message: String,
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Bind the API's listening socket, naming the reason when it fails.
pub async fn bind_api(host: &str, port: u16) -> Result<tokio::net::TcpListener, BindError> {
    use std::io::ErrorKind;
    let fail = |reason: &'static str, e: std::io::Error| BindError {
        reason,
        message: format!("cannot bind {host}:{port}: {e}"),
    };
    if let Err(e) = tokio::net::lookup_host((host, port)).await {
        return Err(fail("bad_address", e));
    }
    tokio::net::TcpListener::bind((host, port)).await.map_err(|e| {
        let reason = match e.kind() {
            ErrorKind::AddrInUse => "in_use",
            ErrorKind::PermissionDenied => "permission_denied",
            ErrorKind::AddrNotAvailable => "address_unavailable",
            _ => "io",
        };
        fail(reason, e)
    })
}

/// Bind and serve until `shutdown` resolves. Returns the bound address once listening.
pub async fn bind(bind: &str, port: u16) -> std::io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind((bind, port)).await
}

pub async fn serve<F>(listener: tokio::net::TcpListener, app: Router, shutdown: F) -> std::io::Result<()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    // the peer address is what `api.request_refused` names as `client`
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use futures_util::StreamExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt;

    const DEV: &str = "Site 001/8 PUMP";

    #[derive(Default)]
    struct FakePoller {
        reloads: AtomicUsize,
        identity_asks: AtomicUsize,
        connected: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl EngineView for FakePoller {
        fn health(&self) -> Value {
            json!({"status": "ok", "mqtt_connected": true})
        }
        fn channels_summary(&self) -> Value {
            json!([{"name": "Site 001", "devices": [{"id": DEV, "state": "ok"}]}])
        }
        fn device_detail(&self, id: &str) -> Option<Value> {
            (id == DEV).then(|| json!({"id": id, "state": "ok"}))
        }
        fn device_values(&self, id: &str) -> Option<Value> {
            (id == DEV).then(|| json!({"FLOW_1": {"value": 1.5, "quality": "good", "source_ts": null}}))
        }
        async fn read_once(&self, id: &str) -> Result<Value, ReadOnceError> {
            if id != DEV {
                return Err(ReadOnceError::UnknownDevice);
            }
            Ok(json!({"FLOW_1": {"value": 2.0, "quality": "good", "source_ts": null}}))
        }
        async fn reload(&self) -> Result<Value, String> {
            self.reloads.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"started": [], "restarted": ["X"], "stopped": [], "unchanged": []}))
        }
        fn metrics(&self) -> String {
            "# HELP poll_requests_total x\n".into()
        }
        fn readiness(&self) -> Value {
            let ready = self.reloads.load(Ordering::SeqCst) > 0; // the tests flip it with a reload
            json!({"ready": ready, "waiting": if ready { json!([]) } else { json!([DEV]) }})
        }
        fn about(&self) -> Value {
            json!({"product": "opencap", "engine": "rust"})
        }
        fn support(&self) -> Value {
            json!({"product": "opencap", "config_revision": "0123456789abcdef"})
        }
        fn device_system_values(&self, id: &str) -> Option<Value> {
            (id == DEV).then(|| json!({"_System._Error": {"value": false, "quality": "good", "source_ts": null}}))
        }
        fn device_dtypes(&self, id: &str, sys: bool) -> Option<serde_json::Map<String, Value>> {
            let mut m = serde_json::Map::new();
            m.insert("FLOW_1".into(), "float32".into());
            if sys {
                m.insert("_System._Error".into(), "bool".into());
            }
            (id == DEV).then_some(m)
        }
        fn drivers(&self) -> Vec<Value> {
            vec![json!({"name": "modbus_tcp", "transport": "tcp", "supports_identity": true, "supports_browse": false,
                        "params_schema": {"type": "object"}, "dtypes": ["int16"], "address_examples": ["400001"]})]
        }
        fn events(&self, q: &opencap_core::eventlog::EventQuery) -> Value {
            let ring = opencap_core::eventlog::EventRing::new(10);
            for (t, l, e) in [
                ("01", "info", "device.online"),
                ("02", "warning", "device.offline"),
                ("03", "error", "mqtt_disconnected"),
            ] {
                ring.push_line(
                    &json!({"timestamp": format!("2026-01-01T00:00:{t}.000000Z"), "level": l, "event": e}).to_string(),
                );
            }
            ring.query(q)
        }
        fn validate(&self, site: Option<&str>, verbose: bool) -> Option<Value> {
            Some(json!({"ok": site.is_none(), "site": site, "verbose": verbose}))
        }
        async fn test_device(&self, device: Value) -> Result<Value, String> {
            if device["driver"] == "bad" {
                return Err("device: unknown driver".into());
            }
            Ok(json!({"ok": true, "echo": device["host"]}))
        }
        fn derived_reset_total(
            &self,
            id: &str,
            value: f64,
            audit: &mut dyn FnMut(&Value) -> Result<(), String>,
        ) -> Result<Value, DerivedFailure> {
            match id {
                "total" => {
                    audit(&json!({"derived": id, "previous": 12.5, "value": value})).map_err(DerivedFailure::Audit)?;
                    Ok(json!({"id": id, "previous": 12.5, "value": value, "persists": true, "saved": true}))
                }
                "calc" => Err(DerivedFailure::NotATotalizer(format!("the derived tag {id:?} is not a totalizer"))),
                "stuck" => Err(DerivedFailure::Persist("derived-state.json: read-only file system".into())),
                _ => Err(DerivedFailure::NotFound),
            }
        }
        async fn field_check(&self, id: &str, request: FieldCheckRequest) -> Result<Value, FieldCheckFailure> {
            match id {
                "Site 001/NOPE" => Err(FieldCheckFailure::UnknownDevice),
                "Site 001/NOCHECK" => Err(FieldCheckFailure::Unsupported("the check is not offered".into())),
                _ if request.expect.as_deref() == Some("bad") => {
                    Err(FieldCheckFailure::Invalid("expected values: row 1: no tag".into()))
                }
                _ => Ok(json!({"failed": false, "report": {"report": "opencap-field-check", "cycles": request.cycles,
                                "redact_names": request.redact_names}, "markdown": "# report", "log": ["pass config"]})),
            }
        }
        fn device_plan(&self, id: &str) -> Option<Value> {
            (id == DEV).then(|| json!({"id": id, "blocks": 1, "block_plan": []}))
        }
        async fn browse_device(
            &self,
            target: BrowseTarget,
            request: opencap_core::driver::BrowseRequest,
        ) -> Result<opencap_core::driver::BrowseResult, BrowseFailure> {
            use opencap_core::driver::{BrowseNode, BrowseResult};
            let id = match target {
                BrowseTarget::Device(id) => id,
                BrowseTarget::Unsaved(v) if v["driver"] == "bad" => {
                    return Err(BrowseFailure::Invalid("device: unknown driver".into()))
                }
                BrowseTarget::Unsaved(_) => "unsaved".into(),
            };
            match id.as_str() {
                "Site 001/NOPE" => Err(BrowseFailure::UnknownDevice),
                "Site 001/S7" => Err(BrowseFailure::Unsupported("s7: S7 has no tag-list service".into())),
                "Site 001/DOWN" => Err(BrowseFailure::Failed("connect failed: refused".into())),
                _ => Ok(BrowseResult {
                    nodes: vec![
                        BrowseNode::folder("Program:Main", request.parent.clone(), "Program:Main", true),
                        BrowseNode::tag("Count", None, "Count", "Count", Some("int32")),
                        BrowseNode::tag("Depth", None, "Depth", "Depth", Some("float32")),
                    ],
                    truncated: request.depth > 1,
                    notes: vec![format!("limit {}", request.limit)],
                }),
            }
        }
        async fn device_identity(&self, id: &str) -> Result<Value, ReadOnceError> {
            if id == "Site 001/BOOM" {
                return Err(ReadOnceError::Failed("the identity request timed out".into()));
            }
            if id != DEV {
                return Err(ReadOnceError::UnknownDevice);
            }
            self.identity_asks.fetch_add(1, Ordering::SeqCst);
            let connected = self.connected.load(Ordering::SeqCst);
            Ok(
                json!({"connected": connected, "identity": if connected { json!({"vendor": "ACME"}) } else { json!({}) }}),
            )
        }
    }

    async fn call(app: &Router, method: &str, path: &str, token: Option<&str>) -> (StatusCode, Value) {
        call_host(app, method, path, token, "127.0.0.1:8080").await
    }

    async fn call_host(app: &Router, method: &str, path: &str, token: Option<&str>, host: &str) -> (StatusCode, Value) {
        let resp = send(app, method, path, token, host).await;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::String(String::from_utf8_lossy(&bytes).into())))
    }

    async fn send(app: &Router, method: &str, path: &str, token: Option<&str>, host: &str) -> Response {
        let uri = path.replace(' ', "%20");
        let mut req = Request::builder().method(method).uri(uri).header("Host", host);
        if let Some(t) = token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        app.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
    }

    fn app() -> (Router, Arc<FakePoller>) {
        let fake = Arc::new(FakePoller::default());
        (router(fake.clone(), Auth::single("s3cret")), fake)
    }

    fn spec(name: &str, role: Role, env: &str) -> TokenSpec {
        TokenSpec { name: name.into(), role, token_env: env.into() }
    }

    fn env(vars: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }

    #[tokio::test]
    async fn channel_writes_need_admin_and_if_match_and_are_audited() {
        let d = std::env::temp_dir().join(format!("opencap-api-writes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("node.yaml"), "instance: t\n").unwrap();
        std::fs::write(d.join("project.json"), r#"{"version": 2, "channels": []}"#).unwrap();
        let auth = Auth::new(
            None,
            &[spec("ops", Role::Admin, "OPS"), spec("wall", Role::Viewer, "WALL")],
            env(&[("OPS", "adm"), ("WALL", "view")]),
        )
        .unwrap();
        let a = router_with_audit(Arc::new(FakePoller::default()), auth, Some(d.clone()), Some(d.join("audit.jsonl")));
        let send_body =
            |method: &'static str, path: &'static str, token: &'static str, im: Option<String>, body: &'static str| {
                let a = a.clone();
                async move {
                    let mut req = Request::builder()
                        .method(method)
                        .uri(path)
                        .header("Host", "127.0.0.1")
                        .header("Authorization", format!("Bearer {token}"))
                        .header("Content-Type", "application/json");
                    if let Some(im) = im {
                        req = req.header("If-Match", im);
                    }
                    let resp = a.oneshot(req.body(Body::from(body)).unwrap()).await.unwrap();
                    let st = resp.status();
                    let etag = resp.headers().get("etag").and_then(|v| v.to_str().ok()).map(str::to_string);
                    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
                    (st, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null), etag)
                }
            };
        let (_, status, _) = (StatusCode::OK, call(&a, "GET", "/api/v1/project/status", Some("view")).await.1, ());
        let rev = status["revision"].as_str().unwrap().to_string();
        assert_eq!(
            send_body("POST", "/api/v1/channels", "view", Some(rev.clone()), r#"{"name":"B"}"#).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send_body("POST", "/api/v1/channels", "adm", None, r#"{"name":"B"}"#).await.0,
            StatusCode::PRECONDITION_REQUIRED
        );
        assert_eq!(
            send_body("POST", "/api/v1/channels", "adm", Some("old".into()), r#"{"name":"B"}"#).await.0,
            StatusCode::PRECONDITION_FAILED
        );
        assert_eq!(
            send_body("POST", "/api/v1/channels", "adm", Some(rev.clone()), "{").await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let (st, body, etag) = send_body("POST", "/api/v1/channels", "adm", Some(rev.clone()), r#"{"name":"B"}"#).await;
        assert_eq!(st, StatusCode::CREATED, "{body}");
        let rev2 = body["revision"].as_str().unwrap().to_string();
        assert_eq!((body["files"][0].as_str(), etag), (Some("project.json"), Some(format!("\"{rev2}\""))));
        let (st, up, _) =
            send_body("PATCH", "/api/v1/channels/B", "adm", Some(rev2.clone()), r#"{"enabled": false}"#).await;
        assert_eq!((st, up["data"]["enabled"].clone()), (StatusCode::OK, json!(false)));
        let rev3 = up["revision"].as_str().unwrap().to_string();
        let dev = r#"{"name":"D 1","driver":"simulator","host":"192.0.2.5","port":502}"#;
        let (st, c, _) = send_body("POST", "/api/v1/channels/B/devices", "adm", Some(rev3.clone()), dev).await;
        assert_eq!((st, c["data"]["id"].clone()), (StatusCode::CREATED, json!("B/D 1")), "{c}");
        let rev4 = c["revision"].as_str().unwrap().to_string();
        let (st, p, _) =
            send_body("PATCH", "/api/v1/devices/B/D%201", "adm", Some(rev4), r#"{"host":"192.0.2.6"}"#).await;
        assert_eq!((st, p["data"]["host"].clone()), (StatusCode::OK, json!("192.0.2.6")), "{p}");
        let rev5 = p["revision"].as_str().unwrap().to_string();
        let put = r#"{"driver":"simulator","host":"192.0.2.7","port":503}"#;
        assert_eq!(send_body("PUT", "/api/v1/devices/B/D%201", "adm", Some(rev5), put).await.0, StatusCode::OK);
        let current =
            call(&a, "GET", "/api/v1/project/status", Some("view")).await.1["revision"].as_str().unwrap().to_string();
        let tag = r#"{"name":"T1","address":"1","dtype":"int16"}"#;
        let (st, c, _) = send_body("POST", "/api/v1/devices/B/D%201/tags", "adm", Some(current), tag).await;
        assert_eq!((st, c["target"].clone()), (StatusCode::CREATED, json!("B/D 1#T1")), "{c}");
        let rev = c["revision"].as_str().unwrap().to_string();
        let (st, _, _) =
            send_body("PATCH", "/api/v1/devices/B/D%201/tags/T1", "adm", Some(rev.clone()), r#"{"address":"2"}"#).await;
        assert_eq!(st, StatusCode::OK);
        let rev =
            call(&a, "GET", "/api/v1/project/status", Some("view")).await.1["revision"].as_str().unwrap().to_string();
        let put = r#"{"address":"3","dtype":"uint16"}"#;
        assert_eq!(send_body("PUT", "/api/v1/devices/B/D%201/tags/T1", "adm", Some(rev), put).await.0, StatusCode::OK);
        let (_, t1) = call(&a, "GET", "/api/v1/devices/B/D%201/tags/T1", Some("view")).await;
        assert_eq!((t1["tag"]["address"].clone(), t1["tag"]["dtype"].clone()), (json!("3"), json!("uint16")));
        let rev =
            call(&a, "GET", "/api/v1/project/status", Some("view")).await.1["revision"].as_str().unwrap().to_string();
        assert_eq!(
            send_body("DELETE", "/api/v1/devices/B/D%201/tags/T1", "adm", Some(rev), "").await.0,
            StatusCode::OK
        );
        // many tags in one write: PATCH with a list of patches, DELETE with a list of names
        let rev =
            call(&a, "GET", "/api/v1/project/status", Some("view")).await.1["revision"].as_str().unwrap().to_string();
        let three = r#"[{"name":"A","address":"1","dtype":"int16"},{"name":"B","address":"2","dtype":"int16"},{"name":"C","address":"3","dtype":"int16"}]"#;
        let (st, c, _) = send_body("POST", "/api/v1/devices/B/D%201/tags", "adm", Some(rev), three).await;
        assert_eq!(st, StatusCode::CREATED, "{c}");
        let rev = c["revision"].as_str().unwrap().to_string();
        let patches = r#"[{"name":"A","enabled":false},{"name":"B","enabled":false}]"#;
        let (st, c, _) = send_body("PATCH", "/api/v1/devices/B/D%201/tags", "adm", Some(rev), patches).await;
        assert_eq!((st, c["target"].clone()), (StatusCode::OK, json!("B/D 1 (2 tags)")), "{c}");
        let rev = c["revision"].as_str().unwrap().to_string();
        let (st, bad, _) =
            send_body("PATCH", "/api/v1/devices/B/D%201/tags", "adm", Some(rev.clone()), r#"{"name":"A"}"#).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        let (st, bad, _) =
            send_body("DELETE", "/api/v1/devices/B/D%201/tags", "adm", Some(rev.clone()), r#"["A","Nope"]"#).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{bad}");
        let (st, c, _) = send_body("DELETE", "/api/v1/devices/B/D%201/tags", "adm", Some(rev), r#"["A","B"]"#).await;
        assert_eq!((st, c["target"].clone()), (StatusCode::OK, json!("B/D 1 (2 tags)")), "{c}");
        let (_, left) = call(&a, "GET", "/api/v1/devices/B/D%201/tags", Some("view")).await;
        assert_eq!(left["tags"].as_array().map(Vec::len), Some(1), "{left}");
        let current =
            call(&a, "GET", "/api/v1/project/status", Some("view")).await.1["revision"].as_str().unwrap().to_string();
        assert_eq!(send_body("DELETE", "/api/v1/devices/B/D%201", "adm", Some(current), "").await.0, StatusCode::OK);
        let rev3 =
            call(&a, "GET", "/api/v1/project/status", Some("view")).await.1["revision"].as_str().unwrap().to_string();
        assert_eq!(
            send_body("DELETE", "/api/v1/channels/Nope", "adm", Some(rev3.clone()), "").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(send_body("DELETE", "/api/v1/channels/B", "adm", Some(rev3), "").await.0, StatusCode::OK);
        let (_, log) = (0, call(&a, "GET", "/api/v1/audit", Some("view")).await.1);
        let actions: Vec<_> = log["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (e["action"].as_str().unwrap(), e["who"].as_str().unwrap()))
            .collect();
        assert_eq!(
            actions,
            [
                ("channel.delete", "ops"),
                ("device.delete", "ops"),
                ("tag.delete", "ops"),
                ("tag.update", "ops"),
                ("tag.create", "ops"),
                ("tag.delete", "ops"),
                ("tag.update", "ops"),
                ("tag.update", "ops"),
                ("tag.create", "ops"),
                ("device.update", "ops"),
                ("device.update", "ops"),
                ("device.create", "ops"),
                ("channel.update", "ops"),
                ("channel.create", "ops")
            ]
        );
        let (_, revs) = (0, call(&a, "GET", "/api/v1/project/revisions", Some("view")).await.1);
        assert_eq!(revs["revisions"].as_array().unwrap().len(), 14);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[tokio::test]
    async fn v1_values_carry_dtype_and_take_include_system() {
        let (a, _) = app();
        let p = "/api/v1/devices/Site 001/8 PUMP/values";
        let (st, v) = call(&a, "GET", p, Some("s3cret")).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["FLOW_1"]["dtype"], "float32");
        assert!(v.get("_System._Error").is_none());
        let (_, v) = call(&a, "GET", &format!("{p}?include_system=true"), Some("s3cret")).await;
        assert_eq!(
            (v["FLOW_1"]["dtype"].as_str(), v["_System._Error"]["dtype"].as_str()),
            (Some("float32"), Some("bool"))
        );
        // the legacy route is unchanged
        let (_, v) = call(&a, "GET", "/devices/Site 001/8 PUMP/values", Some("s3cret")).await;
        assert!(v["FLOW_1"].get("dtype").is_none());
    }

    #[tokio::test]
    async fn validate_is_a_read_and_the_device_test_needs_admin() {
        let auth = Auth::new(
            None,
            &[spec("ops", Role::Admin, "OPS"), spec("wall", Role::Viewer, "WALL")],
            env(&[("OPS", "adm"), ("WALL", "view")]),
        )
        .unwrap();
        let a = router(Arc::new(FakePoller::default()), auth);
        let (st, v) = call(&a, "GET", "/api/v1/project/validate?verbose=true", Some("view")).await;
        assert_eq!((st, v["ok"].clone(), v["verbose"].clone()), (StatusCode::OK, json!(true), json!(true)));
        let (_, v) = call(&a, "GET", "/api/v1/project/validate?site=A", Some("view")).await;
        assert_eq!((v["ok"].clone(), v["site"].clone()), (json!(false), json!("A")));
        assert_eq!(call(&a, "GET", "/api/v1/project/validate", None).await.0, StatusCode::UNAUTHORIZED);
        let post = |token: &'static str, body: &'static str| {
            let a = a.clone();
            async move {
                let req = Request::builder()
                    .method("POST")
                    .uri("/api/v1/devices/test")
                    .header("Host", "127.0.0.1")
                    .header("Authorization", format!("Bearer {token}"))
                    .body(Body::from(body))
                    .unwrap();
                let resp = a.oneshot(req).await.unwrap();
                let st = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
                (st, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
            }
        };
        assert_eq!(post("view", r#"{"host":"192.0.2.1"}"#).await.0, StatusCode::FORBIDDEN);
        let (st, v) = post("adm", r#"{"host":"192.0.2.1","driver":"modbus_tcp"}"#).await;
        assert_eq!((st, v["echo"].clone()), (StatusCode::OK, json!("192.0.2.1")));
        assert_eq!(post("adm", "{").await.0, StatusCode::UNPROCESSABLE_ENTITY);
        let (st, v) = post("adm", r#"{"driver":"bad"}"#).await;
        assert_eq!((st, v["detail"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("device: unknown driver")));
    }

    #[tokio::test]
    async fn the_driver_catalogue_and_the_project_schemas_are_served_to_viewers() {
        let a = router(Arc::new(FakePoller::default()), Auth::single("tok"));
        let (st, v) = call(&a, "GET", "/api/v1/drivers", Some("tok")).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["drivers"][0]["name"], "modbus_tcp");
        assert!(v["drivers"][0].get("params_schema").is_none(), "the list is the summary only");
        let (st, v) = call(&a, "GET", "/api/v1/drivers/modbus_tcp", Some("tok")).await;
        assert_eq!(
            (st, v["params_schema"]["type"].clone(), v["address_examples"][0].clone()),
            (StatusCode::OK, json!("object"), json!("400001"))
        );
        let (st, v) = call(&a, "GET", "/api/v1/drivers/nope", Some("tok")).await;
        assert_eq!((st, v["detail"].as_str().unwrap().contains("unknown driver")), (StatusCode::NOT_FOUND, true));
        assert_eq!(call(&a, "GET", "/api/v1/drivers", None).await.0, StatusCode::UNAUTHORIZED);
        let (st, v) = call(&a, "GET", "/api/v1/project/schema", Some("tok")).await;
        assert_eq!(st, StatusCode::OK);
        for k in ["channel", "device", "tag", "publish"] {
            assert_eq!(v[k]["type"], "object", "{k}");
            assert!(v[k]["properties"].is_object() && v[k]["$defs"].is_object(), "{k}");
        }
        assert!(v["tag"]["properties"]["dtype"]["enum"].as_array().unwrap().contains(&json!("float32")));
    }

    #[tokio::test]
    async fn the_audit_log_and_the_revisions_are_read_from_the_audit_file() {
        use opencap_core::config::audit::{Actor, AuditLog, Change};
        let d = std::env::temp_dir().join(format!("opencap-api-audit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("node.yaml"), "instance: t\n").unwrap();
        std::fs::write(d.join("project.json"), "[]").unwrap();
        let path = d.join("audit.jsonl");
        let log = AuditLog::new(Some(path.clone()));
        let actor = Actor { who: "ops".into(), role: "admin".into(), via: "api".into() };
        let change = |a: &str, rev: Option<&str>| Change {
            action: a.into(),
            target: "Site 001".into(),
            revision: rev.map(Into::into),
            files: rev.map(|_| vec!["project.json".to_string()]),
            ..Default::default()
        };
        log.record(&actor, &change("channel.create", Some("r1"))).unwrap();
        log.record(&actor, &change("reload", None)).unwrap();
        log.record(&actor, &change("device.update", Some("r2"))).unwrap();
        let a = router_with_audit(Arc::new(FakePoller::default()), Auth::single("s3cret"), Some(d.clone()), Some(path));
        let t = Some("s3cret");
        let (st, v) = call(&a, "GET", "/api/v1/audit?limit=2", t).await;
        assert_eq!(st, StatusCode::OK);
        let actions: Vec<_> = v["entries"].as_array().unwrap().iter().map(|e| e["action"].as_str().unwrap()).collect();
        assert_eq!(actions, ["device.update", "reload"]);
        let (_, v) = call(&a, "GET", "/api/v1/audit?action=channel", t).await;
        assert_eq!(v["entries"].as_array().unwrap().len(), 1);
        let (_, v) = call(&a, "GET", "/api/v1/project/revisions", t).await;
        let revs: Vec<_> = v["revisions"].as_array().unwrap().iter().map(|e| e["revision"].as_str().unwrap()).collect();
        assert_eq!(revs, ["r2", "r1"], "only the entries that wrote files, newest first");
        assert_eq!(call(&a, "GET", "/api/v1/audit?limit=0", t).await.0, StatusCode::UNPROCESSABLE_ENTITY);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[tokio::test]
    async fn events_are_newest_first_with_filters_and_paging() {
        let (a, _) = app();
        let names = |v: &Value| -> Vec<String> {
            v["items"].as_array().unwrap().iter().map(|i| i["event"].as_str().unwrap().to_string()).collect()
        };
        let (st, v) = call(&a, "GET", "/api/v1/events", Some("s3cret")).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(names(&v), ["mqtt_disconnected", "device.offline", "device.online"]);
        let (_, v) = call(&a, "GET", "/api/v1/events?severity=warning&limit=1", Some("s3cret")).await;
        assert_eq!(names(&v), ["mqtt_disconnected"]);
        let cur = v["next_before"].as_u64().unwrap();
        let (_, v) = call(&a, "GET", &format!("/api/v1/events?severity=warning&before={cur}"), Some("s3cret")).await;
        assert_eq!(names(&v), ["device.offline"]);
        let (_, v) = call(&a, "GET", "/api/v1/events?source=device&since=2026-01-01T00:00:02Z", Some("s3cret")).await;
        assert_eq!(names(&v), ["device.offline"]);
        for bad in ["limit=x", "severity=loud", "since=yesterday", "before=-1"] {
            let (st, _) = call(&a, "GET", &format!("/api/v1/events?{bad}"), Some("s3cret")).await;
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        }
        let (st, _) = call(&a, "GET", "/api/v1/events", None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_ui_bundle_is_open_with_security_headers() {
        let (a, _) = app();
        let resp = send(&a, "GET", "/ui/", None, "127.0.0.1").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let h = resp.headers();
        assert!(h["content-type"].to_str().unwrap().starts_with("text/html"));
        assert!(h["content-security-policy"].to_str().unwrap().contains("script-src 'self'"));
        assert_eq!(
            (h["x-frame-options"].to_str().unwrap(), h["cache-control"].to_str().unwrap()),
            ("DENY", "no-cache")
        );
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("<html"));
        for (path, mime) in [("/ui/app.js", "javascript"), ("/ui/app.css", "css"), ("/ui/i18n/en.json", "json")] {
            let r = send(&a, "GET", path, None, "127.0.0.1").await;
            assert_eq!(r.status(), StatusCode::OK, "{path}");
            assert!(r.headers()["content-type"].to_str().unwrap().contains(mime), "{path}");
        }
        assert_eq!(send(&a, "GET", "/ui/nope.js", None, "127.0.0.1").await.status(), StatusCode::NOT_FOUND);
        for path in ["/", "/ui"] {
            let r = send(&a, "GET", path, None, "127.0.0.1").await;
            assert_eq!(
                (r.status(), r.headers()["location"].to_str().unwrap()),
                (StatusCode::TEMPORARY_REDIRECT, "/ui/")
            );
        }
    }

    fn config_app() -> (Router, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("opencap-api-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tag = |n: &str| json!({"name": n, "address": "400001", "dtype": "int16"});
        let dev = |n: &str, tags: Vec<Value>| {
            json!({"id": format!("Site 001/{n}"), "channel": "Site 001", "name": n, "driver": "modbus_tcp",
                   "host": "192.0.2.1", "port": 502, "publish": {"sub_device_id": if n == "PUMP2" { "SUB_2" } else { "SUB_10" }}, "tags": tags})
        };
        std::fs::write(
            dir.join("project.json"),
            json!({"version": 2, "channels": [{"name": "Site 001", "devices": [dev("PUMP2", vec![tag("A"), tag("B.C")]), dev("PUMP10", vec![])]}]})
                .to_string(),
        )
        .unwrap();
        let fake = Arc::new(FakePoller::default());
        (router_with_config(fake, Auth::single("s3cret"), Some(dir.clone())), dir)
    }

    #[tokio::test]
    async fn the_configuration_reads_carry_the_revision_and_the_etag() {
        let (a, dir) = config_app();
        let t = Some("s3cret");
        let resp = send(&a, "GET", "/api/v1/channels", t, "127.0.0.1").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let etag = resp.headers()[header::ETAG].to_str().unwrap().to_string();
        let body: Value =
            serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(etag, format!("\"{}\"", body["revision"].as_str().unwrap()));
        assert_eq!((body["total"].as_i64(), body["channels"][0]["devices"].as_i64()), (Some(1), Some(2)));
        // list queries: natural sort, paging, and a 422 for a field the collection does not offer
        let (_, devs) = call(&a, "GET", "/api/v1/devices?sort=name&order=desc&limit=1", t).await;
        assert_eq!(
            (devs["devices"][0]["name"].as_str(), devs["total"].as_i64(), devs["limit"].as_i64()),
            (Some("PUMP10"), Some(2), Some(1))
        );
        let (code, bad) = call(&a, "GET", "/api/v1/channels?sort=port", t).await;
        assert_eq!(
            (code, bad["detail"][0]["loc"].clone()),
            (StatusCode::UNPROCESSABLE_ENTITY, json!(["query", "sort"]))
        );
        assert_eq!(call(&a, "GET", "/api/v1/devices?limit=0", t).await.0, StatusCode::UNPROCESSABLE_ENTITY);
        // device ids contain a slash and a space; the runtime suffixes still win
        let (_, dev) = call(&a, "GET", "/api/v1/devices/Site 001/PUMP2", t).await;
        assert_eq!(
            (dev["device"]["host"].as_str(), dev["device"]["publish"]["sub_device_id"].as_str()),
            (Some("192.0.2.1"), Some("SUB_2"))
        );
        let (_, tags) = call(&a, "GET", "/api/v1/devices/Site 001/PUMP2/tags?q=b", t).await;
        assert_eq!((tags["total"].as_i64(), tags["tags"][0]["name"].as_str()), (Some(1), Some("B.C")));
        assert_eq!(call(&a, "GET", "/api/v1/devices/Site 001/PUMP2/tags/B.C", t).await.1["tag"]["dtype"], "int16");
        assert_eq!(call(&a, "GET", "/api/v1/devices/Site 001/NOPE", t).await.0, StatusCode::NOT_FOUND);
        let (code, nf) = call(&a, "GET", "/api/v1/channels/Nope", t).await;
        assert_eq!((code, nf["detail"].as_str()), (StatusCode::NOT_FOUND, Some("unknown channel 'Nope'")));
        assert_eq!(call(&a, "GET", "/api/v1/channels/Site 001/devices", t).await.1["devices"][1]["name"], "PUMP10");
        // the map and override routes are gone: a project has no devices_map.yaml or overrides.yaml
        for gone in ["/api/v1/map", "/api/v1/overrides", "/api/v1/map/devices/Site 001/PUMP2"] {
            assert_eq!(call(&a, "GET", gone, t).await.0, StatusCode::NOT_FOUND, "{gone}");
        }
        let (_, status) = call(&a, "GET", "/api/v1/project/status", t).await;
        assert_eq!((status["counts"]["devices"].as_i64(), status["valid"].as_bool()), (Some(2), Some(true)));
        let resp = send(&a, "GET", "/api/v1/project?download=true", t, "127.0.0.1").await;
        assert!(resp.headers()[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("attachment; filename=\"opencap-config-"));
        assert_eq!(call(&a, "GET", "/api/v1/audit", t).await.1["entries"], json!([]));
        // the import is a POST: an empty body is not a project (422), the guard decided the role first
        assert_eq!(call(&a, "POST", "/api/v1/project/import", t).await.0, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(call(&a, "GET", "/api/v1/channels", None).await.0, StatusCode::UNAUTHORIZED);
        // without a config directory: 503, as Python's Unavailable
        let (bare, _) = app();
        assert_eq!(call(&bare, "GET", "/api/v1/channels", t).await.0, StatusCode::SERVICE_UNAVAILABLE);
        let _ = std::fs::remove_dir_all(dir);
    }

    async fn post_setup(app: &Router, host: &str, ui: bool, ctype: Option<&str>, body: Value) -> (StatusCode, Value) {
        let mut req = Request::builder().method("POST").uri("/api/v1/setup").header("Host", host);
        if ui {
            req = req.header("X-OpenCap-Client", "ui");
        }
        if let Some(c) = ctype {
            req = req.header("Content-Type", c);
        }
        let resp = app.clone().oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn first_login_setup_sets_the_token_once_and_the_new_token_logs_in() {
        let d = std::env::temp_dir().join(format!("opencap-api-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("node.yaml"), "instance: t\n").unwrap();
        std::fs::write(d.join("project.json"), r#"{"version": 2, "channels": []}"#).unwrap();
        let fake = Arc::new(FakePoller::default());
        let app = router_with_config(fake.clone(), Auth::new(None, &[], env(&[])).unwrap(), Some(d.clone()));
        let lo = "127.0.0.1:8080";
        let good = json!({"token": "a-long-enough-token", "mqtt": {"host": "broker.example", "port": 8883, "tls": true,
                          "username": "u", "password": "pw"}});

        // GET is open and says setup is needed, with the broker settings but no secret
        let (st, v) = call(&app, "GET", "/api/v1/setup", None).await;
        assert_eq!((st, v["needed"].clone()), (StatusCode::OK, json!(true)), "{v}");
        assert_eq!(v["mqtt"]["host"], "localhost");
        // refused: other Host, no UI header, not JSON, short token, bad port
        assert_eq!(
            post_setup(&app, "evil.example", true, Some("application/json"), good.clone()).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(post_setup(&app, lo, false, Some("application/json"), good.clone()).await.0, StatusCode::FORBIDDEN);
        assert_eq!(
            post_setup(&app, lo, true, Some("text/plain"), good.clone()).await.0,
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        assert_eq!(
            post_setup(&app, lo, true, Some("application/json"), json!({"token": "short"})).await.0,
            StatusCode::BAD_REQUEST
        );
        let bad_port = json!({"token": "a-long-enough-token", "mqtt": {"port": 0}});
        assert_eq!(post_setup(&app, lo, true, Some("application/json"), bad_port).await.0, StatusCode::BAD_REQUEST);
        assert!(!d.join("opencap.ui.env").exists());
        assert_eq!(call(&app, "GET", "/api/v1/auth-info", None).await.1["open"], true);

        // accepted: the token works at once, the file holds it, the broker block is in node.yaml
        let (st, v) = post_setup(&app, lo, true, Some("application/json"), good.clone()).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!((v["mqtt_restart_needed"].clone(), v["role"].clone()), (json!(true), json!("admin")));
        assert_eq!(call(&app, "GET", "/api/v1/auth-info", None).await.1["open"], false);
        let (st, who) = call(&app, "GET", "/api/v1/whoami", Some("a-long-enough-token")).await;
        assert_eq!(
            (st, who["role"].clone(), who["config_writable"].clone()),
            (StatusCode::OK, json!("admin"), json!(true))
        );
        assert_eq!(call(&app, "GET", "/api/v1/whoami", Some("wrong")).await.0, StatusCode::UNAUTHORIZED);
        let env_file = std::fs::read_to_string(d.join("opencap.ui.env")).unwrap();
        assert!(
            env_file.contains("OPENCAP_API_TOKEN=a-long-enough-token") && env_file.contains("OPENCAP_MQTT_PASSWORD=pw")
        );
        let node = std::fs::read_to_string(d.join("node.yaml")).unwrap();
        assert!(node.contains("broker.example") && !node.contains("pw\n") && !node.contains("a-long-enough"), "{node}");
        assert_eq!(fake.reloads.load(std::sync::atomic::Ordering::SeqCst), 1);

        // once a token exists: GET says done, nobody sets another, not even the admin
        assert_eq!(call(&app, "GET", "/api/v1/setup", None).await.1, json!({"needed": false}));
        assert_eq!(
            post_setup(&app, lo, true, Some("application/json"), good.clone()).await.0,
            StatusCode::UNAUTHORIZED
        );
        let again = Request::builder()
            .method("POST")
            .uri("/api/v1/setup")
            .header("Host", lo)
            .header("Authorization", "Bearer a-long-enough-token")
            .header("X-OpenCap-Client", "ui")
            .header("Content-Type", "application/json")
            .body(Body::from(good.to_string()))
            .unwrap();
        assert_eq!(app.clone().oneshot(again).await.unwrap().status(), StatusCode::CONFLICT);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn first_login_setup_refuses_a_large_body_and_a_remote_get() {
        let d = std::env::temp_dir().join(format!("opencap-api-setup2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("node.yaml"), "instance: t\n").unwrap();
        let app = router_with_config(Arc::new(FakePoller::default()), Auth::default(), Some(d.clone()));
        let big = json!({"token": "x".repeat(20_000)});
        assert_eq!(
            post_setup(&app, "127.0.0.1:8080", true, Some("application/json"), big).await.0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(call_host(&app, "GET", "/api/v1/setup", None, "192.0.2.1:8080").await.0, StatusCode::FORBIDDEN);
        // no config directory: nothing to write
        let bare = router(Arc::new(FakePoller::default()), Auth::default());
        let (_, v) = call(&bare, "GET", "/api/v1/setup", None).await;
        assert_eq!(v["needed"], false);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn whoami_says_whether_the_caller_can_change_the_configuration() {
        let d = std::env::temp_dir().join(format!("opencap-api-whoami-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("node.yaml"), "instance: t\n").unwrap();
        std::fs::write(d.join("project.json"), r#"{"version": 2, "channels": []}"#).unwrap();
        let auth = || {
            Auth::new(
                None,
                &[spec("ops", Role::Admin, "OPS"), spec("wall", Role::Viewer, "WALL")],
                env(&[("OPS", "adm"), ("WALL", "view")]),
            )
            .unwrap()
        };
        let a = router_with_config(Arc::new(FakePoller::default()), auth(), Some(d.clone()));
        let (_, v) = call(&a, "GET", "/api/v1/whoami", Some("adm")).await;
        assert_eq!((v["role"].clone(), v["config_writable"].clone()), (json!("admin"), json!(true)));
        assert!(v.get("config_writable_reason").is_none());
        let (_, v) = call(&a, "GET", "/api/v1/whoami", Some("view")).await;
        assert_eq!(v["config_writable"], false);
        assert!(v["config_writable_reason"].as_str().unwrap().contains("viewer"), "{v}");
        // without a config directory
        let bare = router(Arc::new(FakePoller::default()), auth());
        assert_eq!(call(&bare, "GET", "/api/v1/whoami", Some("adm")).await.1["config_writable"], false);
        // open mode (no token): the caller is a viewer and the reason says how to get write access
        let open = router_with_config(
            Arc::new(FakePoller::default()),
            Auth::new(None, &[], env(&[])).unwrap(),
            Some(d.clone()),
        );
        let (_, v) = call(&open, "GET", "/api/v1/whoami", None).await;
        assert_eq!(v["config_writable"], false);
        assert!(v["config_writable_reason"].as_str().unwrap().contains("api.tokens"), "{v}");
        // a project v2 is as writable as a v1 config
        std::fs::write(d.join("project.json"), "{}").unwrap();
        let (_, v) = call(&a, "GET", "/api/v1/whoami", Some("adm")).await;
        assert_eq!(v["config_writable"], true, "{v}");
        assert!(v.get("config_writable_reason").is_none(), "{v}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[tokio::test]
    async fn v1_runtime_routes_mirror_the_legacy_ones() {
        let (a, fake) = app();
        let t = Some("s3cret");
        assert_eq!(call(&a, "GET", "/api/v1/auth-info", None).await.1, json!({"open": false}), "open route");
        let (code, who) = call(&a, "GET", "/api/v1/whoami", t).await;
        assert_eq!(
            (code, who["name"].as_str(), who["role"].as_str(), who["config_writable"].as_bool()),
            (StatusCode::OK, Some("default"), Some("admin"), Some(false)) // no config directory here
        );
        assert_eq!(call(&a, "GET", "/api/v1/whoami", None).await.0, StatusCode::UNAUTHORIZED);
        let (_, status) = call(&a, "GET", "/api/v1/status", t).await;
        assert_eq!(status["health"]["status"], "ok");
        assert_eq!(status["channels"][0]["name"], "Site 001");
        assert_eq!(status["config"]["pending_reload"], false);
        assert_eq!(call(&a, "GET", "/api/v1/project/pending", t).await.1["available"], false);
        assert_eq!(call(&a, "GET", &format!("/api/v1/devices/{DEV}/status"), t).await.1["id"], DEV);
        assert_eq!(call(&a, "GET", &format!("/api/v1/devices/{DEV}/values"), t).await.1["FLOW_1"]["value"], 1.5);
        assert_eq!(call(&a, "POST", &format!("/api/v1/devices/{DEV}/read-once"), t).await.1["FLOW_1"]["value"], 2.0);
        assert_eq!(call(&a, "GET", "/api/v1/devices/NOPE/X/status", t).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&a, "POST", "/api/v1/reload", t).await.1["restarted"][0], "X");
        assert_eq!(fake.reloads.load(Ordering::SeqCst), 1);
        // no config directory in this app: the configuration reads answer 503, not 404
        assert_eq!(call(&a, "GET", &format!("/api/v1/devices/{DEV}"), t).await.0, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn plan_and_identity_with_the_python_semantics() {
        let (a, fake) = app();
        let t = Some("s3cret");
        let plan = call(&a, "GET", &format!("/api/v1/devices/{DEV}/plan"), t).await;
        assert_eq!((plan.0, plan.1["blocks"].as_u64()), (StatusCode::OK, Some(1)));
        assert_eq!(call(&a, "GET", "/api/v1/devices/NOPE/X/plan", t).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&a, "GET", "/api/v1/devices/NOPE/X/identity", t).await.0, StatusCode::NOT_FOUND);
        // not connected: answered, never cached (the next ask goes to the engine again)
        let id = format!("/api/v1/devices/{DEV}/identity");
        let (_, v) = call(&a, "GET", &id, t).await;
        assert_eq!((v["connected"].as_bool(), v["cached"].as_bool()), (Some(false), Some(false)));
        call(&a, "GET", &id, t).await;
        assert_eq!(fake.identity_asks.load(Ordering::SeqCst), 2);
        // connected: asked once, then served from the cache with its age
        fake.connected.store(true, Ordering::SeqCst);
        let (_, v) = call(&a, "GET", &id, t).await;
        assert_eq!((v["identity"]["vendor"].as_str(), v["cached"].as_bool()), (Some("ACME"), Some(false)));
        let (_, v) = call(&a, "GET", &id, t).await;
        assert_eq!((v["cached"].as_bool(), v["age_s"].as_u64()), (Some(true), Some(0)));
        assert_eq!(fake.identity_asks.load(Ordering::SeqCst), 3);
        // refresh asks again (admin)
        let (_, v) = call(&a, "GET", &format!("{id}?refresh=true"), t).await;
        assert_eq!(v["cached"].as_bool(), Some(false));
        assert_eq!(fake.identity_asks.load(Ordering::SeqCst), 4);
        // an engine error is reported in the body, not as a failure
        let (code, v) = call(&a, "GET", "/api/v1/devices/Site 001/BOOM/identity", t).await;
        assert_eq!(
            (code, v["connected"].as_bool(), v["error"].as_str()),
            (StatusCode::OK, Some(true), Some("the identity request timed out"))
        );
    }

    #[test]
    fn a_viewer_may_not_refresh_the_identity() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let fake = Arc::new(FakePoller::default());
            let auth = Auth::new(None, &[spec("v", Role::Viewer, "V")], env(&[("V", "vtok")])).unwrap();
            let a = router(fake, auth);
            let id = format!("/api/v1/devices/{DEV}/identity");
            assert_eq!(call(&a, "GET", &id, Some("vtok")).await.0, StatusCode::OK);
            assert_eq!(call(&a, "GET", &format!("{id}?refresh=true"), Some("vtok")).await.0, StatusCode::FORBIDDEN);
        });
    }

    #[tokio::test]
    async fn health_and_metrics_are_open() {
        let (a, _) = app();
        assert_eq!(call(&a, "GET", "/health", None).await.1["status"], "ok");
        let (code, body) = call(&a, "GET", "/metrics", None).await;
        assert_eq!(code, StatusCode::OK);
        assert!(body.as_str().unwrap().contains("poll_requests_total"));
    }

    #[tokio::test]
    async fn token_required() {
        let (a, _) = app();
        for (m, p) in [
            ("GET", "/channels".to_string()),
            ("GET", format!("/devices/{DEV}")),
            ("GET", format!("/devices/{DEV}/values")),
            ("POST", format!("/devices/{DEV}/read-once")),
            ("POST", "/reload".to_string()),
        ] {
            let (code, body) = call(&a, m, &p, None).await;
            assert_eq!(code, StatusCode::UNAUTHORIZED, "{m} {p}");
            assert_eq!(body["detail"], "missing or bad bearer token");
            assert_eq!(call(&a, m, &p, Some("wrong")).await.0, StatusCode::UNAUTHORIZED);
            assert_eq!(call(&a, m, &p, Some("s3cret")).await.0, StatusCode::OK, "{m} {p}");
        }
    }

    #[tokio::test]
    async fn device_routes_with_slash_and_spaces() {
        let (a, fake) = app();
        let t = Some("s3cret");
        assert_eq!(call(&a, "GET", &format!("/devices/{DEV}"), t).await.1["id"], DEV);
        assert_eq!(call(&a, "GET", &format!("/devices/{DEV}/values"), t).await.1["FLOW_1"]["value"], 1.5);
        assert_eq!(call(&a, "POST", &format!("/devices/{DEV}/read-once"), t).await.1["FLOW_1"]["value"], 2.0);
        assert_eq!(call(&a, "POST", "/reload", t).await.1["restarted"][0], "X");
        assert_eq!(fake.reloads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn unknown_device_404() {
        let (a, _) = app();
        let t = Some("s3cret");
        let (code, body) = call(&a, "GET", "/devices/NOPE/X", t).await;
        assert_eq!((code, body["detail"].as_str().unwrap()), (StatusCode::NOT_FOUND, "unknown device 'NOPE/X'"));
        assert_eq!(call(&a, "GET", "/devices/NOPE/X/values", t).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&a, "POST", "/devices/NOPE/X/read-once", t).await.0, StatusCode::NOT_FOUND);
        assert_eq!(call(&a, "GET", "/nothing", t).await.0, StatusCode::NOT_FOUND);
    }

    #[test]
    fn no_token_on_public_bind_refused() {
        let open = Auth::default();
        assert!(check_bind("192.0.2.11", &open, "OPENCAP_NO_TOKEN").is_err());
        assert!(check_bind("127.0.0.1", &open, "X").is_ok());
        assert!(check_bind("localhost", &open, "X").is_ok());
        assert!(check_bind("::1", &open, "X").is_ok());
        assert!(check_bind("192.0.2.11", &Auth::single("t"), "X").is_ok());
        let named = Auth::new(None, &[spec("ops", Role::Admin, "T")], env(&[("T", "x")])).unwrap();
        assert!(check_bind("192.0.2.11", &named, "X").is_ok());
    }

    #[tokio::test]
    async fn no_token_is_read_only_and_loopback_only() {
        let fake = Arc::new(FakePoller::default());
        let a = router(fake.clone(), Auth::default());
        for host in ["127.0.0.1:8080", "localhost:8080", "[::1]:8080", "LOCALHOST"] {
            assert_eq!(call_host(&a, "GET", "/channels", None, host).await.0, StatusCode::OK, "{host}");
        }
        // exactly Python's LOOPBACK_HOSTS: other 127/8 names and look-alikes are refused
        for host in ["127.0.0.2:8080", "localhost.evil.example", "0.0.0.0:8080"] {
            assert_eq!(call_host(&a, "GET", "/channels", None, host).await.0, StatusCode::FORBIDDEN, "{host}");
        }
        // DNS rebinding: a foreign page reaching the loopback API sends its own host name
        let (code, body) = call_host(&a, "GET", "/channels", None, "evil.example:8080").await;
        assert_eq!(code, StatusCode::FORBIDDEN);
        assert_eq!(body["detail"], "no API token is configured: only requests to localhost are answered");
        for (m, p) in [("POST", "/reload".to_string()), ("POST", format!("/devices/{DEV}/read-once"))] {
            let (code, body) = call(&a, m, &p, None).await;
            assert_eq!(code, StatusCode::FORBIDDEN, "{p}");
            assert!(body["detail"]
                .as_str()
                .unwrap()
                .starts_with("no API token is configured, so the API is read-only"));
        }
        assert_eq!(fake.reloads.load(Ordering::SeqCst), 0);
        assert_eq!(call_host(&a, "GET", "/health", None, "evil.example").await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn named_tokens_and_roles() {
        let auth = Auth::new(
            Some("legacy-secret".into()),
            &[spec("ops", Role::Admin, "OPS"), spec("wall", Role::Viewer, "WALL")],
            env(&[("OPS", "ops-secret"), ("WALL", "wall-secret")]),
        )
        .unwrap();
        let fake = Arc::new(FakePoller::default());
        let a = router(fake.clone(), auth);
        for t in ["legacy-secret", "ops-secret", "wall-secret"] {
            assert_eq!(call(&a, "GET", "/channels", Some(t)).await.0, StatusCode::OK, "{t}");
        }
        let (code, body) = call(&a, "POST", "/reload", Some("wall-secret")).await;
        assert_eq!(
            (code, body["detail"].as_str().unwrap()),
            (StatusCode::FORBIDDEN, "token 'wall' has role viewer: read-only")
        );
        assert_eq!(
            call(&a, "POST", &format!("/devices/{DEV}/read-once"), Some("wall-secret")).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(call(&a, "POST", "/reload", Some("ops-secret")).await.0, StatusCode::OK);
        assert_eq!(call(&a, "POST", "/reload", Some("legacy-secret")).await.0, StatusCode::OK);
        assert_eq!(fake.reloads.load(Ordering::SeqCst), 2);
        let resp = send(&a, "GET", "/channels", Some("nope"), "127.0.0.1").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(resp.headers()[header::WWW_AUTHENTICATE], "Bearer");
        // with tokens configured, any Host is answered (the token is the protection)
        assert_eq!(call_host(&a, "GET", "/channels", Some("wall-secret"), "192.0.2.30:8080").await.0, StatusCode::OK);
    }

    async fn send_body(app: &Router, path: &str, token: Option<&str>, body: Body, length: Option<usize>) -> Response {
        let mut req = Request::builder().method("POST").uri(path).header("Host", "127.0.0.1");
        if let Some(t) = token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        if let Some(n) = length {
            req = req.header("Content-Length", n.to_string());
        }
        app.clone().oneshot(req.body(body).unwrap()).await.unwrap()
    }

    #[tokio::test]
    async fn auth_before_body_and_body_cap() {
        let (a, fake) = app();
        // a malformed body from an unauthenticated caller: 401, the body is never read
        let resp = send_body(&a, "/reload", None, Body::from("{not json"), Some(9)).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        // even a huge one: 401 before the size check, as in Python
        let resp = send_body(&a, "/reload", Some("wrong"), Body::empty(), Some(5 * MAX_BODY)).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        // authenticated, Content-Length over the cap: 413 at once
        let resp = send_body(&a, "/reload", Some("s3cret"), Body::empty(), Some(MAX_BODY + 1)).await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        // chunked (no Content-Length) past the cap: counted while read, 413
        let chunks: Vec<Result<Vec<u8>, std::io::Error>> = (0..17).map(|_| Ok(vec![b'x'; 64 * 1024])).collect();
        let stream = futures_util::stream::iter(chunks);
        let resp = send_body(&a, "/reload", Some("s3cret"), Body::from_stream(stream), None).await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["detail"],
            "request body larger than 1048576 bytes"
        );
        assert_eq!(fake.reloads.load(Ordering::SeqCst), 0);
        // a small body is fine
        let resp = send_body(&a, "/reload", Some("s3cret"), Body::from("{}"), Some(2)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        // unknown paths need a token too; open paths do not
        assert_eq!(call(&a, "GET", "/nothing", None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(call(&a, "GET", "/api/v1/auth-info", None).await.0, StatusCode::OK);
        assert_eq!(call(&a, "GET", "/api/v1/nothing", None).await.0, StatusCode::UNAUTHORIZED);
        assert!(is_open_path("/ui/app.js") && !is_open_path("/uix") && !is_open_path("/channels"));
    }

    #[tokio::test(start_paused = true)]
    async fn refused_bodies_are_drained_within_bounds() {
        let (a, _) = app();
        // the 413 closes the connection: the rest of the body cannot be skipped
        let resp = send_body(&a, "/reload", Some("s3cret"), Body::empty(), Some(MAX_BODY + 1)).await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(resp.headers()[header::CONNECTION], "close");
        // a client that stops sending mid-body does not hold the request past DRAIN_TIME
        let stalled = futures_util::stream::iter(vec![Ok::<_, std::io::Error>(vec![b'x'; MAX_BODY + 1])])
            .chain(futures_util::stream::pending());
        let started = tokio::time::Instant::now();
        let resp = send_body(&a, "/reload", Some("s3cret"), Body::from_stream(stalled), None).await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(started.elapsed() >= DRAIN_TIME && started.elapsed() < DRAIN_TIME * 2, "{:?}", started.elapsed());
        // declared larger than DRAIN_MAX: refused without reading a byte (the stream never ends)
        let endless = futures_util::stream::pending::<Result<Vec<u8>, std::io::Error>>();
        let started = tokio::time::Instant::now();
        let declared = usize::try_from(DRAIN_MAX).unwrap() + 1;
        let resp = send_body(&a, "/reload", Some("s3cret"), Body::from_stream(endless), Some(declared)).await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn open_paths_and_options_take_no_body() {
        let (a, _) = app();
        let req = |method: &str, path: &str, body: Body, length: Option<usize>| {
            let mut r = Request::builder().method(method).uri(path).header("Host", "127.0.0.1");
            if let Some(n) = length {
                r = r.header("Content-Length", n.to_string());
            }
            r.body(body).unwrap()
        };
        assert_eq!(
            a.clone().oneshot(req("GET", "/health", Body::empty(), None)).await.unwrap().status(),
            StatusCode::OK
        );
        assert_eq!(
            a.clone().oneshot(req("GET", "/health", Body::empty(), Some(0))).await.unwrap().status(),
            StatusCode::OK
        );
        // a body on an open path or OPTIONS is refused at once and never read: the stream
        // below never ends, so reading it would hang (the clock is paused)
        for (method, path, length) in
            [("GET", "/health", Some(5)), ("GET", "/metrics", None), ("OPTIONS", "/reload", Some(3))]
        {
            let endless = futures_util::stream::pending::<Result<Vec<u8>, std::io::Error>>();
            let started = tokio::time::Instant::now();
            let resp = a.clone().oneshot(req(method, path, Body::from_stream(endless), length)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE, "{method} {path}");
            assert_eq!(resp.headers()[header::CONNECTION], "close");
            assert_eq!(started.elapsed(), Duration::ZERO);
        }
    }

    #[test]
    fn token_set_up_errors_match_python() {
        let e = Auth::new(None, &[spec("ops", Role::Admin, "UNSET")], env(&[])).unwrap_err();
        assert_eq!(e, "api.tokens[0] 'ops': env var UNSET is not set");
        let e = Auth::new(None, &[spec("ops", Role::Admin, "EMPTY")], env(&[("EMPTY", "")])).unwrap_err();
        assert!(e.contains("is not set"), "{e}");
        let e = Auth::new(Some("same".into()), &[spec("ops", Role::Admin, "A")], env(&[("A", "same")])).unwrap_err();
        assert_eq!(e, "api tokens: two tokens have the same secret; give each its own");
        assert!(Auth::new(Some(String::new()), &[], env(&[])).unwrap().is_open());
    }

    /// RFC 0002 (D-167): a principal is its token name, so a name is never shared; the operator role reads
    /// like a viewer and cannot change anything today.
    #[tokio::test]
    async fn token_names_are_unique_and_the_operator_role_is_read_only() {
        let two = [spec("ops", Role::Admin, "A"), spec("ops", Role::Operator, "B")];
        let e = Auth::new(None, &two, env(&[("A", "x"), ("B", "y")])).unwrap_err();
        assert_eq!(e, "api tokens: two tokens are named 'ops'; each needs its own name");
        let e =
            Auth::new(Some("legacy".into()), &[spec("default", Role::Viewer, "A")], env(&[("A", "x")])).unwrap_err();
        assert!(e.contains("named 'default'"), "the legacy token is called default: {e}");
        let auth = Auth::new(
            None,
            &[spec("ops", Role::Admin, "OPS"), spec("op", Role::Operator, "OP")],
            env(&[("OPS", "adm"), ("OP", "opr")]),
        )
        .unwrap();
        let a = router(Arc::new(FakePoller::default()), auth);
        let (st, who) = call(&a, "GET", "/api/v1/whoami", Some("opr")).await;
        assert_eq!(
            (st, who["role"].clone(), who["config_writable"].clone()),
            (StatusCode::OK, json!("operator"), json!(false))
        );
        assert_eq!(call(&a, "GET", "/api/v1/status", Some("opr")).await.0, StatusCode::OK, "an operator reads");
        let (st, v) = call(&a, "POST", "/api/v1/reload", Some("opr")).await;
        assert_eq!(
            (st, v["detail"].clone()),
            (StatusCode::FORBIDDEN, json!("token 'op' has role operator: read-only"))
        );
        assert_eq!(call(&a, "POST", "/api/v1/reload", Some("adm")).await.0, StatusCode::OK);
    }

    #[test]
    fn host_names() {
        assert_eq!(host_name("[::1]:8080"), "::1");
        assert_eq!(host_name("localhost:8080"), "localhost");
        assert_eq!(host_name(" 127.0.0.1 "), "127.0.0.1");
        assert_eq!(host_name("::1"), "::1");
        assert_eq!(host_name(""), "");
    }

    #[tokio::test]
    async fn readiness_about_and_support() {
        let (a, fake) = app();
        for open in ["/health/live", "/health/ready", "/api/v1/about"] {
            assert!(is_open_path(open), "{open}");
        }
        let (code, body) = call(&a, "GET", "/health/ready", None).await;
        assert_eq!(
            (code, body["ready"].clone(), body["waiting"].clone()),
            (StatusCode::SERVICE_UNAVAILABLE, json!(false), json!([DEV]))
        );
        assert_eq!(call(&a, "GET", "/health/live", None).await.1, json!({"status": "live"}));
        assert_eq!(call(&a, "GET", "/api/v1/about", None).await.1["engine"], "rust", "open, no token");
        assert_eq!(call(&a, "GET", "/api/v1/support", None).await.0, StatusCode::UNAUTHORIZED, "viewer, not open");
        assert_eq!(call(&a, "GET", "/api/v1/support", Some("s3cret")).await.1["config_revision"], "0123456789abcdef");
        fake.reloads.fetch_add(1, Ordering::SeqCst);
        assert_eq!(call(&a, "GET", "/health/ready", None).await.0, StatusCode::OK);
    }

    /// docs/spec/derived-tags.md: the derived routes, over HTTP (roles, preconditions, audit, 422 locations, merge patch).
    #[tokio::test]
    async fn derived_routes_read_write_audit_and_refuse_what_the_loader_refuses() {
        let d = std::env::temp_dir().join(format!("opencap-api-derived-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let project = json!({"version": 2, "revision": 1, "name": "p", "channels": [{"name": "Plant A", "devices": [
            {"id": "Plant A/PLC1", "channel": "Plant A", "name": "PLC1", "driver": "simulator", "host": "192.0.2.1",
             "port": 502, "tags": [{"name": "FLOW_1", "address": "1", "dtype": "int16"}]}]}]});
        std::fs::write(d.join("project.json"), serde_json::to_string_pretty(&project).unwrap()).unwrap();
        std::fs::write(d.join("node.yaml"), "instance: t\n").unwrap();
        let auth = Auth::new(
            None,
            &[spec("ops", Role::Admin, "OPS"), spec("wall", Role::Viewer, "WALL")],
            env(&[("OPS", "adm"), ("WALL", "view")]),
        )
        .unwrap();
        let a = router_with_audit(Arc::new(FakePoller::default()), auth, Some(d.clone()), Some(d.join("audit.jsonl")));
        let send = |method: &'static str, path: String, token: &'static str, im: Option<String>, body: String| {
            let a = a.clone();
            async move {
                let mut req = Request::builder()
                    .method(method)
                    .uri(path)
                    .header("Host", "127.0.0.1")
                    .header("Authorization", format!("Bearer {token}"))
                    .header("Content-Type", "application/json");
                if let Some(im) = im {
                    req = req.header("If-Match", im);
                }
                let resp = a.oneshot(req.body(Body::from(body)).unwrap()).await.unwrap();
                let st = resp.status();
                let location = resp.headers().get("location").and_then(|v| v.to_str().ok()).map(str::to_string);
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
                (st, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null), location)
            }
        };
        let rev_now = || async {
            call(&a, "GET", "/api/v1/project/status", Some("view")).await.1["revision"].as_str().unwrap().to_string()
        };
        let tag = |id: &str, path: &str, input: &str| json!({"id": id, "path": path, "dtype": "float64", "inputs": {"a": input}, "expression": "a * 2"});
        let (st, list, _) = send("GET", "/api/v1/derived".into(), "view", None, String::new()).await;
        assert_eq!((st, list["derived"].clone(), list["supported"].clone()), (StatusCode::OK, json!([]), json!(true)));
        let rev = rev_now().await;
        let body = tag("twice", "Derived/Calc/TWICE", "Plant A/PLC1/FLOW_1").to_string();
        assert_eq!(
            send("POST", "/api/v1/derived".into(), "view", Some(rev.clone()), body.clone()).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send("POST", "/api/v1/derived".into(), "adm", None, body.clone()).await.0,
            StatusCode::PRECONDITION_REQUIRED
        );
        assert_eq!(
            send("POST", "/api/v1/derived".into(), "adm", Some("0000".into()), body.clone()).await.0,
            StatusCode::PRECONDITION_FAILED
        );
        let bad = tag("bad", "Derived/Calc/BAD", "Plant A/PLC1/NOPE").to_string();
        let (st, e, _) = send("POST", "/api/v1/derived".into(), "adm", Some(rev.clone()), bad).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(e["detail"][0]["loc"], json!(["derived", "bad", "inputs", "a"]), "{e}");
        let (st, w, loc) = send("POST", "/api/v1/derived".into(), "adm", Some(rev.clone()), body.clone()).await;
        assert_eq!(
            (st, loc.as_deref(), w["action"].clone()),
            (StatusCode::CREATED, Some("/api/v1/derived/twice"), json!("derived.create"))
        );
        assert_eq!(
            send("POST", "/api/v1/derived".into(), "adm", Some(rev_now().await), body).await.0,
            StatusCode::CONFLICT
        );
        let (st, got, _) = send("GET", "/api/v1/derived/twice".into(), "view", None, String::new()).await;
        assert_eq!((st, got["path"].clone()), (StatusCode::OK, json!("Derived/Calc/TWICE")));
        assert_eq!(
            send("GET", "/api/v1/derived/nope".into(), "view", None, String::new()).await.0,
            StatusCode::NOT_FOUND
        );
        // a merge patch
        let (st, _, _) = send(
            "PATCH",
            "/api/v1/derived/twice".into(),
            "adm",
            Some(rev_now().await),
            json!({"expression": "a * 3", "unit": "x"}).to_string(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (_, got, _) = send("GET", "/api/v1/derived/twice".into(), "view", None, String::new()).await;
        assert_eq!((got["expression"].clone(), got["unit"].clone()), (json!("a * 3"), json!("x")));
        // the rest of the project is as it was, and the audit log has the changes
        let file: Value = serde_json::from_str(&std::fs::read_to_string(d.join("project.json")).unwrap()).unwrap();
        assert_eq!(file["channels"], project["channels"]);
        let audit = std::fs::read_to_string(d.join("audit.jsonl")).unwrap();
        assert!(audit.contains("derived.create") && audit.contains("derived.update"), "{audit}");
        let (st, _, _) =
            send("DELETE", "/api/v1/derived/twice".into(), "adm", Some(rev_now().await), String::new()).await;
        assert_eq!(st, StatusCode::OK);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// D-601: `POST /api/v1/derived/{id}/reset-total` over HTTP: admin only, no `If-Match` (the project is not changed), a body of
    /// nothing, `{}` or `{"value": n}`, the status of each refusal, and the audit record.
    #[tokio::test]
    async fn the_reset_of_a_total_is_an_admin_action_with_an_audit_record_and_its_own_refusals() {
        let d = std::env::temp_dir().join(format!("opencap-api-reset-total-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("project.json"), r#"{"version": 2, "channels": []}"#).unwrap();
        std::fs::write(d.join("node.yaml"), "instance: t\n").unwrap();
        let auth = Auth::new(
            None,
            &[spec("ops", Role::Admin, "OPS"), spec("wall", Role::Viewer, "WALL")],
            env(&[("OPS", "adm"), ("WALL", "view")]),
        )
        .unwrap();
        let a = router_with_audit(Arc::new(FakePoller::default()), auth, Some(d.clone()), Some(d.join("audit.jsonl")));
        let post = |token: &'static str, id: &str, body: Option<&str>| {
            let a = a.clone();
            let path = format!("/api/v1/derived/{id}/reset-total");
            let body = body.map(str::to_string);
            async move {
                let mut req = Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("Host", "127.0.0.1")
                    .header("Authorization", format!("Bearer {token}"));
                let payload = match body {
                    Some(b) => {
                        req = req.header("Content-Type", "application/json");
                        Body::from(b)
                    }
                    None => Body::empty(),
                };
                let resp = a.oneshot(req.body(payload).unwrap()).await.unwrap();
                let st = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
                (st, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
            }
        };
        // a viewer cannot; the audit log has nothing yet
        assert_eq!(post("view", "total", None).await.0, StatusCode::FORBIDDEN);
        assert!(!d.join("audit.jsonl").exists() || std::fs::read_to_string(d.join("audit.jsonl")).unwrap().is_empty());
        // no body, an empty object and a whitespace body are a reset to 0, without an If-Match
        for body in [None, Some("{}"), Some("  \n")] {
            let (st, v) = post("adm", "total", body).await;
            assert_eq!(st, StatusCode::OK, "{body:?}: {v}");
            assert_eq!(
                (v["id"].clone(), v["value"].clone(), v["previous"].clone()),
                (json!("total"), json!(0.0), json!(12.5))
            );
        }
        // a value
        let (st, v) = post("adm", "total", Some(r#"{"value": 250.5}"#)).await;
        assert_eq!((st, v["value"].clone(), v["saved"].clone()), (StatusCode::OK, json!(250.5), json!(true)));
        let (st, v) = post("adm", "total", Some(r#"{"value": -3}"#)).await;
        assert_eq!((st, v["value"].clone()), (StatusCode::OK, json!(-3.0)), "a negative preset is a number");
        // the record: who, what, the previous total and the new one
        let audit = std::fs::read_to_string(d.join("audit.jsonl")).unwrap();
        let lines: Vec<Value> = audit.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 5, "{audit}");
        let last = &lines[4];
        assert_eq!(
            (last["action"].clone(), last["target"].clone()),
            (json!("derived.reset_total"), json!("total")),
            "{last}"
        );
        assert!(last.to_string().contains("12.5") && last.to_string().contains("ops"), "{last}");
        // what is refused, and how
        for (body, what) in [
            (r#"{"value": "5"}"#, "a string"),
            (r#"{"value": null}"#, "null"),
            (r#"{"value": true}"#, "a bool"),
            (r#"{"value": 1e999}"#, "an overflow"),
            (r#"{"total": 5}"#, "another field"),
            (r#"[1]"#, "an array"),
            (r#"{"value": "#, "invalid JSON"),
        ] {
            let (st, v) = post("adm", "total", Some(body)).await;
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{what}: {v}");
            assert!(v["detail"][0]["loc"].as_array().is_some_and(|l| l[0] == "body"), "{what}: {v}");
        }
        assert_eq!(post("adm", "nope", None).await.0, StatusCode::NOT_FOUND);
        let (st, v) = post("adm", "calc", None).await;
        assert_eq!(
            (st, v["detail"].as_str().unwrap_or_default().contains("not a totalizer")),
            (StatusCode::CONFLICT, true),
            "{v}"
        );
        let (st, v) = post("adm", "stuck", None).await;
        assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(v["detail"].as_str().unwrap().contains("could not be written"), "{v}");
        // nothing was recorded for any of the refusals
        let audit = std::fs::read_to_string(d.join("audit.jsonl")).unwrap();
        assert_eq!(audit.lines().count(), 5, "{audit}");
        // the audit log cannot be written: nothing is done and the answer says so (the record comes first)
        std::fs::remove_file(d.join("audit.jsonl")).unwrap();
        std::fs::create_dir(d.join("audit.jsonl")).unwrap();
        let (st, v) = post("adm", "total", None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
        assert!(v["detail"].as_str().unwrap().contains("nothing was done"), "{v}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The reset of a total acts on this node's own state, so a standby (which copies the project) takes it; every other change
    /// of a derived tag is a project edit.
    #[test]
    fn a_reset_of_a_total_is_not_a_project_edit() {
        let post = Method::POST;
        assert!(!is_project_edit(&post, "/api/v1/derived/total/reset-total"));
        assert!(!is_project_edit(&post, "/api/v1/derived/_preview"));
        assert!(is_project_edit(&post, "/api/v1/derived"));
        assert!(is_project_edit(&Method::PUT, "/api/v1/derived/total"));
        assert!(is_project_edit(&Method::DELETE, "/api/v1/derived/total"));
        assert!(is_project_edit(&Method::PATCH, "/api/v1/derived/total"));
    }

    /// RFC 0006: the streams routes are the one part of a project v2 the API changes.
    #[tokio::test]
    async fn streams_routes_read_write_audit_and_leave_the_rest_of_a_v2_project_alone() {
        let d = std::env::temp_dir().join(format!("opencap-api-streams-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let project = json!({"version": 2, "revision": 1, "name": "p", "channels": [{"name": "Plant A", "devices": [
            {"id": "Plant A/PLC1", "channel": "Plant A", "name": "PLC1", "driver": "simulator", "host": "192.0.2.1",
             "port": 502, "tags": [{"name": "FLOW_1", "address": "1", "dtype": "int16"}]}]}]});
        std::fs::write(d.join("project.json"), serde_json::to_string_pretty(&project).unwrap()).unwrap();
        std::fs::write(
            d.join("node.yaml"),
            "instance: t\nconnections:\n  historian: {type: mqtt, host: 192.0.2.30, port: 8883, tls: true, password_env: HISTORIAN_PASSWORD}\nstreams:\n  max_streams: 2\n",
        )
        .unwrap();
        let auth = Auth::new(
            None,
            &[spec("ops", Role::Admin, "OPS"), spec("wall", Role::Viewer, "WALL")],
            env(&[("OPS", "adm"), ("WALL", "view")]),
        )
        .unwrap();
        let a = router_with_audit(Arc::new(FakePoller::default()), auth, Some(d.clone()), Some(d.join("audit.jsonl")));
        let send_body = |method: &'static str, path: String, token: &'static str, im: Option<String>, body: String| {
            let a = a.clone();
            async move {
                let mut req = Request::builder()
                    .method(method)
                    .uri(path)
                    .header("Host", "127.0.0.1")
                    .header("Authorization", format!("Bearer {token}"))
                    .header("Content-Type", "application/json");
                if let Some(im) = im {
                    req = req.header("If-Match", im);
                }
                let resp = a.oneshot(req.body(Body::from(body)).unwrap()).await.unwrap();
                let st = resp.status();
                let h = |n: &str| resp.headers().get(n).and_then(|v| v.to_str().ok()).map(str::to_string);
                let (etag, location) = (h("etag"), h("location"));
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
                (st, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null), etag, location)
            }
        };
        let stream = |id: &str, conn: &str| {
            json!({"id": id, "select": {"include": ["Plant A/**"]}, "trigger": {"kind": "on_change"},
                   "shape": {"kind": "template", "template": "{\"v\": {{value}}}"},
                   "sink": {"type": "mqtt", "connection": conn, "topic": "plant/{{device.name}}"}})
        };
        let rev_now = || async {
            call(&a, "GET", "/api/v1/project/status", Some("view")).await.1["revision"].as_str().unwrap().to_string()
        };

        // reads: any token; empty list with the revision as ETag
        let (st, list, etag, _) = send_body("GET", "/api/v1/streams".into(), "view", None, String::new()).await;
        assert_eq!((st, list["streams"].clone(), list["supported"].clone()), (StatusCode::OK, json!([]), json!(true)));
        let rev = rev_now().await;
        assert_eq!(etag, Some(format!("\"{rev}\"")));
        // connections: names, types, nothing else
        let (st, c, _, _) = send_body("GET", "/api/v1/connections".into(), "view", None, String::new()).await;
        assert_eq!(
            (st, c["connections"].clone()),
            (StatusCode::OK, json!([{"name": "historian", "type": "mqtt", "used_by": []}]))
        );
        assert!(!c.to_string().contains("192.0.2.30") && !c.to_string().contains("HISTORIAN_PASSWORD"), "{c}");

        // who may write, and the preconditions
        let body = stream("plant-a", "historian").to_string();
        let post =
            |im: Option<String>, tok: &'static str, b: String| send_body("POST", "/api/v1/streams".into(), tok, im, b);
        assert_eq!(post(Some(rev.clone()), "view", body.clone()).await.0, StatusCode::FORBIDDEN);
        assert_eq!(post(None, "adm", body.clone()).await.0, StatusCode::PRECONDITION_REQUIRED);
        assert_eq!(post(Some("old".into()), "adm", body.clone()).await.0, StatusCode::PRECONDITION_FAILED);
        assert_eq!(post(Some(rev.clone()), "adm", "{".into()).await.0, StatusCode::UNPROCESSABLE_ENTITY);

        // 422 names the field; nothing is written
        let mut low = stream("fast", "historian");
        low["trigger"] = json!({"kind": "interval", "every_ms": 10});
        let (st, e, _, _) = post(Some(rev.clone()), "adm", low.to_string()).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{e}");
        assert_eq!(e["detail"][0]["loc"], json!(["streams", "fast", "trigger", "every_ms"]), "{e}");
        let (st, e, _, _) = post(Some(rev.clone()), "adm", stream("lost", "nowhere").to_string()).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{e}");
        assert_eq!(e["detail"][0]["loc"], json!(["streams", "lost", "sink", "connection"]), "{e}");
        assert!(e["message"].as_str().unwrap().contains("known: historian"), "{e}");
        let (st, e, _, _) = post(Some(rev.clone()), "adm", json!({"id": "x", "bogus": 1}).to_string()).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{e}");
        assert_eq!(rev_now().await, rev, "a refused change writes nothing");

        // create, read back, the duplicate
        let (st, made, etag, loc) = post(Some(rev.clone()), "adm", body.clone()).await;
        assert_eq!(st, StatusCode::CREATED, "{made}");
        let rev2 = made["revision"].as_str().unwrap().to_string();
        assert_eq!(
            (made["action"].clone(), made["target"].clone(), made["files"].clone()),
            (json!("stream.create"), json!("plant-a"), json!(["project.json"]))
        );
        assert_eq!((etag, loc.as_deref()), (Some(format!("\"{rev2}\"")), Some("/api/v1/streams/plant-a")));
        assert_eq!(made["data"]["delivery"]["durable"], json!(true), "defaults are filled in");
        assert!(
            !made["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap().starts_with("stream ")),
            "a stream that runs is no warning: {made}"
        );
        assert_eq!(post(Some(rev2.clone()), "adm", body.clone()).await.0, StatusCode::CONFLICT);
        let (st, got, etag, _) = send_body("GET", "/api/v1/streams/plant-a".into(), "view", None, String::new()).await;
        assert_eq!((st, got["id"].clone(), etag), (StatusCode::OK, json!("plant-a"), Some(format!("\"{rev2}\""))));
        assert_eq!(
            send_body("GET", "/api/v1/streams/nope".into(), "view", None, String::new()).await.0,
            StatusCode::NOT_FOUND
        );
        let (_, c, _, _) = send_body("GET", "/api/v1/connections".into(), "view", None, String::new()).await;
        assert_eq!(c["connections"][0]["used_by"], json!(["plant-a"]));
        // the rest of the project is untouched, the old file is kept
        let file: Value = serde_json::from_str(&std::fs::read_to_string(d.join("project.json")).unwrap()).unwrap();
        assert_eq!(
            (file["channels"].clone(), file["streams"][0]["id"].clone()),
            (project["channels"].clone(), json!("plant-a"))
        );
        assert!(d.join("project.json.bak").exists());

        // replace: the body id is optional, a different one is refused, an unknown id is a 404 and never a create
        let mut changed = stream("plant-a", "historian");
        changed["enabled"] = json!(false);
        changed.as_object_mut().unwrap().remove("id");
        let (st, up, _, _) =
            send_body("PUT", "/api/v1/streams/plant-a".into(), "adm", Some(rev2.clone()), changed.to_string()).await;
        assert_eq!(
            (st, up["data"]["enabled"].clone(), up["action"].clone()),
            (StatusCode::OK, json!(false), json!("stream.update")),
            "{up}"
        );
        let rev3 = up["revision"].as_str().unwrap().to_string();
        let (st, e, _, _) = send_body(
            "PUT",
            "/api/v1/streams/plant-a".into(),
            "adm",
            Some(rev3.clone()),
            stream("other", "historian").to_string(),
        )
        .await;
        assert_eq!(
            (st, e["detail"][0]["loc"].clone()),
            (StatusCode::UNPROCESSABLE_ENTITY, json!(["body", "id"])),
            "{e}"
        );
        assert_eq!(
            send_body(
                "PUT",
                "/api/v1/streams/ghost".into(),
                "adm",
                Some(rev3.clone()),
                stream("ghost", "historian").to_string()
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            send_body("PUT", "/api/v1/streams/plant-a".into(), "view", Some(rev3.clone()), body.clone()).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send_body("PUT", "/api/v1/streams/plant-a".into(), "adm", Some(rev2), body.clone()).await.0,
            StatusCode::PRECONDITION_FAILED
        );

        // the node's limit (max_streams: 2) is a 422 on the second extra stream
        let (st, _, _, _) = post(Some(rev3.clone()), "adm", stream("b", "historian").to_string()).await;
        assert_eq!(st, StatusCode::CREATED);
        let rev4 = rev_now().await;
        let (st, e, _, _) = post(Some(rev4.clone()), "adm", stream("c", "historian").to_string()).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{e}");
        assert!(e["message"].as_str().unwrap().contains("max_streams"), "{e}");

        // delete
        assert_eq!(
            send_body("DELETE", "/api/v1/streams/b".into(), "adm", None, String::new()).await.0,
            StatusCode::PRECONDITION_REQUIRED
        );
        assert_eq!(
            send_body("DELETE", "/api/v1/streams/b".into(), "view", Some(rev4.clone()), String::new()).await.0,
            StatusCode::FORBIDDEN
        );
        let (st, del, _, _) =
            send_body("DELETE", "/api/v1/streams/b".into(), "adm", Some(rev4.clone()), String::new()).await;
        assert_eq!((st, del["action"].clone()), (StatusCode::OK, json!("stream.delete")), "{del}");
        let rev5 = del["revision"].as_str().unwrap().to_string();
        assert_eq!(
            send_body("DELETE", "/api/v1/streams/b".into(), "adm", Some(rev5.clone()), String::new()).await.0,
            StatusCode::NOT_FOUND
        );

        // channels of a v2 project are edited in project.json and the streams stay as they are
        let (st, made, _, _) =
            send_body("POST", "/api/v1/channels".into(), "adm", Some(rev5.clone()), r#"{"name":"B"}"#.into()).await;
        assert_eq!(st, StatusCode::CREATED, "{made}");
        assert_eq!(made["files"], json!(["project.json"]));
        let file: Value = serde_json::from_str(&std::fs::read_to_string(d.join("project.json")).unwrap()).unwrap();
        assert!(file["channels"].as_array().unwrap().iter().any(|c| c["name"] == "B"), "{file}");
        assert_eq!(file["streams"].as_array().map(Vec::len), Some(1), "the streams are untouched: {file}");
        let (_, me) = call(&a, "GET", "/api/v1/whoami", Some("adm")).await;
        assert_eq!((me["config_writable"].clone(), me["streams_writable"].clone()), (json!(true), json!(true)));
        assert_eq!(me["import_writable"], json!(true), "a project v2 can be imported into (the merge)");
        let (_, me) = call(&a, "GET", "/api/v1/whoami", Some("view")).await;
        assert_eq!((me["streams_writable"].clone(), me["import_writable"].clone()), (json!(false), json!(false)));

        // the audit log has each change, with who and the old and new stream
        let audit = std::fs::read_to_string(d.join("audit.jsonl")).unwrap();
        let actions: Vec<String> = audit
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|e| e["action"].as_str().map(String::from))
            .collect();
        assert_eq!(actions, ["stream.create", "stream.update", "stream.create", "stream.delete", "channel.create"]);
        assert!(audit.contains("\"who\":\"ops\""));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// RFC 0006: the preview shows what a stream would send, with the current values, and stores nothing.
    #[tokio::test]
    async fn the_streams_preview_shows_the_payload_and_changes_nothing() {
        let d = std::env::temp_dir().join(format!("opencap-api-preview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let dev = DEV;
        let (ch, name) = dev.split_once('/').unwrap();
        let project = json!({"version": 2, "revision": 1, "name": "p", "channels": [{"name": ch, "devices": [
            {"id": dev, "channel": ch, "name": name, "driver": "simulator", "host": "192.0.2.1", "port": 502,
             "tags": [{"name": "FLOW_1", "address": "1", "dtype": "float32", "scale": {"units": "m3/h"}}]}]}]});
        std::fs::write(d.join("project.json"), serde_json::to_string_pretty(&project).unwrap()).unwrap();
        std::fs::write(d.join("node.yaml"), "instance: t\nconnections:\n  historian: {type: mqtt, host: 192.0.2.30}\n")
            .unwrap();
        let before = std::fs::read(d.join("project.json")).unwrap();
        let auth = Auth::new(
            None,
            &[spec("ops", Role::Admin, "OPS"), spec("wall", Role::Viewer, "WALL")],
            env(&[("OPS", "adm"), ("WALL", "view")]),
        )
        .unwrap();
        let a = router_with_audit(Arc::new(FakePoller::default()), auth, Some(d.clone()), Some(d.join("audit.jsonl")));
        let post = |token: &'static str, body: Value| {
            let a = a.clone();
            async move {
                let req = Request::builder()
                    .method("POST")
                    .uri("/api/v1/streams/_preview")
                    .header("Host", "127.0.0.1")
                    .header("Authorization", format!("Bearer {token}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap();
                let resp = a.oneshot(req).await.unwrap();
                let st = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
                (st, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
            }
        };
        let stream = json!({"id": "draft", "select": {"include": [format!("{dev}/*")]}, "trigger": {"kind": "on_change"},
            "shape": {"kind": "template", "template": "{\"v\":{{value}},\"u\":\"{{unit}}\"}"},
            "sink": {"type": "mqtt", "connection": "historian", "topic": "t/{{tag | slug}}"}});
        // admin only (it is a POST), like every other write route
        assert_eq!(post("view", json!({"stream": stream})).await.0, StatusCode::FORBIDDEN);
        let (st, out) = post("adm", json!({"stream": stream})).await;
        assert_eq!(st, StatusCode::OK, "{out}");
        assert_eq!((out["ok"].clone(), out["frame_source"].clone()), (json!(true), json!("live")), "{out}");
        assert_eq!(out["messages"][0]["payload"], "{\"v\":1.5,\"u\":\"m3/h\"}");
        assert_eq!(out["messages"][0]["topic"], "t/flow_1");
        // a draft with a mistake is a 200 with the error located, not an HTTP error
        let mut bad = stream.clone();
        bad["shape"]["template"] = json!("{{value | nosuch}}");
        let (st, out) = post("adm", json!({"stream": bad})).await;
        assert_eq!(
            (st, out["ok"].clone(), out["errors"][0]["stage"].clone()),
            (StatusCode::OK, json!(false), json!("shape"))
        );
        assert_eq!(out["errors"][0]["line"], json!(1));
        // a draft that does not even parse, and a supplied frame
        let (st, out) = post("adm", json!({"stream": {"id": "x", "bogus": 1}})).await;
        assert_eq!((st, out["errors"][0]["stage"].clone()), (StatusCode::OK, json!("spec")));
        let frame = json!({"samples": [{"channel": "c", "device": "d", "tag": "t", "value": 7}]});
        let (_, out) = post("adm", json!({"stream": stream, "frame": frame})).await;
        assert_eq!(out["messages"][0]["payload"], "{\"v\":7,\"u\":\"\"}");
        // no stream in the body
        assert_eq!(post("adm", json!({"nope": 1})).await.0, StatusCode::UNPROCESSABLE_ENTITY);
        // nothing was stored or audited
        assert_eq!(std::fs::read(d.join("project.json")).unwrap(), before);
        assert!(!d.join("audit.jsonl").exists() || std::fs::read_to_string(d.join("audit.jsonl")).unwrap().is_empty());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The import routes take a plant's export (several MiB); every other route keeps 1 MiB.
    #[tokio::test]
    async fn the_import_routes_have_their_own_larger_body_cap() {
        let auth = Auth::new(
            None,
            &[spec("ops", Role::Admin, "OPS"), spec("wall", Role::Viewer, "WALL")],
            env(&[("OPS", "adm"), ("WALL", "view")]),
        )
        .unwrap();
        let send = |a: &Router, path: &str, token: &'static str, len: usize, chunked: bool| {
            let a = a.clone();
            let path = path.to_string();
            async move {
                let mut req = Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("Host", "127.0.0.1")
                    .header("Authorization", format!("Bearer {token}"));
                let body = if chunked {
                    let chunks: Vec<Result<Vec<u8>, std::io::Error>> =
                        (0..len / 65536).map(|_| Ok(vec![b'x'; 65536])).collect();
                    Body::from_stream(futures_util::stream::iter(chunks))
                } else {
                    req = req.header("Content-Length", len.to_string());
                    Body::from(vec![b'x'; len])
                };
                let resp = a.oneshot(req.body(body).unwrap()).await.unwrap();
                let st = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16).await.unwrap();
                (st, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
            }
        };
        let opts = ApiOptions { import_max_bytes: Some(3 * MAX_BODY), ..Default::default() };
        let a = router_with_options(Arc::new(FakePoller::default()), auth.clone(), opts);
        // the default limit is large enough for a plant; 2 MiB gets past the 1 MiB guard (and is then judged by the
        // importer: not JSON is a 422, never a 413)
        const { assert!(DEFAULT_IMPORT_MAX >= 64 * 1024 * 1024) };
        let (st, _) = send(&a, "/api/v1/project/import?stage=true", "adm", 2 * MAX_BODY, false).await;
        assert_ne!(st, StatusCode::PAYLOAD_TOO_LARGE, "a 2 MiB import is past the 1 MiB guard");
        let (st, _) = send(&a, "/api/v1/project/import/abc/apply", "adm", 2 * MAX_BODY, true).await;
        assert_ne!(st, StatusCode::PAYLOAD_TOO_LARGE, "also chunked");
        // over the import cap: 413 naming the cap that applied and how to change it
        let (st, body) = send(&a, "/api/v1/project/import", "adm", 3 * MAX_BODY + 1, false).await;
        assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
        let msg = body["detail"].as_str().unwrap();
        assert!(msg.contains("larger than 3145728 bytes") && msg.contains("api.max_import_bytes"), "{msg}");
        let (st, body) = send(&a, "/api/v1/project/import", "adm", 4 * MAX_BODY, true).await;
        assert_eq!((st, body["detail"].as_str().unwrap().contains("3145728")), (StatusCode::PAYLOAD_TOO_LARGE, true));
        // every other route keeps 1 MiB, with the old message
        for path in
            ["/api/v1/channels", "/api/v1/streams", "/api/v1/streams/_preview", "/reload", "/api/v1/project/imports"]
        {
            let (st, body) = send(&a, path, "adm", MAX_BODY + 1, false).await;
            assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE, "{path}");
            assert_eq!(body["detail"], "request body larger than 1048576 bytes", "{path}");
        }
        // a viewer cannot use the larger cap: the role is refused before any body is read
        let (st, _) = send(&a, "/api/v1/project/import", "view", 2 * MAX_BODY, false).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
    }

    /// A plant's export is bigger than axum's own 2 MiB extractor default: a 7.2 MiB KEPServerEX project got "Failed to
    /// buffer the request body: length limit exceeded" from the handler although the guard allowed it.
    #[tokio::test]
    async fn a_plant_sized_import_gets_past_the_extractor_limit() {
        let d = std::env::temp_dir().join(format!("opencap-api-bigimport-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("node.yaml"), "instance: t\n").unwrap();
        std::fs::write(d.join("project.json"), r#"{"version": 2, "channels": []}"#).unwrap();
        let auth = Auth::new(None, &[spec("ops", Role::Admin, "OPS")], env(&[("OPS", "adm")])).unwrap();
        let a = router_with_audit(Arc::new(FakePoller::default()), auth, Some(d.clone()), Some(d.join("audit.jsonl")));
        // valid JSON, 7.5 MiB: one long string inside an object
        let mut body = br#"{"junk": ""#.to_vec();
        body.resize(body.len() + 7 * 1024 * 1024 + 512 * 1024, b'x');
        body.extend_from_slice(br#""}"#);
        for path in ["/api/v1/project/import?stage=true", "/api/v1/project/import"] {
            let req = Request::builder()
                .method("POST")
                .uri(path)
                .header("Host", "127.0.0.1")
                .header("Authorization", "Bearer adm")
                .header("Content-Type", "application/json")
                .body(Body::from(body.clone()))
                .unwrap();
            let resp = a.clone().oneshot(req).await.unwrap();
            let st = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
            let text = String::from_utf8_lossy(&bytes).to_string();
            assert!(!text.contains("buffer the request body"), "{path}: {st} {text}");
            assert_ne!(st, StatusCode::PAYLOAD_TOO_LARGE, "{path}: {text}");
            assert_eq!(
                st,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{path}: reached the importer, which says this is no project: {text}"
            );
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The KEP import wizard's API: upload, review, apply with the reload, discard.
    #[tokio::test]
    async fn the_staged_import_api() {
        let d = std::env::temp_dir().join(format!("opencap-api-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("node.yaml"), "instance: t\n").unwrap();
        std::fs::write(d.join("project.json"), r#"{"version": 2, "channels": []}"#).unwrap();
        let sample = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/fixtures/project_sample.json"),
        )
        .unwrap();
        let auth = Auth::new(
            None,
            &[spec("ops", Role::Admin, "OPS"), spec("wall", Role::Viewer, "WALL")],
            env(&[("OPS", "adm"), ("WALL", "view")]),
        )
        .unwrap();
        let fake = Arc::new(FakePoller::default());
        let a = router_with_audit(fake.clone(), auth, Some(d.clone()), Some(d.join("audit.jsonl")));
        let send = |method: &'static str, path: String, token: &'static str, im: Option<String>, body: Vec<u8>| {
            let a = a.clone();
            async move {
                let mut req = Request::builder()
                    .method(method)
                    .uri(path)
                    .header("Host", "127.0.0.1")
                    .header("Authorization", format!("Bearer {token}"));
                if let Some(im) = im {
                    req = req.header("If-Match", im);
                }
                let resp = a.oneshot(req.body(Body::from(body)).unwrap()).await.unwrap();
                let st = resp.status();
                let etag = resp.headers().get("etag").and_then(|v| v.to_str().ok()).map(str::to_string);
                let bytes = axum::body::to_bytes(resp.into_body(), 8 << 20).await.unwrap();
                (st, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null), etag)
            }
        };
        // upload: admin only; a bad file is a 422 with the reason
        assert_eq!(
            send("POST", "/api/v1/project/import?stage=true".into(), "view", None, sample.clone()).await.0,
            StatusCode::FORBIDDEN
        );
        let (st, e, _) =
            send("POST", "/api/v1/project/import?stage=true".into(), "adm", None, b"nonsense".to_vec()).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{e}");
        let (st, rep, etag) =
            send("POST", "/api/v1/project/import?stage=true&filename=plant.json".into(), "adm", None, sample.clone())
                .await;
        assert_eq!(st, StatusCode::OK, "{rep}");
        let id = rep["import_id"].as_str().unwrap().to_string();
        let rev = rep["revision"].as_str().unwrap().to_string();
        assert_eq!(
            (rep["kind"].clone(), rep["staged"].clone(), rep["applied"].clone(), rep["pending_reload"].clone()),
            (json!("kepserver"), json!(true), json!(false), json!(false))
        );
        assert_eq!(etag, Some(format!("\"{rev}\"")));
        assert_eq!(rep["import_summary"]["source"]["file"], "plant.json");
        // the report again (admin only), unknown ids
        assert_eq!(
            send("GET", format!("/api/v1/project/import/{id}"), "view", None, vec![]).await.0,
            StatusCode::FORBIDDEN
        );
        let (st, again, _) = send("GET", format!("/api/v1/project/import/{id}"), "adm", None, vec![]).await;
        assert_eq!((st, again["import_id"].clone()), (StatusCode::OK, json!(id)));
        assert_eq!(
            send("GET", "/api/v1/project/import/00000000000000000000000000000000".into(), "adm", None, vec![]).await.0,
            StatusCode::NOT_FOUND
        );
        // nothing was written
        assert_eq!(std::fs::read_to_string(d.join("project.json")).unwrap(), r#"{"version": 2, "channels": []}"#);
        // apply: If-Match, the viewer, then for real with the reload
        let apply = format!("/api/v1/project/import/{id}/apply");
        assert_eq!(send("POST", apply.clone(), "view", Some(rev.clone()), vec![]).await.0, StatusCode::FORBIDDEN);
        assert_eq!(send("POST", apply.clone(), "adm", None, vec![]).await.0, StatusCode::PRECONDITION_REQUIRED);
        assert_eq!(
            send("POST", apply.clone(), "adm", Some("old".into()), vec![]).await.0,
            StatusCode::PRECONDITION_FAILED
        );
        assert_eq!(fake.reloads.load(Ordering::SeqCst), 0);
        let (st, done, etag) = send("POST", format!("{apply}?apply=true"), "adm", Some(rev.clone()), vec![]).await;
        assert_eq!(st, StatusCode::OK, "{done}");
        assert_eq!((done["applied"].clone(), done["import_id"].clone()), (json!(true), json!(id)));
        assert_eq!(done["files"], json!(["project.json", ".import-base.json"]));
        assert!(done.get("reload").is_some() && done.get("reload_error").is_none(), "{done}");
        assert_eq!(fake.reloads.load(Ordering::SeqCst), 1);
        let new_rev = done["revision"].as_str().unwrap().to_string();
        assert_ne!(new_rev, rev);
        assert_eq!(etag, Some(format!("\"{new_rev}\"")));
        assert!(std::fs::read_to_string(d.join("project.json")).unwrap().contains("SITE MODBUS"));
        // used up
        assert_eq!(send("POST", apply, "adm", Some(new_rev), vec![]).await.0, StatusCode::NOT_FOUND);
        assert_eq!(
            send("GET", format!("/api/v1/project/import/{id}"), "adm", None, vec![]).await.0,
            StatusCode::NOT_FOUND
        );
        // discard
        let (_, rep2, _) = send("POST", "/api/v1/project/import?stage=true".into(), "adm", None, sample.clone()).await;
        let id2 = rep2["import_id"].as_str().unwrap().to_string();
        assert_eq!(
            send("DELETE", format!("/api/v1/project/import/{id2}"), "view", None, vec![]).await.0,
            StatusCode::FORBIDDEN
        );
        let (st, gone, _) = send("DELETE", format!("/api/v1/project/import/{id2}"), "adm", None, vec![]).await;
        assert_eq!((st, gone["discarded"].clone()), (StatusCode::OK, json!(id2)));
        assert_eq!(
            send("DELETE", format!("/api/v1/project/import/{id2}"), "adm", None, vec![]).await.0,
            StatusCode::NOT_FOUND
        );
        // a dry run (the default without stage) shows the report and keeps nothing; the audit has the one import
        let (st, dry, _) = send("POST", "/api/v1/project/import".into(), "adm", None, sample).await;
        assert_eq!(
            (st, dry["dry_run"].clone(), dry.get("import_id").is_none()),
            (StatusCode::OK, json!(true), true),
            "{dry}"
        );
        let audit = std::fs::read_to_string(d.join("audit.jsonl")).unwrap();
        assert_eq!(audit.lines().count(), 1);
        assert!(audit.contains("config.import_kep") && audit.contains("plant.json"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// D-412: the KEP import into a project v2 is the three-way merge, through the same routes: roles, dry run, staging,
    /// `If-Match`, the reload, `prefer`, and the recorded base.
    #[tokio::test]
    async fn the_kep_import_merges_into_a_project_v2_through_the_api() {
        let d = std::env::temp_dir().join(format!("opencap-api-import-v2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let sample = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/fixtures/project_sample.json"),
        )
        .unwrap();
        // the project made by an earlier import of the sample
        {
            use opencap_core::config::kep_import::{import_kep, write_outputs_v2};
            let src = d.join("first.json");
            std::fs::write(&src, &sample).unwrap();
            let mut r = import_kep(&src, &opencap_core::config::PollerConfig::default().defaults).unwrap();
            write_outputs_v2(&mut r, &d, &d.join("reports")).unwrap();
        }
        let auth = Auth::new(
            None,
            &[spec("ops", Role::Admin, "OPS"), spec("wall", Role::Viewer, "WALL")],
            env(&[("OPS", "adm"), ("WALL", "view")]),
        )
        .unwrap();
        let fake = Arc::new(FakePoller::default());
        let a = router_with_audit(fake.clone(), auth, Some(d.clone()), Some(d.join("audit.jsonl")));
        let send =
            |method: &'static str, path: String, token: Option<&'static str>, im: Option<String>, body: Vec<u8>| {
                let a = a.clone();
                async move {
                    let mut req = Request::builder().method(method).uri(path).header("Host", "127.0.0.1");
                    if let Some(t) = token {
                        req = req.header("Authorization", format!("Bearer {t}"));
                    }
                    if let Some(im) = im {
                        req = req.header("If-Match", im);
                    }
                    let resp = a.oneshot(req.body(Body::from(body)).unwrap()).await.unwrap();
                    let st = resp.status();
                    let bytes = axum::body::to_bytes(resp.into_body(), 8 << 20).await.unwrap();
                    (st, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
                }
            };
        let all_files = |d: &std::path::Path| -> Vec<(String, Vec<u8>)> {
            let mut v: Vec<_> = std::fs::read_dir(d)
                .unwrap()
                .flatten()
                .filter(|e| e.path().is_file())
                .map(|e| (e.file_name().to_string_lossy().to_string(), std::fs::read(e.path()).unwrap()))
                .collect();
            v.sort();
            v
        };
        // auth: no token 401, viewer 403, for every verb of the import
        for (m, p) in [
            ("POST", "/api/v1/project/import"),
            ("POST", "/api/v1/project/import?stage=true"),
            ("GET", "/api/v1/project/import/00000000000000000000000000000000"),
            ("POST", "/api/v1/project/import/00000000000000000000000000000000/apply"),
            ("DELETE", "/api/v1/project/import/00000000000000000000000000000000"),
        ] {
            assert_eq!(send(m, p.into(), None, None, sample.clone()).await.0, StatusCode::UNAUTHORIZED, "{m} {p}");
            assert_eq!(send(m, p.into(), Some("view"), None, sample.clone()).await.0, StatusCode::FORBIDDEN, "{m} {p}");
        }
        // the export changes: one device's host
        let mut next: Value = serde_json::from_slice(sample.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&sample)).unwrap();
        let changed = {
            let mut found = false;
            for ch in next["project"]["channels"].as_array_mut().unwrap() {
                for dev in ch["devices"].as_array_mut().into_iter().flatten() {
                    if !found && dev.get("servermain.DEVICE_ID_STRING").is_some() {
                        dev["servermain.DEVICE_ID_STRING"] = json!("192.0.2.222");
                        found = true;
                    }
                }
            }
            found
        };
        assert!(changed);
        let next = serde_json::to_vec(&next).unwrap();
        let before = all_files(&d);
        // a dry run: the merge report, nothing written
        let (st, dry) =
            send("POST", "/api/v1/project/import?filename=plant2.json".into(), Some("adm"), None, next.clone()).await;
        assert_eq!(st, StatusCode::OK, "{dry}");
        assert_eq!(
            (dry["format"].clone(), dry["dry_run"].clone(), dry["merge"]["base"].clone()),
            (json!("project_v2"), json!(true), json!("recorded"))
        );
        assert_eq!(dry["merge"]["summary"]["devices_changed"].as_array().unwrap().len(), 1, "{dry}");
        assert_eq!(all_files(&d), before, "a dry run writes nothing");
        // a bad prefer
        assert_eq!(
            send("POST", "/api/v1/project/import?prefer=mine".into(), Some("adm"), None, next.clone()).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        // stage, review, apply with the reload
        let (st, rep) = send("POST", "/api/v1/project/import?stage=true".into(), Some("adm"), None, next.clone()).await;
        assert_eq!(st, StatusCode::OK, "{rep}");
        let (id, rev) = (rep["import_id"].as_str().unwrap().to_string(), rep["revision"].as_str().unwrap().to_string());
        let apply = format!("/api/v1/project/import/{id}/apply");
        assert_eq!(send("POST", apply.clone(), Some("adm"), None, vec![]).await.0, StatusCode::PRECONDITION_REQUIRED);
        assert_eq!(
            send("POST", apply.clone(), Some("adm"), Some("old".into()), vec![]).await.0,
            StatusCode::PRECONDITION_FAILED
        );
        assert_eq!(fake.reloads.load(Ordering::SeqCst), 0);
        let (st, done) = send("POST", format!("{apply}?apply=true"), Some("adm"), Some(rev.clone()), vec![]).await;
        assert_eq!(st, StatusCode::OK, "{done}");
        assert_eq!(done["files"], json!(["project.json", ".import-base.json"]));
        assert_eq!(fake.reloads.load(Ordering::SeqCst), 1);
        assert_ne!(done["revision"].as_str().unwrap(), rev);
        assert!(d.join("project.json.bak").is_file());
        assert!(std::fs::read_to_string(d.join("project.json")).unwrap().contains("192.0.2.222"));
        let audit = std::fs::read_to_string(d.join("audit.jsonl")).unwrap();
        assert!(audit.contains("config.import_kep") && audit.contains("project_v2"), "{audit}");
        // the same export again is no change
        let rev2 = done["revision"].as_str().unwrap().to_string();
        let (st, again) =
            send("POST", "/api/v1/project/import?dry_run=false".into(), Some("adm"), Some(rev2.clone()), next).await;
        assert_eq!((st, again["files"].clone()), (StatusCode::OK, json!([])), "{again}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The field check route: admin only, `cycles` range, the expected values pass through, and the 404/409/422 mapping.
    #[tokio::test]
    async fn field_check_route() {
        let auth = Auth::new(
            None,
            &[spec("ops", Role::Admin, "OPS"), spec("wall", Role::Viewer, "WALL")],
            env(&[("OPS", "adm"), ("WALL", "view")]),
        )
        .unwrap();
        let a = router(Arc::new(FakePoller::default()), auth);
        let post = |path: &'static str, token: &'static str, body: &'static str| {
            let a = a.clone();
            async move {
                let req = Request::builder()
                    .method("POST")
                    .uri(path.replace(' ', "%20"))
                    .header("Host", "127.0.0.1")
                    .header("Authorization", format!("Bearer {token}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(body))
                    .unwrap();
                let resp = a.oneshot(req).await.unwrap();
                let st = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
                (st, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
            }
        };
        let url = "/api/v1/devices/Site 001/PLC/field-check";
        assert_eq!(post(url, "view", "{}").await.0, StatusCode::FORBIDDEN);
        let (st, b) = post(url, "adm", "").await;
        assert_eq!((st, b["report"]["cycles"].clone()), (StatusCode::OK, json!(10)), "{b}");
        let (_, b) = post(url, "adm", r#"{"cycles": 100, "redact_names": true}"#).await;
        assert_eq!((b["report"]["cycles"].clone(), b["report"]["redact_names"].clone()), (json!(100), json!(true)));
        assert_eq!(b["log"], json!(["pass config"]));
        for bad in [r#"{"cycles": 0}"#, r#"{"cycles": 101}"#, r#"{"cycles": "ten"}"#, r#"{"expect": 5}"#, "{"] {
            assert_eq!(post(url, "adm", bad).await.0, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        }
        let (st, b) = post(url, "adm", r#"{"expect": "bad"}"#).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
        assert!(b["detail"].as_str().unwrap().contains("row 1"), "{b}");
        assert_eq!(post("/api/v1/devices/Site 001/NOPE/field-check", "adm", "{}").await.0, StatusCode::NOT_FOUND);
        assert_eq!(post("/api/v1/devices/Site 001/NOCHECK/field-check", "adm", "{}").await.0, StatusCode::CONFLICT);
    }

    /// Browse and tag generation (API-29, TAG-09): admin only, the 409/404/422/502 mapping, `present` marking, and a
    /// generated batch that is previewed, applied once with `If-Match` and audited.
    #[tokio::test]
    async fn browse_and_generate_routes() {
        let d = std::env::temp_dir().join(format!("opencap-api-browse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("node.yaml"), "instance: t\n").unwrap();
        std::fs::write(
            d.join("project.json"),
            r#"{"version": 2, "channels": [{"name": "Site 001", "devices": [{"id": "Site 001/PLC", "channel": "Site 001", "name": "PLC", "driver": "modbus_tcp", "host": "192.0.2.1", "port": 502, "tags": [{"name": "Count", "address": "Count", "dtype": "int32"}, {"name": "R1", "address": "1", "dtype": "int16"}]}]}]}"#,
        )
        .unwrap();
        let auth = Auth::new(
            None,
            &[spec("ops", Role::Admin, "OPS"), spec("wall", Role::Viewer, "WALL")],
            env(&[("OPS", "adm"), ("WALL", "view")]),
        )
        .unwrap();
        let a = router_with_audit(Arc::new(FakePoller::default()), auth, Some(d.clone()), Some(d.join("audit.jsonl")));
        let send = |method: &'static str, path: String, token: &'static str, im: Option<String>, body: String| {
            let a = a.clone();
            async move {
                let mut req = Request::builder()
                    .method(method)
                    .uri(path.replace(' ', "%20"))
                    .header("Host", "127.0.0.1")
                    .header("Authorization", format!("Bearer {token}"))
                    .header("Content-Type", "application/json");
                if let Some(im) = im {
                    req = req.header("If-Match", im);
                }
                let resp = a.oneshot(req.body(Body::from(body)).unwrap()).await.unwrap();
                let st = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
                (st, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
            }
        };
        let get = |path: &str, token: &'static str| send("GET", path.to_string(), token, None, String::new());
        // admin only, both verbs
        assert_eq!(get("/api/v1/devices/Site 001/PLC/browse", "view").await.0, StatusCode::FORBIDDEN);
        assert_eq!(
            send("POST", "/api/v1/devices/Site 001/PLC/browse".into(), "view", None, "{}".into()).await.0,
            StatusCode::FORBIDDEN
        );
        let (st, b) = get("/api/v1/devices/Site 001/PLC/browse?depth=2&limit=7&parent=Program:Main", "adm").await;
        assert_eq!(st, StatusCode::OK, "{b}");
        assert_eq!(b["truncated"], true);
        assert_eq!(b["notes"][0], "limit 7");
        assert_eq!(b["parent"], "Program:Main");
        assert_eq!(b["nodes"][0]["kind"], "folder");
        assert_eq!(b["nodes"][1]["present"], true, "the device already has a tag at this address: {b}");
        assert_eq!(b["nodes"][1]["tag"], "Count");
        assert!(b["nodes"][2].get("present").is_none());
        let (st, b) =
            send("POST", "/api/v1/devices/Site 001/PLC/browse".into(), "adm", None, r#"{"depth": 3}"#.into()).await;
        assert_eq!((st, b["depth"].clone()), (StatusCode::OK, json!(3)));
        // the status mapping
        assert_eq!(get("/api/v1/devices/Site 001/NOPE/browse", "adm").await.0, StatusCode::NOT_FOUND);
        let (st, b) = get("/api/v1/devices/Site 001/S7/browse", "adm").await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert!(b["detail"].as_str().unwrap().contains("s7:"), "{b}");
        assert_eq!(get("/api/v1/devices/Site 001/DOWN/browse", "adm").await.0, StatusCode::BAD_GATEWAY);
        assert_eq!(
            get("/api/v1/devices/Site 001/PLC/browse?depth=99", "adm").await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(get("/api/v1/devices/Site 001/PLC/browse?limit=0", "adm").await.0, StatusCode::UNPROCESSABLE_ENTITY);
        // an unsaved device
        let (st, b) =
            send("POST", "/api/v1/devices/browse".into(), "adm", None, r#"{"device": {"driver": "x"}}"#.into()).await;
        assert_eq!((st, b["device"].clone()), (StatusCode::OK, json!("")));
        assert_eq!(
            send("POST", "/api/v1/devices/browse".into(), "adm", None, r#"{"device": {"driver": "bad"}}"#.into())
                .await
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            send("POST", "/api/v1/devices/browse".into(), "adm", None, "{}".into()).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );

        // generate: a dry run by default, nothing written
        let path = "/api/v1/devices/Site 001/PLC/tags:generate";
        let tpl = r#"{"template": {"name": "Reg{n}", "address": [{"range": {"from": 1, "to": 4}}], "dtype": "int16", "group": "G"}}"#;
        let (st, b) = send("POST", path.into(), "adm", None, tpl.into()).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        assert_eq!(b["dry_run"], true);
        assert_eq!(b["summary"]["generated"], 4);
        assert_eq!(b["summary"]["new"], 4);
        assert_eq!(b["tags"][0]["name"], "G.Reg1");
        assert_eq!(b["tags"][0]["status"], "new");
        let rev = b["revision"].as_str().unwrap().to_string();
        assert_eq!(
            call(&a, "GET", "/api/v1/devices/Site 001/PLC/tags", Some("view")).await.1["tags"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        // a viewer cannot generate; applying needs If-Match
        assert_eq!(send("POST", path.into(), "view", None, tpl.into()).await.0, StatusCode::FORBIDDEN);
        let apply = tpl.replace(r#"{"template""#, r#"{"dry_run": false, "template""#);
        assert_eq!(send("POST", path.into(), "adm", None, apply.clone()).await.0, StatusCode::PRECONDITION_REQUIRED);
        assert_eq!(
            send("POST", path.into(), "adm", Some("old".into()), apply.clone()).await.0,
            StatusCode::PRECONDITION_FAILED
        );
        let (st, b) = send("POST", path.into(), "adm", Some(rev.clone()), apply).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        assert_eq!(b["data"]["added"].as_array().unwrap().len(), 4);
        let (_, tags) = (0, call(&a, "GET", "/api/v1/devices/Site 001/PLC/tags", Some("view")).await.1);
        assert_eq!(tags["tags"].as_array().unwrap().len(), 6);
        assert!(std::fs::read_to_string(d.join("audit.jsonl")).unwrap().contains("tag.generate"));
        // browsed tags: the one the device has is a duplicate, `skip` leaves it, `fail` refuses
        let rev = b["revision"].as_str().unwrap().to_string();
        let browsed = r#"{"on_duplicate": "%", "dry_run": false, "tags": [{"name": "Count", "address": "Count", "dtype": "int32"}, {"name": "Depth", "address": "Depth", "dtype": "float32"}]}"#;
        let (st, _) = send("POST", path.into(), "adm", Some(rev.clone()), browsed.replace('%', "fail")).await;
        assert_eq!(st, StatusCode::CONFLICT);
        let (st, b) = send("POST", path.into(), "adm", Some(rev), browsed.replace('%', "skip")).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        assert_eq!((b["data"]["added"].clone(), b["data"]["skipped"].clone()), (json!(["Depth"]), json!(["Count"])));
        // bad bodies
        for body in [
            r#"{}"#,
            r#"{"template": {}, "tags": []}"#,
            r#"{"tags": []}"#,
            r#"{"template": {"name": "X"}}"#,
            r#"{"on_duplicate": "maybe", "tags": [{"name": "a", "address": "1", "dtype": "int16"}]}"#,
        ] {
            let (st, b) = send("POST", path.into(), "adm", None, body.into()).await;
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {b}");
        }
        assert_eq!(
            send("POST", "/api/v1/devices/Site 001/NOPE/tags:generate".into(), "adm", None, tpl.into()).await.0,
            StatusCode::NOT_FOUND
        );
    }
}
