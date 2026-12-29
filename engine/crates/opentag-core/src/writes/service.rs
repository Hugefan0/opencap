//! The write pipeline and its state machine (RFC 0002 §3, §7, §8, §10, §11, §13), one function for every source.
//!
//! In order, the first refusal ends a request and is audited with its reason code:
//!
//! ```text
//! node writes.enabled -> kill switch file -> interface -> device writes.enabled -> tag grant -> roles
//!  -> suspension -> active node -> audit available -> type, range, inverse scale, allowed set
//!  -> bit in a word -> current value good and fresh, step -> interlocks -> maintenance window
//!  -> rate limits -> idempotency key and request time -> identity pin
//!  -> confirmation (single: token; two_person: a second principal; none)
//!  -> requester and approver still have their accounts and roles
//!  -> audit "sending" (fail closed) -> the wire of the device -> the last look -> Writer::write, once -> read-back
//!  -> audit "done"
//! ```
//!
//! The last look (D-753) asks again for everything above that needs no answer of the device, the rate limits aside. The wire can
//! be busy for a long time, and a write goes out only if it would still be allowed when the wire is free.
//!
//! State is in memory: a restart cancels everything pending, and a write is sent only from a request that went
//! through confirmation, as one step under the device's lock. A timeout after sending is `unknown`, never
//! `failed`, and nothing is ever retried.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use rand::RngCore;
use serde_json::{json, Map, Value as Json};

use super::interlock::{evaluate, fresh_good, max_age_s};
use super::limits::Limiter;
use super::validate::{validate, Validated};
use super::{Code, Look, Refusal, WriteFrame, WriteHost, WriteOutcome};
use crate::config::audit::{Actor, AuditFilter, AuditLog, Change};
use crate::config::grants::{pin_fault, Confirm, TagWrite, WritesCfg};
use crate::config::{station_of, Device, Permission, Permissions, Role, Tag};
use crate::files::sync_dir;
use crate::sync::{lock, rlock, wlock};
use crate::time::{Digits, Span, Timestamp};
use crate::value::{now_utc, Clock, Quality, TagValue, Value};

/// How far a request's own time may be from the node's (RFC 0002 §9, replay).
pub const CLOCK_SKEW_S: i64 = 60;
/// Most values in one batch.
pub const MAX_BATCH: usize = 50;
/// Why the values behind the one a batch stopped at are cancelled.
pub const BATCH_STOPPED: &str = "an earlier value of the batch was not written";
/// Finished requests kept for `GET /writes` (the audit log has them all).
const KEEP_FINISHED: usize = 500;

/// Who asks: the name of the account as it is stored, which of those who had that name one after the other
/// ([`Account::person`](crate::accounts::Account::person)), its role and where from. A user of the OPC UA server has no account:
/// the name is the one of the server's own list, and `person` is 0.
#[derive(Debug, Clone, PartialEq)]
pub struct Principal {
    pub name: String,
    pub person: u64,
    pub role: Role,
    pub client: String,
    pub via: Via,
}

impl Principal {
    /// For the limits: an account and a user of the OPC UA server that share a name are two.
    fn key(&self) -> String {
        match self.via {
            Via::Rest => self.name.clone(),
            Via::OpcUa(_) => format!("{}:{}", self.via.interface(), self.name),
        }
    }
}

const OPCUA_SERVER: &str = "opcua_server";

/// The interface that a request came in by (RFC 0002 section 9).
#[derive(Debug, Clone)]
pub enum Via {
    Rest,
    /// A Write of a client of the OPC UA server.
    OpcUa(Arc<dyn Caller>),
}

/// The client of an interface that has no accounts.
pub trait Caller: std::fmt::Debug + Send + Sync {
    /// It still waits for the answer and may still do what it asked for. It is asked right before the write is sent, with the wire of
    /// the channel in hand, so the answer has to be there at once.
    fn stands(&self) -> Result<(), Refusal>;
    /// Who it is, for the audit log: its session, its certificate, its application.
    fn identity(&self) -> Map<String, Json>;
}

impl Via {
    /// Its name in `writes.interfaces`, in a grant and in the audit log.
    pub fn interface(&self) -> &'static str {
        match self {
            Self::Rest => "rest",
            Self::OpcUa(_) => OPCUA_SERVER,
        }
    }
}

impl PartialEq for Via {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Rest, Self::Rest) => true,
            (Self::OpcUa(a), Self::OpcUa(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// What the request has to wait for before it is written. SCADA cannot be asked anything back, so what it sends is written at once: the
/// confirmation is the one of its own operator (RFC 0002 section 7). A tag that takes two people is refused before ([`granted`]).
fn confirmation(who: &Principal, grant: &TagWrite) -> Confirm {
    match who.via {
        Via::Rest => grant.confirm,
        Via::OpcUa(_) => Confirm::None,
    }
}

/// Is there an account of this name that is still the same person, is enabled, has this role and does not have to choose its password
/// first? It is asked right before a write is sent, so the answer comes from the accounts as they are now (RFC 0005 section 6).
pub type People = Arc<dyn Fn(&Principal) -> bool + Send + Sync>;

/// Why the waiting requests of somebody were cancelled whose account was deleted or changed by somebody else.
pub const ACCOUNT_CHANGED: &str = "the account was changed or deleted";

/// Why everything that waits is cancelled: the reason in the log, and the one in the answer to a request that is in its checks then.
type Stop = (&'static str, Code);
const KILLSWITCH: Stop = ("killswitch", Code::Killswitch);
const TURNED_OFF: Stop = ("writes.enabled turned off", Code::NodeDisabled);
const FAILOVER: Stop = ("failover", Code::Standby);

/// A new request.
#[derive(Debug, Clone)]
pub struct NewRequest {
    pub device: String,
    pub tag: String,
    pub value: Json,
    pub idempotency_key: String,
    /// The request's own time (the `Date` header): within [`CLOCK_SKEW_S`] of the node's.
    pub client_time: Timestamp,
}

/// Several values that are asked for and confirmed together, and written one after the other in this order (D-759).
#[derive(Debug, Clone)]
pub struct NewBatch {
    pub items: Vec<BatchItem>,
    /// Of the batch, as [`NewRequest::idempotency_key`] is of a request.
    pub idempotency_key: String,
    pub client_time: Timestamp,
}

#[derive(Debug, Clone)]
pub struct BatchItem {
    pub device: String,
    pub tag: String,
    pub value: Json,
}

/// Why nothing of a batch was asked for: the first reason, and what the checks said about each value (none when it did not get
/// to them).
#[derive(Debug)]
pub struct BatchRefusal {
    pub refusal: Refusal,
    pub items: Vec<Json>,
}

impl From<Refusal> for BatchRefusal {
    fn from(refusal: Refusal) -> Self {
        Self { refusal, items: Vec::new() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// `single`: a preview was given, the token is waiting for its confirm.
    Previewed,
    /// `two_person`: waiting for a second principal.
    Pending,
    Sending,
    Written,
    ReadBackMismatch,
    Unknown,
    Failed,
    Refused,
    Cancelled,
    Expired,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Previewed => "previewed",
            State::Pending => "pending",
            State::Sending => "sending",
            State::Written => "written",
            State::ReadBackMismatch => "read_back_mismatch",
            State::Unknown => "unknown",
            State::Failed => "failed",
            State::Refused => "refused",
            State::Cancelled => "cancelled",
            State::Expired => "expired",
        }
    }

    fn waiting(self) -> bool {
        matches!(self, State::Previewed | State::Pending)
    }
}

struct Record {
    id: String,
    /// The batch it is one value of. All of it is confirmed, or cancelled, together.
    batch: Option<String>,
    principal: Principal,
    device: String,
    tag: String,
    value: Json,
    token: Option<String>,
    state: State,
    created: Timestamp,
    expires: Option<Timestamp>,
    approver: Option<String>,
    revision: String,
    pin: Option<Json>,
    confirm: Confirm,
    idem: String,
    preview: Json,
    result: Option<Json>,
}

/// How the values of one request, or of one batch, are recorded.
struct Asked<'a> {
    batch: Option<String>,
    key: &'a str,
    token: Option<String>,
    state: State,
    now: Timestamp,
    expires: Option<Timestamp>,
}

struct Window {
    until: Timestamp,
    reason: String,
    opened_by: String,
}

#[derive(Default)]
struct Counters {
    requests: u64,
    written: u64,
    refused: u64,
    unknown: u64,
    failed: u64,
}

/// Of a request that was cancelled: who asked, its id, its device and its tag.
type Cancelled = (Principal, String, String, String);

struct Inner {
    records: Vec<Record>,
    /// How often everything that waited was cancelled, and why the last time. A request that finds another number after its checks
    /// than before them was not stored yet when that happened (D-754).
    stopped: Option<(u64, Stop)>,
    limiter: Limiter,
    windows: HashMap<String, Window>,
    idem: HashMap<String, Timestamp>,
    counters: Counters,
    /// How often somebody who is suspended came back since, by their key.
    turned_away: HashMap<String, u64>,
}

impl Inner {
    /// What is meant and waits is cancelled.
    fn cancel(&mut self, is_meant: impl Fn(&Record) -> bool) -> Vec<Cancelled> {
        self.records
            .iter_mut()
            .filter(|r| r.state.waiting() && is_meant(r))
            .map(|r| {
                r.state = State::Cancelled;
                r.token = None;
                (r.principal.clone(), r.id.clone(), r.device.clone(), r.tag.clone())
            })
            .collect()
    }
}

/// The values of a batch before the one that is checked: they will have used up some of the limits when it is written.
#[derive(Clone, Copy, Default)]
struct Ahead {
    to_the_device: i64,
    all: i64,
}

/// What everybody gets who is refused by a check that says nothing about the value.
fn is_of_the_node(code: Code) -> bool {
    matches!(
        code,
        Code::Suspended
            | Code::NodeDisabled
            | Code::Killswitch
            | Code::Account
            | Code::NoWriter
            // a slow device, or a client that did not wait for one: nothing that somebody tries
            | Code::Cancelled
    )
}

/// What the checks found, for the preview, the audit line and the frame.
struct Checked {
    /// Of the configuration that the device is from.
    revision: String,
    device: Device,
    tag: Tag,
    grant: TagWrite,
    validated: Validated,
    current: TagValue,
    interlocks: Vec<String>,
    identity: Option<Map<String, Json>>,
}

pub struct WriteService {
    host: Arc<dyn WriteHost>,
    people: People,
    audit: Arc<AuditLog>,
    cfg: RwLock<WritesCfg>,
    kill_file: PathBuf,
    clock: Clock,
    inner: Mutex<Inner>,
    device_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Held for reading by each write from its last checks to the line with its outcome.
    under_way: tokio::sync::RwLock<()>,
    /// An outcome line that could not be written, carried into the next line (`unlogged_outcome`).
    unlogged: Mutex<Vec<String>>,
    /// The kill switch was thrown and its file could not be created: writes stay off until this process restarts.
    killed: std::sync::atomic::AtomicBool,
}

fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut b);
    crate::text::hex(&b)
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn iso(t: Timestamp) -> String {
    t.rfc3339(Digits::Millis)
}

fn refuse<T>(code: Code, msg: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal::new(code, msg))
}

fn value_json(v: &Option<Value>) -> Json {
    v.as_ref().map(Value::to_json).unwrap_or(Json::Null)
}

/// May this one do that at the station of the device? For the refusal of who may not.
fn may_at(who: &Principal, permission: Permission, device: &str, what: &str) -> Result<(), Refusal> {
    let station = station_of(device);
    if who.role.has_at(permission, station) {
        return Ok(());
    }
    refuse(
        Code::Role,
        match who.role.stations() {
            Some(_) => format!("{} may not {what} at {station}", who.name),
            None => format!("role {} may not {what}", who.role.as_str()),
        },
    )
}

/// The grant of `tag`, when it and the device take writes that come in by `interface`.
fn grant_over<'a>(interface: &str, device: &Device, tag: &'a Tag) -> Result<&'a TagWrite, Refusal> {
    let (id, name) = (&device.id, &tag.name);
    // it is not polled, but somebody can read it once (`read-once`), and then its values are good and its connection is open
    if !device.enabled {
        return refuse(Code::DeviceDisabled, format!("device {id} is disabled in the project"));
    }
    if !device.writes.as_ref().is_some_and(|w| w.enabled) {
        return refuse(Code::DeviceDisabled, format!("writes are not enabled on device {id}"));
    }
    let Some(grant) = tag.write.as_deref() else {
        return refuse(Code::NoGrant, format!("{name} has no write grant"));
    };
    if !grant.interfaces.iter().any(|i| i == interface) {
        return refuse(Code::Interface, format!("{name}'s grant does not list {interface}"));
    }
    if grant.confirm == Confirm::TwoPerson && interface != Via::Rest.interface() {
        return refuse(Code::Interface, format!("{name} takes a second person, whom {interface} cannot ask"));
    }
    Ok(grant)
}

fn role_is_in(grant: &TagWrite, role: &Role) -> bool {
    grant.roles.iter().any(|r| r == role.in_grants())
}

/// The tag and its grant, when the device and the grant let all of `people` write it: the first one asks for the write, the others
/// approve it, over the API whatever the write came in by.
fn granted(people: &[&Principal], device: &Device, tag_name: &str) -> Result<(Tag, TagWrite), Refusal> {
    let id = &device.id;
    let Some(tag) = device.tags.iter().find(|t| t.name == tag_name && t.enabled) else {
        return refuse(Code::UnknownTag, format!("{id} has no enabled tag {tag_name:?}"));
    };
    let grant = grant_over(people.first().map_or("rest", |who| who.via.interface()), device, tag)?;
    for (n, who) in people.iter().enumerate() {
        if !role_is_in(grant, &who.role) {
            return refuse(Code::Role, format!("role {} may not write {tag_name}", who.role.in_grants()));
        }
        if n == 0 {
            may_at(who, Permission::WritePlc, id, "write")?;
        } else {
            may_at(who, Permission::ApproveWrites, id, "approve writes")?;
        }
    }
    Ok((tag.clone(), grant.clone()))
}

/// The project lets clients of the OPC UA server write this tag, and `role` when one is asked about. What changes from one moment to
/// the next (the switches, the value now, the interlocks) is for the write to find out.
pub fn is_granted_over_opcua(role: Option<&Role>, device: &Device, tag: &Tag) -> bool {
    grant_over(OPCUA_SERVER, device, tag).is_ok_and(|grant| {
        role.is_none_or(|role| role_is_in(grant, role) && role.has_at(Permission::WritePlc, station_of(&device.id)))
    })
}

impl WriteService {
    /// `kill_file` is `writes.disabled` next to the node's config; `audit` must keep a file, or every write is
    /// refused (fail closed).
    pub fn new(
        host: Arc<dyn WriteHost>,
        people: People,
        audit: Arc<AuditLog>,
        cfg: WritesCfg,
        kill_file: PathBuf,
        clock: Option<Clock>,
    ) -> Arc<Self> {
        let clock: Clock = clock.unwrap_or_else(|| Arc::new(now_utc));
        let svc = Arc::new(Self {
            host,
            people,
            audit,
            cfg: RwLock::new(cfg),
            kill_file,
            clock,
            inner: Mutex::new(Inner {
                records: Vec::new(),
                stopped: None,
                limiter: Limiter::default(),
                windows: HashMap::new(),
                idem: HashMap::new(),
                counters: Counters::default(),
                turned_away: HashMap::new(),
            }),
            device_locks: Mutex::new(HashMap::new()),
            under_way: tokio::sync::RwLock::new(()),
            unlogged: Mutex::new(Vec::new()),
            killed: std::sync::atomic::AtomicBool::new(false),
        });
        svc.rebuild_idempotency();
        svc
    }

    fn now(&self) -> Timestamp {
        (self.clock)()
    }

    fn cfg(&self) -> WritesCfg {
        rlock(&self.cfg).clone()
    }

    /// A reload gave the node new settings. Turning writes off cancels what is pending.
    pub fn reconfigure(&self, cfg: WritesCfg) {
        let enabled = cfg.enabled;
        let was = std::mem::replace(&mut *wlock(&self.cfg), cfg).enabled;
        if !enabled {
            self.cancel_all(TURNED_OFF);
        }
        if was != enabled {
            self.audit_node_state("reload");
        }
    }

    /// An audit line for the node's write switches as they are now (start-up, and a reload that changes `writes.enabled`),
    /// so the log shows when writes were possible.
    pub fn audit_node_state(&self, when: &str) {
        let cfg = self.cfg();
        let mut d = Map::new();
        d.insert("when".into(), json!(when));
        d.insert("enabled".into(), json!(cfg.enabled));
        d.insert("interfaces".into(), json!(cfg.interfaces));
        d.insert("kill_switch".into(), json!(self.kill_file_exists()));
        self.audit_best_effort(&Self::system_principal(), "write.node_state", "node", d);
    }

    /// The same keys a restart must not forget: the idempotency keys of the last `idempotency_hours` of the audit
    /// file are read back, so a restart does not reopen a replay window (design note §6).
    fn rebuild_idempotency(&self) {
        let hours = self.cfg().idempotency_hours;
        let since = self.now() - Span::from_hours(hours);
        let filter = AuditFilter { action: Some("write.request".into()), ..Default::default() };
        let mut inner = lock(&self.inner);
        for line in self.audit.tail(100_000, 0, &filter) {
            let ts = line.get("ts").and_then(Json::as_str).and_then(|t| Timestamp::parse(t).ok());
            let key = line.pointer("/detail/idempotency_key").and_then(Json::as_str);
            if let (Some(ts), Some(key)) = (ts, key) {
                if ts >= since {
                    inner.idem.insert(key.to_string(), ts);
                }
            }
        }
    }

    // --- audit ------------------------------------------------------------------

    fn actor(p: &Principal) -> Actor {
        Actor { who: p.name.clone(), role: p.role.as_str().into(), via: p.via.interface().into() }
    }

    /// Write one audit line; `Err` when it cannot be written (the caller stops, fail closed).
    fn audit_line(
        &self,
        p: &Principal,
        revision: String,
        action: &str,
        target: &str,
        mut detail: Map<String, Json>,
    ) -> Result<(), String> {
        detail.insert("client".into(), json!(p.client));
        if let Via::OpcUa(caller) = &p.via {
            detail.insert("caller".into(), Json::Object(caller.identity()));
        }
        detail.insert("active_node".into(), json!(self.host.is_active()));
        let pending: Vec<String> = std::mem::take(&mut *lock(&self.unlogged));
        if !pending.is_empty() {
            detail.insert("unlogged_outcome".into(), json!(pending));
        }
        let change = Change {
            action: action.into(),
            target: target.into(),
            revision: Some(revision),
            detail: Some(Json::Object(detail)),
            ..Default::default()
        };
        match self.audit.record(&Self::actor(p), &change) {
            Ok(_) if self.audit.path().is_some() => Ok(()),
            Ok(_) => Err("the node keeps no audit file (api.audit_log is empty)".into()),
            Err(e) => {
                lock(&self.unlogged).extend(pending);
                tracing::error!(event = "write.audit_failed", error = %e, action, "a write audit line could not be written");
                Err(e.to_string())
            }
        }
    }

    /// An audit line that must not stop what happens next (a refusal, a cancel): a failure is logged.
    fn audit_best_effort(&self, p: &Principal, action: &str, target: &str, detail: Map<String, Json>) {
        if let Err(e) = self.audit_line(p, self.host.config_revision(), action, target, detail) {
            tracing::error!(event = "write.audit_failed", error = %e, action, "a write audit line could not be written");
        }
    }

    fn system_principal() -> Principal {
        let role = Role::new("system", Permissions::NONE).expect("a name for a role");
        Principal { name: "system".into(), person: 0, role, client: "-".into(), via: Via::Rest }
    }

    // --- the checks -------------------------------------------------------------

    fn kill_file_exists(&self) -> bool {
        // a `stat` on every request, never cached (RFC 0002 §13); a file that cannot be looked at may be there
        self.killed.load(std::sync::atomic::Ordering::SeqCst) || self.kill_file.try_exists().unwrap_or(true)
    }

    /// Writes are on, on this node and at this moment.
    fn switched_on(&self) -> Result<(), Refusal> {
        if !self.cfg().enabled {
            return refuse(Code::NodeDisabled, "writes are not enabled on this node (writes.enabled)");
        }
        if self.kill_file_exists() {
            return refuse(
                Code::Killswitch,
                "the kill switch is on (writes.disabled exists or cannot be looked at); \
                 it takes the permission writes.switch, or deleting the file, to turn writes back on",
            );
        }
        Ok(())
    }

    fn active(&self) -> Result<(), Refusal> {
        if self.host.is_active() {
            Ok(())
        } else {
            refuse(Code::Standby, "this node is not the active node")
        }
    }

    /// Writes are on, and this interface may ask for them.
    fn takes_from(&self, via: &Via) -> Result<(), Refusal> {
        self.switched_on()?;
        let interface = via.interface();
        if self.cfg().interfaces.iter().any(|i| i == interface) {
            return Ok(());
        }
        refuse(Code::Interface, format!("{interface} is not in this node's writes.interfaces"))
    }

    fn not_suspended(&self, who: &Principal, now: Timestamp) -> Result<(), Refusal> {
        match lock(&self.inner).limiter.suspended(&who.key(), now) {
            None => Ok(()),
            Some(until) => refuse(
                Code::Suspended,
                format!("{} is suspended until {} after repeated refusals", who.name, iso(until)),
            ),
        }
    }

    /// The principal is not suspended, and the node can write and record it.
    fn may_ask(&self, who: &Principal, now: Timestamp) -> Result<(), Refusal> {
        self.not_suspended(who, now)?;
        self.active()?;
        if self.audit.path().is_none() {
            return refuse(
                Code::AuditUnavailable,
                "the node keeps no audit file (api.audit_log is empty), so it cannot write",
            );
        }
        Ok(())
    }

    /// The current value: good and fresh, or no write (RFC 0002 §14.8).
    fn current(&self, device: &Device, tag: &Tag, now: Timestamp) -> Result<TagValue, Refusal> {
        let (name, age) = (&tag.name, max_age_s(device, tag));
        match self.host.tag_value(&device.id, name) {
            Some(tv) if fresh_good(&tv, now, age) => Ok(tv),
            None => refuse(
                Code::Stale,
                format!("{name} has not been read since its channel was started, so the change cannot be checked"),
            ),
            _ => refuse(
                Code::Stale,
                format!("{name} has no good value from the last {age:.1} s, so the change cannot be checked"),
            ),
        }
    }

    /// The interlocks hold, and the maintenance window is open where the tag needs one. Gives the interlocks for the record.
    fn conditions(
        &self,
        device: &Device,
        tag_name: &str,
        grant: &TagWrite,
        now: Timestamp,
    ) -> Result<Vec<String>, Refusal> {
        let (host, id) = (self.host.clone(), device.id.clone());
        let lookup = move |name: &str| host.tag_value(&id, name);
        let interlocks = evaluate(device, &grant.interlocks, now, &lookup)?;
        if grant.maintenance_only && !lock(&self.inner).windows.get(&device.id).is_some_and(|w| w.until > now) {
            return refuse(
                Code::MaintenanceClosed,
                format!("{tag_name} is writable only inside a maintenance window of {}", device.id),
            );
        }
        Ok(interlocks)
    }

    /// The checks that need no answer of the device, for the last look too. `people` are those whose roles must all be listed by the
    /// tag: the requester, who may be suspended, and the approver at approval time. `known`: the device as the last look knows it from
    /// before, which has to be the one that runs.
    fn checks_now(
        &self,
        people: &[&Principal],
        device_id: &str,
        tag_name: &str,
        value: &Json,
        known: &[&Device],
    ) -> Result<Checked, Refusal> {
        self.takes_from(&people[0].via)?;
        let (revision, device) = self.host.running(device_id);
        // a station that somebody has no access to is not there for them
        let is_seen = people.iter().all(|who| who.role.has_at(Permission::Read, station_of(device_id)));
        let Some(device) = device.filter(|_| is_seen) else {
            return refuse(Code::UnknownDevice, format!("unknown device {device_id:?}"));
        };
        // a reload can have held that up, and the values have aged meanwhile
        let now = self.now();
        let (tag, grant) = granted(people, &device, tag_name)?;
        self.may_ask(people[0], now)?;
        let validated = validate(&tag, &grant, value)?;
        if let Some(r) = self.host.address_refusal(&device, &tag) {
            return Err(r);
        }
        // before the values, which are not there yet when the device or a tag is somewhere else: the reload is the reason
        if known.iter().any(|known| **known != device) {
            return refuse(Code::State, "a reload changed the device, a tag of it or a grant while the write waited");
        }
        let current = self.current(&device, &tag, now)?;
        if let (Some(max_step), Some(cur), Some(new)) =
            (grant.max_step, current.value.as_ref().and_then(Value::as_f64), validated.eng.as_f64())
        {
            if (new - cur).abs() > max_step {
                return refuse(
                    Code::Step,
                    format!("the change {} is more than max_step {max_step}", (new - cur).abs()),
                );
            }
        }
        let interlocks = self.conditions(&device, tag_name, &grant, now)?;
        Ok(Checked { revision, device, tag, grant, validated, current, interlocks, identity: None })
    }

    /// Everything before confirmation: [`checks_now`](Self::checks_now), the rate limits (the buckets of who asks
    /// count, after what is `ahead`) and the identity of the device.
    async fn checks(
        &self,
        people: &[&Principal],
        device_id: &str,
        tag_name: &str,
        value: &Json,
        ahead: Ahead,
    ) -> Result<Checked, Refusal> {
        let checked = self.checks_now(people, device_id, tag_name, value, &[])?;
        let limited = lock(&self.inner).limiter.exceeded(
            self.now(),
            &people[0].key(),
            device_id,
            &format!("{device_id}/{tag_name}"),
            checked.grant.max_per_minute,
            &self.cfg().limits.with_room_for(ahead.to_the_device, ahead.all),
        );
        if let Some(code) = limited {
            return refuse(code, "rate limit reached, try again in a minute");
        }
        // the identity: pinned by the engineer, read from the device now
        let identity = self.host.identity(device_id).await;
        match checked.device.writes.as_ref().and_then(|w| w.identity.as_ref()) {
            Some(Json::String(s)) if s == "none" => {}
            Some(Json::Object(pin)) => {
                let Some(seen) = &identity else {
                    return refuse(
                        Code::Identity,
                        "the device's identity could not be read, so it cannot be checked against its pin",
                    );
                };
                if let Some(why) = pin_fault(pin, seen) {
                    return refuse(Code::Identity, why);
                }
            }
            _ => return refuse(Code::Identity, "the device has no pinned identity"),
        }
        Ok(Checked { identity, ..checked })
    }

    // --- shaping ----------------------------------------------------------------

    fn preview(&self, id: &str, c: &Checked, confirm: Confirm, expires: Option<Timestamp>, now: Timestamp) -> Json {
        let age = c.current.source_ts.map(|t| (now - t).as_millis() as f64 / 1000.0);
        json!({
            "request_id": id,
            "device": {"id": c.device.id, "name": c.device.name, "site": c.device.channel,
                       "identity": c.identity.clone().map(Json::Object).unwrap_or(Json::Null)},
            "tag": c.tag.name,
            "address": c.tag.address,
            "units": c.tag.scale.as_ref().and_then(|s| s.units.clone()),
            "current": {"value": value_json(&c.current.value), "quality": c.current.quality.as_str(),
                        "source_ts": c.current.source_ts.map(iso), "age_s": age},
            "requested": c.validated.eng.to_json(),
            "raw": c.validated.raw.to_json(),
            "effective": c.validated.effective,
            "confirm": match confirm { Confirm::None => "none", Confirm::Single => "single", Confirm::TwoPerson => "two_person" },
            "interlocks": c.interlocks,
            "expires_at": expires.map(iso),
        })
    }

    fn detail_of(
        &self,
        who: &Principal,
        c: &Checked,
        idem: &str,
        approver: Option<&str>,
        now: Timestamp,
    ) -> Map<String, Json> {
        let age = c.current.source_ts.map(|t| (now - t).as_millis() as f64 / 1000.0);
        let mut m = Map::new();
        m.insert("interface".into(), json!(who.via.interface()));
        m.insert(
            "device".into(),
            json!({"id": c.device.id, "observed_identity": c.identity,
                                         "pinned_identity": c.device.writes.as_ref().and_then(|w| w.identity.clone())}),
        );
        m.insert("tag".into(), json!(c.tag.name));
        m.insert("address".into(), json!(c.tag.address));
        m.insert("requested".into(), c.validated.eng.to_json());
        m.insert("raw".into(), c.validated.raw.to_json());
        m.insert("previous".into(), json!({"value": value_json(&c.current.value), "age_s": age}));
        m.insert("interlocks".into(), json!(c.interlocks));
        // OPC UA has none: its secure channel does not take a message twice (RFC 0002 section 9)
        if !idem.is_empty() {
            m.insert("idempotency_key".into(), json!(idem));
        }
        m.insert(
            "confirm".into(),
            json!(match confirmation(who, &c.grant) {
                Confirm::None => "none",
                Confirm::Single => "single",
                Confirm::TwoPerson => "two_person",
            }),
        );
        if let Some(a) = approver {
            m.insert("approver".into(), json!(a));
        }
        m
    }

    fn reply(rec: &Record, extra: Option<Json>) -> Json {
        let mut v = json!({"request_id": rec.id, "state": rec.state.as_str(), "requested_by": rec.principal.name,
                           "interface": rec.principal.via.interface(),
                           "device": rec.device, "tag": rec.tag, "created": iso(rec.created),
                           "expires_at": rec.expires.map(iso), "approver": rec.approver, "preview": rec.preview});
        if let Some(batch) = &rec.batch {
            v["batch_id"] = json!(batch);
        }
        if let Some(r) = &rec.result {
            v["result"] = r.clone();
        }
        if let (Some(extra), Some(obj)) = (extra, v.as_object_mut()) {
            if let Some(e) = extra.as_object() {
                obj.extend(e.clone());
            }
        }
        v
    }

    fn trim(inner: &mut Inner) {
        let finished = inner.records.iter().filter(|r| !r.state.waiting() && r.state != State::Sending).count();
        if finished > KEEP_FINISHED {
            let mut drop = finished - KEEP_FINISHED;
            inner.records.retain(|r| {
                if drop > 0 && !r.state.waiting() && r.state != State::Sending {
                    drop -= 1;
                    false
                } else {
                    true
                }
            });
        }
    }

    /// A refusal: counted for the suspension, audited (best effort), returned.
    fn refused_by(&self, p: &Principal, device: &str, tag: &str, r: Refusal) -> Refusal {
        self.refused(p, device, tag, r, true)
    }

    /// `counts`: for the suspension. A batch counts once, however many of its values are refused.
    fn refused(&self, p: &Principal, device: &str, tag: &str, r: Refusal, counts: bool) -> Refusal {
        // it has its line already, and says nothing about the client
        if r.recorded || matches!(r.code, Code::NotSent | Code::DeviceRejected | Code::UnknownOutcome) {
            return r;
        }
        let (now, key) = (self.now(), p.key());
        let mut d = Map::new();
        {
            let mut inner = lock(&self.inner);
            inner.counters.refused += 1;
            // what the client can do nothing about does not count against it
            if counts && !is_of_the_node(r.code) {
                let limits = self.cfg().limits;
                if let Some(until) = inner.limiter.refused(now, &key, &limits) {
                    inner.turned_away.remove(&key);
                    tracing::warn!(who = %p.name, via = p.via.interface(), until = %iso(until), "write.client_suspended");
                }
            }
            // a script in a SCADA system goes on writing whatever the answer is, and must not fill the disk with its refusals: the
            // lines of a suspension are the 1st, the 10th, the 100th ... and each says how many there were
            if r.code == Code::Suspended && p.via != Via::Rest {
                let times = inner.turned_away.entry(key).or_default();
                *times += 1;
                if 10u64.pow(times.ilog10()) != *times {
                    return r;
                }
                d.insert("times".into(), json!(times));
            }
        }
        d.insert("reason".into(), json!(r.code.as_str()));
        d.insert("message".into(), json!(r.message));
        d.insert("tag".into(), json!(tag));
        self.audit_best_effort(p, "write.refused", &format!("{device}#{tag}"), d);
        r
    }

    // --- requests ---------------------------------------------------------------

    /// A new write request: the preview with a token (`single`), a pending request (`two_person`), or the write
    /// itself (`confirm: none`).
    pub async fn request(&self, who: &Principal, req: NewRequest) -> Result<Json, Refusal> {
        lock(&self.inner).counters.requests += 1;
        match self.request_inner(who, &req).await {
            Ok(v) => Ok(v),
            Err(r) => Err(self.refused_by(who, &req.device, &req.tag, r)),
        }
    }

    async fn request_inner(&self, who: &Principal, req: &NewRequest) -> Result<Json, Refusal> {
        // before the first check: what stops all writes says so first, and cancels after that
        let stopped = lock(&self.inner).stopped;
        let now = self.admit(who, &req.idempotency_key, req.client_time)?;
        let c = self.checks(&[who], &req.device, &req.tag, &req.value, Ahead::default()).await?;
        self.reserve(&req.idempotency_key, now)?;
        let (confirm, cfg) = (confirmation(who, &c.grant), self.cfg());
        let (state, ttl_s) = match confirm {
            Confirm::Single => (State::Previewed, Some(cfg.confirm_ttl_s)),
            Confirm::TwoPerson => (State::Pending, Some(cfg.two_person_ttl_s)),
            Confirm::None => (State::Sending, None),
        };
        let asked = Asked {
            batch: None,
            key: &req.idempotency_key,
            token: (confirm == Confirm::Single).then(|| random_hex(32)),
            state,
            now,
            expires: ttl_s.map(|s| now + Span::from_secs(s)),
        };
        let rec = self.record(who, c, &req.value, &asked).inspect_err(|_| self.free(&req.idempotency_key))?;
        let id = rec.id.clone();
        let answer = Self::reply(&rec, asked.token.map(|token| json!({"token": token})));
        self.store(who, vec![rec], stopped)?;
        if confirm == Confirm::None {
            return self.execute(&id, who, None).await;
        }
        Ok(answer)
    }

    /// A value that is written at once, for an interface that cannot be asked anything back: the same checks, limits and lines in the
    /// audit log as [`request`](Self::request), and no preview, no token and no key. The state that it ended in is `Written`,
    /// `ReadBackMismatch` or `Unknown`.
    ///
    /// A write that has begun has to end, so whoever may stop waiting for the answer runs this in a task of its own.
    pub async fn write_at_once(
        &self,
        who: &Principal,
        device: &str,
        tag: &str,
        value: &Json,
    ) -> Result<State, Refusal> {
        lock(&self.inner).counters.requests += 1;
        self.at_once(who, device, tag, value).await.map_err(|r| self.refused_by(who, device, tag, r))
    }

    async fn at_once(&self, who: &Principal, device: &str, tag: &str, value: &Json) -> Result<State, Refusal> {
        if who.via == Via::Rest {
            return refuse(Code::BadRequest, "the API asks for a write with a key and a time");
        }
        // it may have waited behind others: what is late already asks the device nothing and leaves one line
        self.have_accounts([who])?;
        let stopped = lock(&self.inner).stopped;
        let now = self.now();
        let c = self.checks(&[who], device, tag, value, Ahead::default()).await?;
        let asked = Asked { batch: None, key: "", token: None, state: State::Sending, now, expires: None };
        let rec = self.record(who, c, value, &asked)?;
        let id = rec.id.clone();
        self.store(who, vec![rec], stopped)?;
        self.execute(&id, who, None).await?;
        Ok(self.with_record(&id, |r, _| r.state).unwrap_or(State::Unknown))
    }

    /// Record that an interface refused a write before it asked for it, because of who the client is or how it is connected, or because
    /// what it sent is no value for the tag. It counts for the suspension of the client.
    pub fn turn_away(&self, who: &Principal, device: &str, tag: &str, refusal: Refusal) -> Refusal {
        lock(&self.inner).counters.requests += 1;
        // whoever is suspended learns nothing more
        let refusal = self.not_suspended(who, self.now()).err().unwrap_or(refusal);
        self.refused_by(who, device, tag, refusal)
    }

    /// The checks of who asks and when, before those of a value. The time that they are made at.
    fn admit(&self, who: &Principal, idempotency_key: &str, client_time: Timestamp) -> Result<Timestamp, Refusal> {
        let now = self.now();
        // where, is looked at with the grant of the tag
        if !who.role.somewhere().has(Permission::WritePlc) {
            return refuse(Code::Role, format!("role {} may not write", who.role.as_str()));
        }
        if idempotency_key.trim().is_empty() || idempotency_key.len() > 200 {
            return refuse(Code::BadRequest, "the Idempotency-Key header is required (1 to 200 characters)");
        }
        let skew = (now - client_time).as_secs().abs();
        if skew > CLOCK_SKEW_S {
            return refuse(
                Code::Replay,
                format!("the request's time is {skew} s from the node's (at most {CLOCK_SKEW_S})"),
            );
        }
        Ok(now)
    }

    /// Check and reserve the key in one step: two requests with one key at the same moment cannot both pass.
    fn reserve(&self, key: &str, now: Timestamp) -> Result<(), Refusal> {
        let keep = now - Span::from_hours(self.cfg().idempotency_hours);
        let mut inner = lock(&self.inner);
        inner.idem.retain(|_, t| *t >= keep);
        if inner.idem.contains_key(key) {
            return refuse(Code::Replay, "this Idempotency-Key was used before");
        }
        inner.idem.insert(key.to_string(), now);
        Ok(())
    }

    /// Nothing was accepted: the key is free again.
    fn free(&self, key: &str) {
        lock(&self.inner).idem.remove(key);
    }

    /// The record of a value that has passed the checks, with its audit line written.
    fn record(&self, who: &Principal, c: Checked, value: &Json, asked: &Asked) -> Result<Record, Refusal> {
        let confirm = confirmation(who, &c.grant);
        let id = format!("w_{}", random_hex(8));
        let preview = self.preview(&id, &c, confirm, asked.expires, asked.now);
        let mut detail = self.detail_of(who, &c, asked.key, None, asked.now);
        let state = if asked.state == State::Sending { "executing" } else { asked.state.as_str() };
        detail.insert("state".into(), json!(state));
        detail.insert("request_id".into(), json!(id));
        if let Some(batch) = &asked.batch {
            detail.insert("batch_id".into(), json!(batch));
        }
        let target = format!("{}#{}", c.device.id, c.tag.name);
        self.audit_line(who, c.revision.clone(), "write.request", &target, detail)
            .map_err(|e| Refusal::new(Code::AuditUnavailable, format!("the audit line could not be written: {e}")))?;
        Ok(Record {
            id,
            batch: asked.batch.clone(),
            principal: who.clone(),
            device: c.device.id.clone(),
            tag: c.tag.name.clone(),
            value: value.clone(),
            token: asked.token.clone(),
            state: asked.state,
            created: asked.now,
            expires: asked.expires,
            approver: None,
            revision: c.revision,
            pin: c.device.writes.as_ref().and_then(|w| w.identity.clone()),
            confirm,
            idem: asked.key.to_string(),
            preview,
            result: None,
        })
    }

    /// Keep what was asked for, all of it in one state. `stopped` is from before its checks: whoever cancelled everything during
    /// them did not find it, and neither did whoever took the account away.
    fn store(&self, who: &Principal, recs: Vec<Record>, stopped: Option<(u64, Stop)>) -> Result<(), Refusal> {
        let ids: Vec<String> = recs.iter().map(|r| r.id.clone()).collect();
        let waits = recs.iter().any(|r| r.state.waiting());
        let missed = {
            let mut inner = lock(&self.inner);
            inner.records.extend(recs);
            let since = inner.stopped.filter(|_| inner.stopped != stopped);
            let missed = since.map(|(_, stop)| (stop, inner.cancel(|r| ids.contains(&r.id))));
            Self::trim(&mut inner);
            missed
        };
        if !waits {
            return Ok(()); // its last look decides
        }
        let refusal = if let Some(((why, code), cancelled)) = missed {
            self.log_cancelled(&cancelled, why);
            Refusal::new(code, format!("everything that waited was cancelled during the checks of this request: {why}"))
        } else if let Err(gone) = self.have_accounts([who]) {
            // only this one: there can be a new account of the name, with requests of its own
            self.cancel_where(ACCOUNT_CHANGED, |r| ids.contains(&r.id));
            gone
        } else {
            return Ok(());
        };
        lock(&self.inner).counters.refused += 1;
        Err(Refusal { recorded: true, ..refusal })
    }

    // --- several values together (D-759) ----------------------------------------

    /// Ask for several values at once. Each is checked as a request of its own, and one that is refused refuses them all, before
    /// anything is written. Then the answer is the preview of all of them with one token, or, when no tag wants a confirmation,
    /// they are written ([`run_batch`](Self::run_batch)).
    pub async fn request_batch(&self, who: &Principal, batch: NewBatch) -> Result<Json, BatchRefusal> {
        lock(&self.inner).counters.requests += batch.items.len() as u64;
        // before the first check, as for one request
        let stopped = lock(&self.inner).stopped;
        let (device, tag) = batch.items.first().map_or(("?", "?"), |i| (i.device.as_str(), i.tag.as_str()));
        let refused = |r: Refusal| BatchRefusal::from(self.refused_by(who, device, tag, r));
        let now = self.admit_batch(who, &batch).map_err(refused)?;
        let checked = self.check_batch(who, &batch.items).await?;
        self.reserve(&batch.idempotency_key, now).map_err(refused)?;
        let confirms = checked.iter().any(|c| c.grant.confirm != Confirm::None);
        let id = format!("b_{}", random_hex(8));
        let asked = Asked {
            batch: Some(id.clone()),
            key: &batch.idempotency_key,
            token: confirms.then(|| random_hex(32)),
            state: if confirms { State::Previewed } else { State::Sending },
            now,
            expires: confirms.then(|| now + Span::from_secs(self.cfg().confirm_ttl_s)),
        };
        let mut recs: Vec<Record> = Vec::new();
        for (c, item) in checked.into_iter().zip(&batch.items) {
            match self.record(who, c, &item.value, &asked) {
                Ok(rec) => recs.push(rec),
                Err(r) => {
                    self.free(&batch.idempotency_key);
                    let of = |r: &Record| (r.principal.clone(), r.id.clone(), r.device.clone(), r.tag.clone());
                    self.log_cancelled(&recs.iter().map(of).collect::<Vec<_>>(), "the batch was not accepted");
                    return Err(refused(r));
                }
            }
        }
        self.store(who, recs, stopped).map_err(refused)?;
        if !confirms {
            self.run_batch(who, &id).await;
        }
        let mut answer = self.batch(&id);
        if let Some(token) = asked.token {
            answer["token"] = json!(token);
        }
        Ok(answer)
    }

    /// What is checked once for the batch.
    fn admit_batch(&self, who: &Principal, batch: &NewBatch) -> Result<Timestamp, Refusal> {
        let now = self.admit(who, &batch.idempotency_key, batch.client_time)?;
        if batch.items.is_empty() || batch.items.len() > MAX_BATCH {
            return refuse(Code::BadRequest, format!("a batch has 1 to {MAX_BATCH} items (got {})", batch.items.len()));
        }
        for (n, i) in batch.items.iter().enumerate() {
            if batch.items[..n].iter().any(|b| b.device == i.device && b.tag == i.tag) {
                return refuse(Code::BadRequest, format!("{}#{} is in the batch twice", i.device, i.tag));
            }
        }
        // every value would say the same
        self.takes_from(&who.via)?;
        self.may_ask(who, now)?;
        Ok(now)
    }

    /// The checks of every value, to the last one, so that all that is wrong is said at once.
    async fn check_batch(&self, who: &Principal, items: &[BatchItem]) -> Result<Vec<Checked>, BatchRefusal> {
        let (mut checked, mut said, mut first) = (Vec::new(), Vec::new(), None);
        for (n, i) in items.iter().enumerate() {
            let to_the_device = items[..n].iter().filter(|b| b.device == i.device).count() as i64;
            let ahead = Ahead { to_the_device, all: n as i64 };
            let c = self.checks(&[who], &i.device, &i.tag, &i.value, ahead).await;
            let c = c.and_then(|c| match c.grant.confirm {
                Confirm::TwoPerson => refuse(
                    Code::BadRequest,
                    format!("{} needs a second person to approve it: ask for it on its own", i.tag),
                ),
                _ => Ok(c),
            });
            let mut item =
                json!({"device": i.device, "tag": i.tag, "requested": i.value, "reason": null, "message": null});
            match c {
                Ok(c) => checked.push(c),
                Err(r) => {
                    let r = self.refused(who, &i.device, &i.tag, r, first.is_none());
                    item["reason"] = json!(r.code.as_str());
                    item["message"] = json!(r.message);
                    first.get_or_insert(Refusal { message: format!("{}#{}: {}", i.device, i.tag, r.message), ..r });
                }
            }
            said.push(item);
        }
        match first {
            None => Ok(checked),
            Some(refusal) => Err(BatchRefusal { refusal, items: said }),
        }
    }

    /// Confirm a batch: its token, and its values typed again in the same order.
    pub async fn confirm_batch(
        &self,
        who: &Principal,
        id: &str,
        token: &str,
        values: &[Json],
    ) -> Result<Json, Refusal> {
        let ids = self.ids_of(id);
        let (device, tag) = ids.first().map_or_else(|| ("?".into(), "?".into()), |first| self.target_of(first));
        let now = self.now();
        let expired = ids.iter().filter(|r| self.expire_if_due(r, now)).count();
        let taken = if expired > 0 {
            refuse(Code::Expired, "the preview expired; ask again")
        } else {
            self.take_batch(who, id, token, values)
        };
        taken.map_err(|r| self.refused_by(who, &device, &tag, r))?;
        self.run_batch(who, id).await;
        Ok(self.batch(id))
    }

    /// All or nothing, in one step: a second confirm finds nothing that waits.
    fn take_batch(&self, who: &Principal, id: &str, token: &str, values: &[Json]) -> Result<(), Refusal> {
        let mut inner = lock(&self.inner);
        let mut recs: Vec<&mut Record> = inner.records.iter_mut().filter(|r| r.batch.as_deref() == Some(id)).collect();
        if recs.is_empty() {
            return refuse(Code::State, format!("unknown batch {id:?}"));
        }
        if recs[0].principal.name != who.name {
            return refuse(Code::NotRequester, "only the principal that asked may confirm");
        }
        if let Some(r) = recs.iter().find(|r| r.state != State::Previewed) {
            return refuse(
                Code::State,
                format!("{} of the batch is {}, not waiting for a confirmation", r.tag, r.state.as_str()),
            );
        }
        if !recs.iter().all(|r| r.token.as_deref().is_some_and(|t| ct_eq(t, token))) {
            return refuse(Code::Token, "the confirmation token is wrong");
        }
        if !recs.iter().map(|r| &r.value).eq(values) {
            return refuse(Code::Token, "the values differ from the preview");
        }
        for r in &mut recs {
            r.token = None;
            r.state = State::Sending;
        }
        Ok(())
    }

    /// Write the values of a batch one after the other, each as a request of its own: checked again, one frame, read back. It
    /// stops at the first one that is not written for certain, and what is behind that one is cancelled. Nothing that was written
    /// is taken back: a PLC has no transaction over several values.
    async fn run_batch(&self, who: &Principal, id: &str) {
        let ids = self.ids_of(id);
        for (n, one) in ids.iter().enumerate() {
            let (device, tag) = self.target_of(one);
            if let Err(r) = self.execute(one, who, None).await {
                self.refused_by(who, &device, &tag, r);
            }
            let written = self.with_record(one, |r, _| r.state == State::Written);
            if written == Some(true) {
                continue;
            }
            let rest = &ids[n + 1..];
            let mut cancelled = Vec::new();
            for r in lock(&self.inner).records.iter_mut().filter(|r| rest.contains(&r.id)) {
                r.state = State::Cancelled;
                r.result = Some(json!({"note": BATCH_STOPPED}));
                cancelled.push((r.principal.clone(), r.id.clone(), r.device.clone(), r.tag.clone()));
            }
            self.log_cancelled(&cancelled, BATCH_STOPPED);
            return;
        }
    }

    /// The requests of a batch, in its order.
    fn ids_of(&self, batch: &str) -> Vec<String> {
        let inner = lock(&self.inner);
        inner.records.iter().filter(|r| r.batch.as_deref() == Some(batch)).map(|r| r.id.clone()).collect()
    }

    /// A batch as it is now. `state` is `written` only when every value is; `stopped` says that some may be and some are not.
    fn batch(&self, id: &str) -> Json {
        let inner = lock(&self.inner);
        let recs: Vec<&Record> = inner.records.iter().filter(|r| r.batch.as_deref() == Some(id)).collect();
        let all = |s: State| recs.iter().all(|r| r.state == s);
        let state = [State::Previewed, State::Written, State::Cancelled, State::Expired].into_iter().find(|s| all(*s));
        let going = recs.iter().any(|r| r.state == State::Sending);
        let state = if going { "sending" } else { state.map_or("stopped", State::as_str) };
        json!({"batch_id": id, "state": state, "expires_at": recs.first().and_then(|r| r.expires).map(iso),
               "written": recs.iter().filter(|r| r.state == State::Written).count(),
               "items": recs.iter().map(|r| Self::reply(r, None)).collect::<Vec<_>>()})
    }

    fn with_record<T>(&self, id: &str, f: impl FnOnce(&mut Record, &mut Inner) -> T) -> Option<T> {
        let mut inner = lock(&self.inner);
        let idx = inner.records.iter().position(|r| r.id == id)?;
        // take the record out so `f` can use the rest of the state, then put it back in place
        let mut rec = inner.records.remove(idx);
        let out = f(&mut rec, &mut inner);
        inner.records.insert(idx, rec);
        Some(out)
    }

    /// `single`: the second step, with the token and the value typed again.
    pub async fn confirm(&self, who: &Principal, id: &str, token: &str, value: &Json) -> Result<Json, Refusal> {
        let (device, tag) = self.target_of(id);
        match self.confirm_inner(who, id, token, value).await {
            Ok(v) => Ok(v),
            Err(r) => Err(self.refused_by(who, &device, &tag, r)),
        }
    }

    fn target_of(&self, id: &str) -> (String, String) {
        lock(&self.inner)
            .records
            .iter()
            .find(|r| r.id == id)
            .map(|r| (r.device.clone(), r.tag.clone()))
            .unwrap_or_else(|| ("?".into(), "?".into()))
    }

    /// Expire a waiting request whose time is up; true if it was.
    fn expire_if_due(&self, id: &str, now: Timestamp) -> bool {
        let expired = self
            .with_record(id, |r, _| {
                if r.state.waiting() && r.expires.is_some_and(|e| now > e) {
                    r.state = State::Expired;
                    Some((r.principal.clone(), r.device.clone(), r.tag.clone()))
                } else {
                    None
                }
            })
            .flatten();
        if let Some((p, device, tag)) = expired {
            let mut d = Map::new();
            d.insert("request_id".into(), json!(id));
            d.insert("reason".into(), json!("expired"));
            self.audit_best_effort(&p, "write.cancelled", &format!("{device}#{tag}"), d);
            true
        } else {
            false
        }
    }

    async fn confirm_inner(&self, who: &Principal, id: &str, token: &str, value: &Json) -> Result<Json, Refusal> {
        let now = self.now();
        if self.expire_if_due(id, now) {
            return refuse(Code::Expired, "the preview expired; ask again");
        }
        // Take the token in one step: a second confirm sees `sending` and is refused.
        let taken = self.with_record(id, |r, _| {
            if r.principal.name != who.name {
                return Err(Refusal::new(Code::NotRequester, "only the principal that asked may confirm"));
            }
            if r.batch.is_some() {
                return Err(Refusal::new(Code::State, "it is one value of a batch, which is confirmed as a whole"));
            }
            if r.state != State::Previewed || r.confirm != Confirm::Single {
                return Err(Refusal::new(
                    Code::State,
                    format!("the request is {}, not waiting for a confirmation", r.state.as_str()),
                ));
            }
            if !r.token.as_deref().is_some_and(|t| ct_eq(t, token)) {
                return Err(Refusal::new(Code::Token, "the confirmation token is wrong"));
            }
            if &r.value != value {
                return Err(Refusal::new(Code::Token, "the value differs from the preview"));
            }
            r.token = None;
            r.state = State::Sending;
            Ok(())
        });
        let Some(taken) = taken else { return refuse(Code::State, format!("unknown request {id:?}")) };
        taken?;
        self.execute(id, who, None).await
    }

    /// `two_person`: the second principal approves.
    pub async fn approve(&self, who: &Principal, id: &str) -> Result<Json, Refusal> {
        let (device, tag) = self.target_of(id);
        match self.approve_inner(who, id, &device).await {
            Ok(v) => Ok(v),
            Err(r) => Err(self.refused_by(who, &device, &tag, r)),
        }
    }

    async fn approve_inner(&self, who: &Principal, id: &str, device: &str) -> Result<Json, Refusal> {
        let now = self.now();
        if !who.role.somewhere().has(Permission::ApproveWrites) {
            return refuse(Code::Role, format!("role {} may not approve writes", who.role.as_str()));
        }
        if !who.role.has_at(Permission::Read, station_of(device)) {
            return refuse(Code::State, format!("unknown request {id:?}"));
        }
        may_at(who, Permission::ApproveWrites, device, "approve writes")?;
        if self.expire_if_due(id, now) {
            return refuse(Code::Expired, "the request expired");
        }
        let taken = self.with_record(id, |r, _| {
            if r.principal.name.eq_ignore_ascii_case(&who.name) {
                return Err(Refusal::new(
                    Code::SamePrincipal,
                    "the approver must be a different principal than the requester",
                ));
            }
            if r.state != State::Pending || r.confirm != Confirm::TwoPerson {
                return Err(Refusal::new(
                    Code::State,
                    format!("the request is {}, not waiting for an approval", r.state.as_str()),
                ));
            }
            r.state = State::Sending;
            r.approver = Some(who.name.clone());
            Ok(r.principal.clone())
        });
        let Some(taken) = taken else { return refuse(Code::State, format!("unknown request {id:?}")) };
        self.execute(id, &taken?, Some(who)).await
    }

    /// The requester (or somebody who may maintain) cancels a waiting request, and with one value of a batch all of it.
    pub fn cancel(&self, who: &Principal, id: &str) -> Result<Json, Refusal> {
        let now = self.now();
        if self.expire_if_due(id, now) {
            return refuse(Code::Expired, "the request expired");
        }
        let cancelled = {
            let mut inner = lock(&self.inner);
            let Some(r) = inner.records.iter().find(|r| r.id == id) else {
                return refuse(Code::State, format!("unknown request {id:?}"));
            };
            if r.principal.name != who.name && !who.role.has(Permission::Maintain) {
                return refuse(
                    Code::NotRequester,
                    "only the requester or somebody with the permission plc.maintain may cancel",
                );
            }
            if !r.state.waiting() {
                return refuse(Code::State, format!("the request is {}, nothing to cancel", r.state.as_str()));
            }
            let batch = r.batch.clone();
            inner.cancel(|r| r.id == id || batch.is_some() && r.batch == batch)
        };
        for (_, id, device, tag) in &cancelled {
            let mut d = Map::new();
            d.insert("request_id".into(), json!(id));
            d.insert("reason".into(), json!("cancelled"));
            d.insert("cancelled_by".into(), json!(who.name));
            self.audit_best_effort(who, "write.cancelled", &format!("{device}#{tag}"), d);
        }
        Ok(self.get(id).unwrap_or(Json::Null))
    }

    fn set_state(&self, id: &str, state: State, result: Option<Json>) {
        self.with_record(id, |r, inner| {
            r.state = state;
            r.result = result;
            match state {
                State::Written => inner.counters.written += 1,
                State::Unknown => inner.counters.unknown += 1,
                State::Failed | State::ReadBackMismatch => inner.counters.failed += 1,
                _ => {}
            }
        });
    }

    /// Everybody a write needs still has the account they asked or approved with, and its role.
    /// A client of an interface that has no accounts answers for itself.
    fn have_accounts<'a>(&self, people: impl IntoIterator<Item = &'a Principal>) -> Result<(), Refusal> {
        for who in people {
            match &who.via {
                Via::OpcUa(caller) => caller.stands()?,
                Via::Rest if (self.people)(who) => {}
                Via::Rest => {
                    return refuse(
                        Code::Account,
                        format!(
                            "{} has no enabled account with the role {} any more, or somebody else has changed it meanwhile",
                            who.name,
                            who.role.as_str()
                        ),
                    )
                }
            }
        }
        Ok(())
    }

    /// The writes that have begun have their outcome in the audit log. For the end of the node, when nothing is sent any more: a write whose
    /// client has gone is waited for by nobody else.
    pub async fn settled(&self) {
        drop(self.under_way.write().await);
    }

    fn device_lock(&self, device: &str) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.device_locks).entry(device.to_string()).or_default().clone()
    }

    /// Checks again, the accounts of the people, the audit's "sending" line, the one attempt on the wire with the last look before
    /// it, the read-back and the audit's "done" line, all under the device's lock so writes to one device go out one at a time,
    /// in order.
    async fn execute(&self, id: &str, requester: &Principal, approver: Option<&Principal>) -> Result<Json, Refusal> {
        let (device_id, tag_name, value, idem, confirm, revision, pin, batch) = {
            let inner = lock(&self.inner);
            let r = inner.records.iter().find(|r| r.id == id).expect("the record exists");
            let (value, revision, pin) = (r.value.clone(), r.revision.clone(), r.pin.clone());
            (r.device.clone(), r.tag.clone(), value, r.idem.clone(), r.confirm, revision, pin, r.batch.clone())
        };
        let _under_way = self.under_way.read().await;
        let guard = self.device_lock(&device_id);
        let _held = guard.lock().await;
        let now = self.now();
        let people: Vec<&Principal> = [requester].into_iter().chain(approver).collect();
        let have_accounts = || self.have_accounts(people.iter().copied());
        // what somebody confirmed is bound to the config and the identity pin of its preview
        let bound = || {
            let same = || {
                let (now, device) = self.host.running(&device_id);
                now == revision && device.and_then(|d| d.writes.and_then(|w| w.identity)) == pin
            };
            match confirm {
                Confirm::Single if !same() => {
                    refuse(Code::Token, "the configuration changed since the preview, so the token is void")
                }
                // all of a batch belongs to one configuration, also what nobody has to confirm
                _ if (confirm == Confirm::TwoPerson || batch.is_some()) && !same() => {
                    refuse(Code::State, "the configuration changed since the request")
                }
                _ => Ok(()),
            }
        };
        let checked = match bound() {
            Ok(()) => self.checks(&people, &device_id, &tag_name, &value, Ahead::default()).await,
            Err(void) => Err(void),
        };
        // a request that nobody had to confirm is bound to that: a grant that wants a confirmation by now has none (D-754)
        let as_asked = |c: &Checked| {
            if confirmation(requester, &c.grant) != confirm {
                return refuse(Code::State, "the configuration changed since the request");
            }
            Ok(())
        };
        // after the checks, which wait for the device
        let c = match checked
            .and_then(|c| bound().and_then(|()| as_asked(&c)).and_then(|()| have_accounts()).map(|()| c))
        {
            Ok(c) => c,
            Err(r) => {
                self.set_state(id, State::Refused, Some(json!({"reason": r.code.as_str(), "message": r.message})));
                return Err(r);
            }
        };
        let mut detail = self.detail_of(requester, &c, &idem, approver.map(|a| a.name.as_str()), now);
        detail.insert("request_id".into(), json!(id));
        if let Some(batch) = &batch {
            detail.insert("batch_id".into(), json!(batch));
        }
        let target = format!("{}#{}", c.device.id, c.tag.name);
        if let Err(e) = self.audit_line(requester, c.revision.clone(), "write.sending", &target, detail.clone()) {
            let r = Refusal::new(Code::AuditUnavailable, format!("the audit line could not be written: {e}"));
            self.set_state(id, State::Refused, Some(json!({"reason": r.code.as_str(), "message": r.message})));
            return Err(r);
        }
        lock(&self.inner).limiter.count(now, &requester.key(), &device_id, &format!("{device_id}/{tag_name}"));
        let frame = WriteFrame::new(&c.device, &c.tag, c.validated.raw.clone());
        let started = Instant::now();
        // everything that can have changed while the write waited for the disk and for the wire
        let checks = |device: &Device| {
            self.checks_now(&people, &device_id, &tag_name, &value, &[&c.device, device])?;
            have_accounts()
        };
        let switches = || self.switched_on().and_then(|()| self.active());
        let outcome = self.host.send(&device_id, &frame, Look { checks: &checks, switches: &switches }).await;
        let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
        // whoever was next for the wire was woken on this thread, which the line `write.done` keeps until the disk has it
        tokio::task::yield_now().await;
        // why nothing was sent, when nothing was
        let unsent = match &outcome {
            Err(refusal) => Some((refusal.code, refusal.message.as_str())),
            Ok(WriteOutcome::NotSent { reason }) => Some((Code::NotSent, reason.as_str())),
            Ok(_) => None,
        };
        // what the device holds now, to decide an unknown outcome and to compare a written one
        let may_be_there = matches!(outcome, Ok(WriteOutcome::Written { .. } | WriteOutcome::Unknown { .. }));
        let mut read_back = None;
        if c.grant.read_back && may_be_there {
            read_back = self.host.read_back(&device_id, &tag_name).await;
            // a reload in the meantime: what is read where the tag is now says nothing about this write (D-754)
            if self.host.device(&device_id).as_ref() != Some(&c.device) {
                read_back = None;
            }
        }
        let matches_request = read_back.as_ref().is_some_and(|tv| self.read_back_matches(&c, tv));
        let read_back_json = match (&read_back, c.grant.read_back) {
            (_, false) => json!("not requested"),
            (Some(tv), _) => {
                json!({"value": value_json(&tv.value), "quality": tv.quality.as_str(), "matches": matches_request})
            }
            (None, _) => json!("unavailable"),
        };
        let (state, wire, note): (State, String, Option<String>) = match &outcome {
            Ok(WriteOutcome::Written { wire }) => {
                if c.grant.read_back
                    && read_back.as_ref().is_some_and(|tv| tv.quality == Quality::Good)
                    && !matches_request
                {
                    tracing::warn!(device = %device_id, tag = %tag_name, "write.read_back_mismatch");
                    (State::ReadBackMismatch, wire.clone(), None)
                } else {
                    (State::Written, wire.clone(), None)
                }
            }
            Ok(WriteOutcome::Rejected { wire }) => (State::Failed, wire.clone(), None),
            Ok(WriteOutcome::NotSent { .. }) | Err(_) => {
                (State::Refused, "not sent".into(), unsent.map(|(_, why)| why.to_string()))
            }
            Ok(WriteOutcome::Unknown { reason }) => {
                if matches_request {
                    (State::Written, "unknown, confirmed by the read-back".into(), Some(reason.clone()))
                } else {
                    (State::Unknown, "unknown".into(), Some(reason.clone()))
                }
            }
        };
        let reason = unsent.map(|(code, _)| code.as_str());
        let mut done = detail;
        done.insert("outcome".into(), json!(state.as_str()));
        done.insert("wire_status".into(), json!(wire));
        done.insert("read_back".into(), read_back_json.clone());
        done.insert("latency_ms".into(), json!((latency_ms * 10.0).round() / 10.0));
        if let Some(n) = &note {
            done.insert("note".into(), json!(n));
        }
        if let Some(reason) = reason {
            done.insert("reason".into(), json!(reason));
        }
        if let Err(e) = self.audit_line(requester, c.revision.clone(), "write.done", &target, done) {
            // how it ended is recorded in the next line that can be written
            lock(&self.unlogged).push(format!("{id}: {} ({wire})", state.as_str()));
            tracing::error!(event = "write.audit_failed", error = %e, request = id, "the outcome of a write could not be audited");
        }
        let mut result = json!({"outcome": state.as_str(), "wire_status": wire, "read_back": read_back_json, "latency_ms": (latency_ms * 10.0).round() / 10.0, "note": note});
        if let Some(reason) = reason {
            result["reason"] = json!(reason);
        }
        self.set_state(id, state, Some(result));
        if state == State::Refused {
            lock(&self.inner).counters.refused += 1;
        }
        if let Some((code, why)) = unsent {
            return Err(Refusal { recorded: true, ..Refusal::new(code, format!("nothing was sent: {why}")) });
        }
        match &outcome {
            Ok(WriteOutcome::Rejected { wire }) => {
                Err(Refusal::new(Code::DeviceRejected, format!("the device refused the write: {wire}")))
            }
            _ => Ok(self.get(id).unwrap_or(Json::Null)),
        }
    }

    fn read_back_matches(&self, c: &Checked, tv: &TagValue) -> bool {
        let (Some(got), true) = (tv.value.as_ref(), tv.quality == Quality::Good) else { return false };
        match (&c.validated.eng, got) {
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Str(a), Value::Str(b)) => a == b,
            (_, g) => {
                let (Some(want), Some(g)) = (c.validated.effective.or_else(|| c.validated.eng.as_f64()), g.as_f64())
                else {
                    return false;
                };
                // D-780: both sides are whole numbers rounded the same way, so only the same one confirms
                if c.tag.scale_dtype().is_some_and(|d| d.int_range().is_some()) {
                    return want == g;
                }
                let quantum = match (&c.tag.scale, c.tag.dtype) {
                    (Some(s), d) if !matches!(d, crate::config::DType::Float32 | crate::config::DType::Float64) => {
                        let span = (s.raw_hi - s.raw_lo).abs();
                        if span == 0.0 {
                            0.0
                        } else {
                            (s.eng_hi - s.eng_lo).abs() / span * 0.5
                        }
                    }
                    _ => 0.0,
                };
                (want - g).abs() <= 1e-5 * want.abs().max(1.0) + quantum
            }
        }
    }

    // --- queries ----------------------------------------------------------------

    pub fn get(&self, id: &str) -> Option<Json> {
        lock(&self.inner).records.iter().find(|r| r.id == id).map(|r| Self::reply(r, None))
    }

    /// [`get`](Self::get) for `who`, who hears only of the stations they have access to.
    pub fn get_for(&self, who: &Principal, id: &str) -> Option<Json> {
        self.get(id).filter(|r| r["device"].as_str().is_some_and(|d| who.role.has_at(Permission::Read, station_of(d))))
    }

    /// Waiting requests (`state=pending`), all requests, or the ones in `state`, of the stations that `who` has access to.
    pub fn list_for(&self, who: &Principal, state: Option<&str>) -> Vec<Json> {
        let is_seen = |r: &Json| r["device"].as_str().is_some_and(|d| who.role.has_at(Permission::Read, station_of(d)));
        self.list(state).into_iter().filter(is_seen).collect()
    }

    pub fn list(&self, state: Option<&str>) -> Vec<Json> {
        let now = self.now();
        let ids: Vec<String> =
            lock(&self.inner).records.iter().filter(|r| r.state.waiting()).map(|r| r.id.clone()).collect();
        for id in ids {
            self.expire_if_due(&id, now);
        }
        let inner = lock(&self.inner);
        inner
            .records
            .iter()
            .rev()
            .filter(|r| match state {
                None | Some("all") => true,
                Some("pending") => r.state.waiting(),
                Some(s) => r.state.as_str() == s,
            })
            .map(|r| Self::reply(r, None))
            .collect()
    }

    /// Every tag with a write grant as it runs: its rules, its value now, the last request for it, and whether `who` could ask for a
    /// write at this moment, or the first reason why not. It asks no device and counts as no request. What depends on the value that
    /// is asked for (its range, the largest step), on the rate limits and on the identity of the device is found out by the request.
    pub fn writable_tags(&self, who: &Principal) -> Vec<Json> {
        let node = self.takes_from(&who.via).and_then(|()| self.may_ask(who, self.now()));
        let last: HashMap<(String, String), Json> = {
            let inner = lock(&self.inner);
            // the newest comes last and stays
            let finished = inner.records.iter().filter(|r| !matches!(r.state, State::Previewed | State::Cancelled));
            finished
                .map(|r| {
                    let of = json!({"request_id": r.id, "state": r.state.as_str(), "requested": r.value,
                                    "requested_by": r.principal.name, "created": iso(r.created)});
                    ((r.device.clone(), r.tag.clone()), of)
                })
                .collect()
        };
        let mut out = Vec::new();
        for id in self.host.devices_with_grants() {
            if !who.role.has_at(Permission::Read, station_of(&id)) {
                continue;
            }
            let Some(device) = self.host.device(&id) else { continue };
            let now = self.now();
            for tag in &device.tags {
                let Some(grant) = tag.write.as_deref() else { continue };
                let blocked = node.clone().and_then(|()| {
                    granted(&[who], &device, &tag.name)?;
                    self.host.address_refusal(&device, tag).map_or(Ok(()), Err)?;
                    self.current(&device, tag, now)?;
                    self.conditions(&device, &tag.name, grant, now).map(drop)
                });
                let blocked = blocked.err();
                let value = self.host.tag_value(&id, &tag.name);
                out.push(json!({
                    "device": id, "tag": tag.name, "address": tag.address, "dtype": tag.dtype.as_str(),
                    "units": tag.scale.as_ref().and_then(|s| s.units.clone()),
                    "value": value.as_ref().map_or(Json::Null, |v| value_json(&v.value)),
                    "quality": value.as_ref().map(|v| v.quality.as_str()),
                    "source_ts": value.as_ref().and_then(|v| v.source_ts).map(iso),
                    "write": grant,
                    "can_write": blocked.is_none(),
                    "reason": blocked.as_ref().map(|r| r.code.as_str()),
                    "message": blocked.as_ref().map(|r| r.message.clone()),
                    "last": last.get(&(id.clone(), tag.name.clone())),
                }));
            }
        }
        out
    }

    pub fn status(&self) -> Json {
        let cfg = self.cfg();
        let now = self.now();
        // both ask the disk, so not while this has the lock that the last look takes with the wire of a channel in its hand
        let (kill_switch, audit_head) = (self.kill_file_exists(), self.audit.head());
        let inner = lock(&self.inner);
        let windows: Vec<Json> = inner
            .windows
            .iter()
            .filter(|(_, w)| w.until > now)
            .map(|(d, w)| json!({"device": d, "until": iso(w.until), "reason": w.reason, "opened_by": w.opened_by}))
            .collect();
        json!({
            "built": true,
            "enabled": cfg.enabled,
            "kill_switch": kill_switch,
            "interfaces": cfg.interfaces,
            "manage_grants": cfg.manage_grants,
            "drivers": crate::config::grants::WRITE_DRIVERS,
            "audit_available": self.audit.path().is_some(),
            // the newest audit line's seq and hash: keep it off the node to detect a removed last line
            "audit_head": audit_head.map(|(seq, hash)| json!({"seq": seq, "hash": hash})),
            "waiting": inner.records.iter().filter(|r| r.state.waiting()).count(),
            "maintenance_windows": windows,
            "counters": {"requests": inner.counters.requests, "written": inner.counters.written,
                         "refused": inner.counters.refused, "unknown": inner.counters.unknown,
                         "failed": inner.counters.failed},
        })
    }

    // --- kill switch and maintenance --------------------------------------------

    /// Cancel everything that waits for a confirmation or an approval, and what is in its checks and would wait after them (the kill
    /// switch, `writes.enabled` turning off; [`failover`](Self::failover)). What is confirmed is not touched: its last look decides. A
    /// `writes.disabled` that somebody makes by hand cancels nothing, it only refuses.
    fn cancel_all(&self, stop: Stop) -> usize {
        let cancelled = self.stop_waiting(stop);
        self.log_cancelled(&cancelled, stop.0);
        cancelled.len()
    }

    /// This node is not the active one any more: [`cancel_all`](Self::cancel_all), and another thread writes the lines. Neither the
    /// hand-over nor this node, when it has to take over again, may wait for the disk.
    pub fn failover(self: &Arc<Self>) {
        let cancelled = self.stop_waiting(FAILOVER);
        let service = self.clone();
        tokio::task::spawn_blocking(move || service.log_cancelled(&cancelled, FAILOVER.0));
    }

    fn stop_waiting(&self, stop: Stop) -> Vec<Cancelled> {
        let mut inner = lock(&self.inner);
        inner.stopped = Some((inner.stopped.map_or(1, |(times, _)| times + 1), stop));
        inner.cancel(|_| true)
    }

    /// Cancel what somebody asked for that is still waiting, because their account is gone or another one by now.
    pub fn cancel_of(&self, name: &str, why: &str) -> usize {
        self.cancel_where(why, |record| record.principal.name.eq_ignore_ascii_case(name))
    }

    fn cancel_where(&self, why: &str, is_meant: impl Fn(&Record) -> bool) -> usize {
        let cancelled = lock(&self.inner).cancel(is_meant);
        self.log_cancelled(&cancelled, why);
        cancelled.len()
    }

    fn log_cancelled(&self, cancelled: &[Cancelled], why: &str) {
        for (p, id, device, tag) in cancelled {
            let mut d = Map::new();
            d.insert("request_id".into(), json!(id));
            d.insert("reason".into(), json!(why));
            self.audit_best_effort(p, "write.cancelled", &format!("{device}#{tag}"), d);
        }
    }

    /// The kill switch (RFC 0002 §13): creates `writes.disabled`, cancels what is waiting, refuses new requests.
    /// A frame that is already on the wire finishes and is audited; a write that still waits for the wire is refused by its last
    /// look. [`resume`](Self::resume) takes it away again, and so does deleting the file.
    pub fn kill(&self, who: &Principal, reason: &str) -> Result<Json, Refusal> {
        let text = format!("{} at {} : {}\n", who.name, iso(self.now()), reason);
        let persistent = match engage(&self.kill_file, &text) {
            Ok(()) => true,
            Err(e) => {
                // a file that cannot be created must not leave writes running: hold the switch in memory
                self.killed.store(true, std::sync::atomic::Ordering::SeqCst);
                tracing::error!(event = "write.killswitch_failed", error = %e, "the kill switch file could not be created: writes are off until this process restarts");
                false
            }
        };
        let cancelled = self.cancel_all(KILLSWITCH);
        let mut d = Map::new();
        d.insert("reason".into(), json!(reason));
        d.insert("cancelled".into(), json!(cancelled));
        d.insert("persistent".into(), json!(persistent));
        self.audit_best_effort(who, "write.killswitch", "node", d);
        tracing::error!(event = "write.killswitch", who = %who.name, reason, cancelled, "the write kill switch was turned on");
        let mut out = json!({"kill_switch": true, "cancelled": cancelled, "persistent": persistent});
        if !persistent {
            out["warning"] = json!(format!(
                "writes are off, but {} could not be created, so a restart would turn them on: create it on the node",
                self.kill_file.display()
            ));
        }
        Ok(out)
    }

    /// Take the kill switch away, for whoever may turn writes on. It is in the audit log before it is done, or it is not done. `false`:
    /// it was not on.
    pub fn resume(&self, who: &Principal) -> Result<bool, Refusal> {
        if !who.role.has(Permission::SwitchWrites) {
            return refuse(Code::Role, "turning PLC writes on needs the permission writes.switch");
        }
        if !self.kill_file_exists() {
            return Ok(false);
        }
        self.audit_line(who, self.host.config_revision(), "write.killswitch_off", "node", Map::new()).map_err(|e| {
            Refusal::new(
                Code::AuditUnavailable,
                format!("the audit log cannot be written, so the kill switch stays on: {e}"),
            )
        })?;
        match fs::remove_file(&self.kill_file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return refuse(
                    Code::Killswitch,
                    format!("the kill switch stays on: {}: {e}", self.kill_file.display()),
                );
            }
            _ => self.killed.store(false, std::sync::atomic::Ordering::SeqCst),
        }
        tracing::warn!(event = "write.killswitch_off", who = %who.name, "the write kill switch was taken away");
        Ok(true)
    }

    /// Open a maintenance window on a device (admin): at most `maintenance_max_hours`.
    pub fn open_window(&self, who: &Principal, device: &str, hours: f64, reason: &str) -> Result<Json, Refusal> {
        let cfg = self.cfg();
        let now = self.now();
        let r = (|| {
            if !who.role.has(Permission::Maintain) {
                return refuse(Code::Role, "opening a maintenance window needs the permission plc.maintain");
            }
            if !cfg.enabled {
                return refuse(Code::NodeDisabled, "writes are not enabled on this node");
            }
            if self.kill_file_exists() {
                return refuse(Code::Killswitch, "the kill switch is on");
            }
            if !(hours.is_finite() && hours > 0.0 && hours <= cfg.maintenance_max_hours as f64) {
                return refuse(
                    Code::BadRequest,
                    format!("hours must be above 0 and at most {}", cfg.maintenance_max_hours),
                );
            }
            if reason.trim().is_empty() {
                return refuse(Code::BadRequest, "a reason is required");
            }
            if self.host.device(device).is_none() {
                return refuse(Code::UnknownDevice, format!("unknown device {device:?}"));
            }
            Ok(())
        })();
        if let Err(e) = r {
            return Err(self.refused_by(who, device, "-", e));
        }
        let until = now + Span::from_millis((hours * 3_600_000.0) as i64);
        let mut d = Map::new();
        d.insert("reason".into(), json!(reason));
        d.insert("until".into(), json!(iso(until)));
        d.insert("hours".into(), json!(hours));
        self.audit_line(who, self.host.config_revision(), "write.maintenance_open", device, d)
            .map_err(|e| Refusal::new(Code::AuditUnavailable, format!("the audit line could not be written: {e}")))?;
        lock(&self.inner)
            .windows
            .insert(device.to_string(), Window { until, reason: reason.to_string(), opened_by: who.name.clone() });
        Ok(json!({"device": device, "until": iso(until), "reason": reason}))
    }

    pub fn close_window(&self, who: &Principal, device: &str) -> Result<Json, Refusal> {
        if !who.role.has(Permission::Maintain) {
            return Err(self.refused_by(
                who,
                device,
                "-",
                Refusal::new(Code::Role, "closing a maintenance window needs the permission plc.maintain"),
            ));
        }
        let was = lock(&self.inner).windows.remove(device);
        let mut d = Map::new();
        d.insert("was_open".into(), json!(was.is_some()));
        self.audit_best_effort(who, "write.maintenance_close", device, d);
        Ok(json!({"device": device, "closed": true, "was_open": was.is_some()}))
    }
}

/// Create the file of the kill switch, on the disk before this returns. It is made in place and not renamed into it: a file
/// that a full disk leaves empty is a kill switch all the same.
fn engage(kill_file: &Path, text: &str) -> io::Result<()> {
    let mut file = fs::File::create(kill_file)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    sync_dir(kill_file.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new(".")));
    Ok(())
}
