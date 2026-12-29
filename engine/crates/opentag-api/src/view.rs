//! What the API asks of the running engine: [`EngineView`], with the requests it takes and the failures it answers with.
//!
//! The engine implements it in `opentag-engine/src/runtime/view.rs`. Every method has a default, the answer of an engine
//! that does not have the thing: a feature adds its methods here without touching the others, and a test of the API fakes
//! the ones it is about.
//!
//! A failure says what happened; which status it is and what the answer says is with the routes that can meet it.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use opentag_core::chunks::Chunks;
use opentag_core::config::connection_edit::Trial;
use opentag_core::discover::{Found, Range};
use opentag_core::driver::{BrowseRequest, BrowseResult};
use opentag_core::eventlog::EventQuery;
use opentag_core::time::Timestamp;

#[derive(Debug)]
pub enum ReadOnceError {
    UnknownDevice,
    Failed(String),
}

/// What `GET /api/v1/history` asks of the engine once the route has checked the query and found the SQLite file and table
/// (docs/spec/history-api.md).
#[derive(Debug, Clone)]
pub struct HistoryRequest {
    /// The file of the SQLite destination.
    pub path: String,
    pub table: String,
    /// The group's columns: time, tag, value, text, quality.
    pub columns: [String; 5],
    pub tag: String,
    /// `from <= time < to`.
    pub from: Timestamp,
    pub to: Timestamp,
    /// Some: buckets of this many whole seconds.
    pub interval_s: Option<i64>,
    /// `min`, `max`, `avg`, `first`, `last`, `count`, `end`, `quality`.
    pub aggs: Vec<String>,
    pub limit: usize,
    pub cursor: Option<String>,
    /// Also the last row before `from`.
    pub before: bool,
    /// Some: also the stretches of more than this many seconds in which the table got no row of any tag.
    pub silent_s: Option<i64>,
}

#[derive(Debug)]
pub enum HistoryFailure {
    /// A cursor this route did not make for the request.
    BadCursor,
    /// The destination cannot be read now (or this engine offers no history).
    Unavailable(String),
    /// The read ran longer than the limit and was stopped.
    Timeout,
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

/// What `POST /api/v1/channels/{channel}/discover` asks for (D-755), once the route has checked it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryRequest {
    /// The channel it was started from, by the name it had then. The search itself uses nothing of the project.
    pub channel: String,
    /// A driver whose devices can be looked for.
    pub driver: String,
    pub range: Range,
    /// How long the search waits for answers after each round.
    pub timeout: Duration,
    /// The name of the account that asked.
    pub who: String,
}

/// A search for devices, as far as it has come. What the project has to say about it is not in here: the name to add a device
/// with, and whether the project has it, are worked out by the route.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveryRun {
    pub request: DiscoveryRequest,
    pub state: DiscoveryState,
    pub started_at: Timestamp,
    /// From the start until now, or until the end of a search that has ended.
    pub elapsed: Duration,
    /// How many addresses were asked, each counted once.
    pub asked: usize,
    /// In the order they answered. A name that is proposed for one of them does not change when another one answers.
    pub devices: Vec<DiscoveredDevice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryState {
    Running,
    /// It came to its end, whether or not a device answered.
    Done,
    /// It was ended before: by a person, because the engine stops, or because this node is no longer the active one of its pair.
    Cancelled,
    /// It could not ask at all; the text of the system says why.
    Failed(String),
}

/// A device that answered.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredDevice {
    /// The address its answer came from.
    pub host: Ipv4Addr,
    /// The port that was asked.
    pub port: u16,
    pub found: Found,
}

/// Why a search for devices did not start. Nothing was sent and nothing was recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryFailure {
    /// 409: the driver cannot look for devices, or this engine does not offer it (the text says which).
    Unsupported(String),
    /// 409: this node is not the active one of its pair.
    NotActive,
    /// 409: a search is running, started from this channel.
    Running(String),
    /// 409: the engine is stopping.
    Stopping,
    /// 503: the audit record could not be written.
    Audit(String),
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

/// What `POST /api/v1/diagnostics/north/{server}/trace` asks for (#137, D-783).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceRequest {
    pub duration_s: u64,
    pub max_entries_per_s: u32,
    pub max_nodes: usize,
    pub include_values: bool,
}

impl TraceRequest {
    pub const MAX_DURATION_S: u64 = 3600;
    pub const MAX_RATE: u64 = 5000;
    pub const MAX_NODES: u64 = 100;
}

impl Default for TraceRequest {
    fn default() -> Self {
        Self { duration_s: 600, max_entries_per_s: 500, max_nodes: 10, include_values: false }
    }
}

/// Why a protocol trace was not started, stopped or read.
#[derive(Debug)]
pub enum TraceFailure {
    /// 404: this node has no trace for a server of this name
    UnknownServer,
    /// 409
    Conflict(String),
    /// 503: the audit log could not be written, so nothing was done
    NotRecorded(String),
}

/// What the API shows of the engine and what it can ask it to do. A method that is not `async` and reads files or goes
/// through every device is called off the async threads (`work`), except [`readiness`](Self::readiness): a probe does not wait.
#[async_trait]
pub trait EngineView: Send + Sync + 'static {
    /// `GET /health`.
    fn health(&self) -> Value {
        json!({"status": "ok"})
    }
    /// `GET /channels`: the channels with their devices, as they run.
    fn channels_summary(&self) -> Value {
        json!([])
    }
    /// `GET /api/v1/devices/{id}/status`; `None` = not polled.
    fn device_detail(&self, _device_id: &str) -> Option<Value> {
        None
    }
    /// `GET /api/v1/devices/{id}/values`: `{tag: {value, quality, source_ts}}`; `None` = not polled.
    fn device_values(&self, _device_id: &str) -> Option<Value> {
        None
    }
    /// Of [`Self::device_values`] those of `tags` (`?tag=`); a name the device does not have is left out.
    fn device_values_of(&self, device_id: &str, tags: &[&str]) -> Option<Value> {
        let mut values = self.device_values(device_id)?;
        if let Value::Object(all) = &mut values {
            all.retain(|name, _| tags.contains(&name.as_str()));
        }
        Some(values)
    }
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
    /// `GET /api/v1/drivers`: the catalogue entries of the drivers this engine can poll (name, transport, `default_port`,
    /// `supports_identity`, `supports_browse`, `supports_discovery`, `arrays`, `params_schema`, `dtypes`, `address_examples`).
    fn drivers(&self) -> Vec<Value> {
        Vec::new()
    }
    /// The tags of `device` (a device object as `project.json` has it) that its driver cannot plan:
    /// `(tag name, reason)`, what would be `bad_config` after a reload. Empty = all fine or unknown.
    fn check_device_tags(&self, _device: &Value) -> Vec<(String, String)> {
        Vec::new()
    }
    /// Why the driver of `device` (a device object as `project.json` has it) refuses it, `None` when it accepts it or this
    /// build has no such driver. Device writes answer 422 with it (field `params`).
    fn check_device_config(&self, _device: &Value) -> Option<String> {
        None
    }
    /// `GET /api/v1/system/tags[?prefix=]`: `{"items": [{path, dtype, value, quality, source_ts}], "revision"}`.
    fn system_tags(&self, _prefix: &str) -> Value {
        json!({"items": [], "revision": ""})
    }
    /// Of [`Self::system_tags`] those at `paths`, in this order: what a page of the list shows (D-796).
    fn system_tags_at(&self, paths: &[String]) -> Value {
        let mut answer = self.system_tags("");
        let all = answer["items"].as_array().cloned().unwrap_or_default();
        let at = |path: &String| all.iter().find(|item| item["path"] == path.as_str()).cloned();
        answer["items"] = paths.iter().filter_map(at).collect();
        answer
    }
    /// The system tags whose path begins with `prefix`: their paths and dtypes, for `GET /api/v1/browse` and the pages of
    /// `GET /api/v1/system/tags`.
    fn system_tag_names(&self, _prefix: &str) -> Vec<(String, &'static str)> {
        Vec::new()
    }
    /// `POST /api/v1/devices/{id}/read-once`: read the device now and answer with what came back.
    async fn read_once(&self, _device_id: &str) -> Result<Value, ReadOnceError> {
        Err(ReadOnceError::UnknownDevice)
    }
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
    /// `GET /api/v1/logger/destinations/{name}/backlog`: the firings still waiting in the outbox of one destination (at most
    /// `limit`), `None` when the running logger has no such destination.
    fn logger_backlog(&self, _destination: &str, _limit: usize) -> Option<Value> {
        None
    }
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
    /// `GET /api/v1/history`: one page of what a SQLite destination holds for a tag, `{"rows"|"buckets": [...],
    /// "next_cursor"}` (docs/spec/history-api.md). Blocking: the route runs it off the async workers.
    fn logger_history(&self, _req: &HistoryRequest) -> Result<Value, HistoryFailure> {
        Err(HistoryFailure::Unavailable("the data logger is not offered by this engine".into()))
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
    fn alarms(&self) -> Result<Arc<opentag_alarms::Service>, String> {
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
    /// `POST /api/v1/diagnostics/north/{server}/trace`: begin a protocol trace of a north server. `record` writes the audit
    /// record before anything begins.
    fn trace_start(
        &self,
        _server: &str,
        _request: TraceRequest,
        _who: &str,
        _record: &mut dyn FnMut(&Value) -> Result<(), String>,
    ) -> Result<Value, TraceFailure> {
        Err(TraceFailure::UnknownServer)
    }
    /// `DELETE` of the same: end it early. What was caught stays readable.
    fn trace_stop(
        &self,
        _server: &str,
        _record: &mut dyn FnMut(&Value) -> Result<(), String>,
    ) -> Result<Value, TraceFailure> {
        Err(TraceFailure::UnknownServer)
    }
    /// `GET` of the same: the status and the entries after `after`.
    fn trace_read(&self, _server: &str, _after: u64, _limit: usize) -> Result<Value, TraceFailure> {
        Err(TraceFailure::UnknownServer)
    }
    /// `POST /api/v1/reload`: load the configuration on disk. `who` is the name of the account and `via` `api` or `ui`, for the
    /// `config_reloaded` line. `Err`: it was refused and the running one goes on.
    async fn reload_by(&self, _who: &str, _via: &str) -> Result<Value, String> {
        Err("this engine has no configuration to load".into())
    }
    /// `GET /metrics`: the Prometheus text exposition.
    fn metrics(&self) -> Chunks {
        Chunks::new()
    }
    /// `GET /health/ready` (D-075): `{"ready", "waiting": [device ids], "reason"?}`.
    fn readiness(&self) -> Value {
        json!({"ready": true, "waiting": []})
    }
    /// `GET /api/v1/about`: facts of the build only, it is open.
    fn about(&self) -> Value {
        json!({})
    }
    /// `GET /api/v1/support`: what `opentag-engine info` prints.
    fn support(&self) -> Value {
        json!({})
    }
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
    /// `GET /api/v1/project/validate`: the `check` report of the config on disk.
    fn validate(&self, _site: Option<&str>, _verbose: bool) -> Value {
        json!({})
    }
    /// `POST /api/v1/devices/test`: connect with a device config that is not in the project and read
    /// it once (never writes). `Err` carries the message of a refusal (400/422).
    async fn test_device(&self, _device: Value) -> Result<Value, String> {
        Err("testing a device is not offered by this engine".into())
    }
    /// `POST /api/v1/connections/_test`: is the service of a connection there, and does it take the login? Sends no data and
    /// changes nothing. `{ok, message, elapsed_ms}`; `Err` carries the reason why it is not tried now (409).
    async fn test_connection(&self, _trial: Trial) -> Result<Value, String> {
        Err("trying a connection is not offered by this engine".into())
    }
    /// `POST /api/v1/devices/{id}/field-check`: the first-contact check of `opentag-engine field-check` (config, connect,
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
        _request: BrowseRequest,
    ) -> Result<BrowseResult, BrowseFailure> {
        Err(BrowseFailure::Failed("browsing a device is not offered by this engine".into()))
    }
    /// `POST /api/v1/channels/{channel}/discover`: start a search for devices (D-755), one at a time for the whole engine, and
    /// give back how it begins. Whatever refuses it comes first. `record` is called when the engine knows that the search will
    /// start, and before the first question goes out: it writes to the audit log who asked for what, and its `Err` stops the
    /// start ([`DiscoveryFailure::Audit`]). No other search can start in the meantime. This one can be ended while the entry is
    /// written: it is then given back as [`DiscoveryState::Cancelled`] and has asked nobody. A search that starts and cannot ask
    /// is no failure of this: it is [`DiscoveryState::Failed`]. The call comes from a blocking thread of the runtime, so it may
    /// wait, and it can spawn a task.
    fn discovery_start(
        &self,
        _request: DiscoveryRequest,
        _record: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<DiscoveryRun, DiscoveryFailure> {
        Err(DiscoveryFailure::Unsupported("looking for devices is not offered by this engine".into()))
    }
    /// `GET /api/v1/channels/{channel}/discover`: the last search of the engine, running or ended, when it was started from
    /// `channel`. `None` = no search from this channel is known: the engine keeps only the last one.
    fn discovery_state(&self, _channel: &str) -> Option<DiscoveryRun> {
        None
    }
    /// `DELETE /api/v1/channels/{channel}/discover`: end the search that runs, when it was started from `channel`, and give back
    /// how it ended. It has ended when this returns: no question goes out any more. `None` = this call has ended nothing: none
    /// was running, or it came to its end by itself, or somebody else has ended it in the same moment. `who` is the name of the
    /// account, for the log of the engine; the route writes the audit log afterwards.
    async fn discovery_cancel(&self, _channel: &str, _who: &str) -> Option<DiscoveryRun> {
        None
    }
    /// `GET /api/v1/events` (G6): the engine's recent log lines, newest first.
    fn events(&self, _query: &EventQuery) -> Value {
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
