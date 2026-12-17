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
//!  -> audit "sending" (fail closed) -> Writer::write, once -> read-back -> audit "done"
//! ```
//!
//! State is in memory: a restart cancels everything pending, and a write is sent only from a request that went
//! through confirmation, as one step under the device's lock. A timeout after sending is `unknown`, never
//! `failed`, and nothing is ever retried.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Instant;

use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use serde_json::{json, Map, Value as Json};

use super::interlock::{evaluate, fresh_good, max_age_s};
use super::limits::Limiter;
use super::validate::{validate, Validated};
use super::{Code, Refusal, WriteFrame, WriteHost, WriteOutcome};
use crate::config::audit::{Actor, AuditFilter, AuditLog, Change};
use crate::config::grants::{Confirm, TagWrite, WritesCfg};
use crate::config::{Device, Tag};
use crate::value::{now_utc, Clock, Quality, TagValue, Value};

/// How far a request's own time may be from the node's (RFC 0002 §9, replay).
pub const CLOCK_SKEW_S: i64 = 60;
/// Finished requests kept for `GET /writes` (the audit log has them all).
const KEEP_FINISHED: usize = 500;

/// Who asks: the token's name and role (`operator` or `admin`) and where from.
#[derive(Debug, Clone, PartialEq)]
pub struct Principal {
    pub name: String,
    pub role: String,
    pub client: String,
}

/// A new request.
#[derive(Debug, Clone)]
pub struct NewRequest {
    pub device: String,
    pub tag: String,
    pub value: Json,
    pub idempotency_key: String,
    /// The request's own time (the `Date` header): within [`CLOCK_SKEW_S`] of the node's.
    pub client_time: DateTime<Utc>,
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
    principal: Principal,
    device: String,
    tag: String,
    value: Json,
    token: Option<String>,
    state: State,
    created: DateTime<Utc>,
    expires: Option<DateTime<Utc>>,
    approver: Option<String>,
    revision: String,
    pin: Option<Json>,
    confirm: Confirm,
    idem: String,
    preview: Json,
    result: Option<Json>,
}

struct Window {
    until: DateTime<Utc>,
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

struct Inner {
    records: Vec<Record>,
    limiter: Limiter,
    windows: HashMap<String, Window>,
    idem: HashMap<String, DateTime<Utc>>,
    counters: Counters,
}

/// What the checks found, for the preview, the audit line and the frame.
struct Checked {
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
    audit: Arc<AuditLog>,
    cfg: RwLock<WritesCfg>,
    kill_file: PathBuf,
    clock: Clock,
    inner: Mutex<Inner>,
    device_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// An outcome line that could not be written, carried into the next line (`unlogged_outcome`).
    unlogged: Mutex<Vec<String>>,
    /// The kill switch was thrown and its file could not be created: writes stay off until this process restarts.
    killed: std::sync::atomic::AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn iso(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn refuse<T>(code: Code, msg: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal::new(code, msg))
}

fn value_json(v: &Option<Value>) -> Json {
    v.as_ref().map(Value::to_json).unwrap_or(Json::Null)
}

impl WriteService {
    /// `kill_file` is `writes.disabled` next to the node's config; `audit` must keep a file, or every write is
    /// refused (fail closed).
    pub fn new(
        host: Arc<dyn WriteHost>,
        audit: Arc<AuditLog>,
        cfg: WritesCfg,
        kill_file: PathBuf,
        clock: Option<Clock>,
    ) -> Arc<Self> {
        let clock: Clock = clock.unwrap_or_else(|| Arc::new(now_utc));
        let svc = Arc::new(Self {
            host,
            audit,
            cfg: RwLock::new(cfg),
            kill_file,
            clock,
            inner: Mutex::new(Inner {
                records: Vec::new(),
                limiter: Limiter::default(),
                windows: HashMap::new(),
                idem: HashMap::new(),
                counters: Counters::default(),
            }),
            device_locks: Mutex::new(HashMap::new()),
            unlogged: Mutex::new(Vec::new()),
            killed: std::sync::atomic::AtomicBool::new(false),
        });
        svc.rebuild_idempotency();
        svc
    }

    fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }

    fn cfg(&self) -> WritesCfg {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// A reload gave the node new settings. Turning writes off cancels what is pending.
    pub fn reconfigure(&self, cfg: WritesCfg) {
        let enabled = cfg.enabled;
        let was = std::mem::replace(&mut *self.cfg.write().unwrap_or_else(|e| e.into_inner()), cfg).enabled;
        if !enabled {
            self.cancel_all("writes.enabled turned off");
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
        let since = self.now() - Duration::hours(hours);
        let filter = AuditFilter { action: Some("write.request".into()), ..Default::default() };
        let mut inner = lock(&self.inner);
        for line in self.audit.tail(100_000, 0, &filter) {
            let ts = line
                .get("ts")
                .and_then(Json::as_str)
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&Utc));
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
        Actor { who: p.name.clone(), role: p.role.clone(), via: "rest".into() }
    }

    /// Write one audit line; `Err` when it cannot be written (the caller stops, fail closed).
    fn audit_line(
        &self,
        p: &Principal,
        action: &str,
        target: &str,
        mut detail: Map<String, Json>,
    ) -> Result<(), String> {
        detail.insert("client".into(), json!(p.client));
        detail.insert("active_node".into(), json!(self.host.is_active()));
        let pending: Vec<String> = std::mem::take(&mut *lock(&self.unlogged));
        if !pending.is_empty() {
            detail.insert("unlogged_outcome".into(), json!(pending));
        }
        let change = Change {
            action: action.into(),
            target: target.into(),
            revision: Some(self.host.config_revision()),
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
        if let Err(e) = self.audit_line(p, action, target, detail) {
            tracing::error!(event = "write.audit_failed", error = %e, action, "a write audit line could not be written");
        }
    }

    fn system_principal() -> Principal {
        Principal { name: "system".into(), role: "system".into(), client: "-".into() }
    }

    // --- the checks -------------------------------------------------------------

    fn kill_file_exists(&self) -> bool {
        // a `stat` on every request, never cached (RFC 0002 §13)
        self.killed.load(std::sync::atomic::Ordering::SeqCst) || self.kill_file.exists()
    }

    /// Everything before confirmation. `roles` are the roles that must all be listed by the tag (the requester's,
    /// and the approver's at approval time); `rate_who` is the principal whose buckets count.
    async fn checks(
        &self,
        roles: &[&str],
        rate_who: &str,
        device_id: &str,
        tag_name: &str,
        value: &Json,
        now: DateTime<Utc>,
    ) -> Result<Checked, Refusal> {
        let cfg = self.cfg();
        if !cfg.enabled {
            return refuse(Code::NodeDisabled, "writes are not enabled on this node (writes.enabled)");
        }
        if self.kill_file_exists() {
            return refuse(
                Code::Killswitch,
                "the kill switch is on (writes.disabled exists); only the node can turn writes back on",
            );
        }
        if !cfg.interfaces.iter().any(|i| i == "rest") {
            return refuse(Code::Interface, "REST is not in this node's writes.interfaces");
        }
        let Some(device) = self.host.device(device_id) else {
            return refuse(Code::UnknownDevice, format!("unknown device {device_id:?}"));
        };
        let Some(tag) = device.tags.iter().find(|t| t.name == tag_name && t.enabled).cloned() else {
            return refuse(Code::UnknownTag, format!("{device_id} has no enabled tag {tag_name:?}"));
        };
        if !device.writes.as_ref().is_some_and(|w| w.enabled) {
            return refuse(Code::DeviceDisabled, format!("writes are not enabled on device {device_id}"));
        }
        let Some(grant) = tag.write.as_deref().cloned() else {
            return refuse(Code::NoGrant, format!("{tag_name} has no write grant"));
        };
        if !grant.interfaces.iter().any(|i| i == "rest") {
            return refuse(Code::Interface, format!("{tag_name}'s grant does not list rest"));
        }
        for role in roles {
            if !grant.roles.iter().any(|r| r == role) {
                return refuse(Code::Role, format!("role {role} may not write {tag_name}"));
            }
        }
        if let Some(until) = lock(&self.inner).limiter.suspended(rate_who, now) {
            return refuse(
                Code::Suspended,
                format!("{rate_who} is suspended until {} after repeated refusals", iso(until)),
            );
        }
        if !self.host.is_active() {
            return refuse(Code::Standby, "this node is not the active node");
        }
        if self.audit.path().is_none() {
            return refuse(
                Code::AuditUnavailable,
                "the node keeps no audit file (api.audit_log is empty), so it cannot write",
            );
        }
        let validated = validate(&tag, &grant, value)?;
        if let Some(r) = self.host.address_refusal(&device, &tag) {
            return Err(r);
        }
        // the current value: good and fresh, or no write (RFC 0002 §14.8)
        let age = max_age_s(&device, &tag);
        let current = match self.host.tag_value(device_id, tag_name) {
            Some(tv) if fresh_good(&tv, now, age) => tv,
            _ => {
                return refuse(
                    Code::Stale,
                    format!("{tag_name} has no good value from the last {age:.1} s, so the change cannot be checked"),
                )
            }
        };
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
        let host = self.host.clone();
        let dev_id = device_id.to_string();
        let lookup = move |name: &str| host.tag_value(&dev_id, name);
        let interlocks = evaluate(&device, &grant.interlocks, now, &lookup)?;
        if grant.maintenance_only {
            let open = lock(&self.inner).windows.get(device_id).is_some_and(|w| w.until > now);
            if !open {
                return refuse(
                    Code::MaintenanceClosed,
                    format!("{tag_name} is writable only inside a maintenance window of {device_id}"),
                );
            }
        }
        let limited = lock(&self.inner).limiter.exceeded(
            now,
            rate_who,
            device_id,
            &format!("{device_id}/{tag_name}"),
            grant.max_per_minute,
            &cfg.limits,
        );
        if let Some(code) = limited {
            return refuse(code, "rate limit reached, try again in a minute");
        }
        // the identity: pinned by the engineer, read from the device now
        let identity = self.host.identity(device_id).await;
        match device.writes.as_ref().and_then(|w| w.identity.as_ref()) {
            Some(Json::String(s)) if s == "none" => {}
            Some(Json::Object(pin)) => {
                let Some(seen) = &identity else {
                    return refuse(
                        Code::Identity,
                        "the device's identity could not be read, so it cannot be checked against its pin",
                    );
                };
                for (k, v) in pin {
                    if seen.get(k) != Some(v) {
                        return refuse(
                            Code::Identity,
                            format!("identity {k}: the device reports {:?}, the pin says {v}", seen.get(k)),
                        );
                    }
                }
            }
            _ => return refuse(Code::Identity, "the device has no pinned identity"),
        }
        Ok(Checked { device, tag, grant, validated, current, interlocks, identity })
    }

    // --- shaping ----------------------------------------------------------------

    fn preview(
        &self,
        id: &str,
        c: &Checked,
        confirm: Confirm,
        expires: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Json {
        let age = c.current.source_ts.map(|t| (now - t).num_milliseconds() as f64 / 1000.0);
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

    fn detail_of(&self, c: &Checked, idem: &str, approver: Option<&str>, now: DateTime<Utc>) -> Map<String, Json> {
        let age = c.current.source_ts.map(|t| (now - t).num_milliseconds() as f64 / 1000.0);
        let mut m = Map::new();
        m.insert("interface".into(), json!("rest"));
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
        m.insert("idempotency_key".into(), json!(idem));
        m.insert(
            "confirm".into(),
            json!(match c.grant.confirm {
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
                           "device": rec.device, "tag": rec.tag, "created": iso(rec.created),
                           "expires_at": rec.expires.map(iso), "approver": rec.approver, "preview": rec.preview});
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
        // a failure on the wire was audited by `write.done` already, and says nothing about the client
        if matches!(r.code, Code::NoWriter | Code::NotSent | Code::DeviceRejected | Code::UnknownOutcome) {
            return r;
        }
        let now = self.now();
        {
            let mut inner = lock(&self.inner);
            inner.counters.refused += 1;
            if !matches!(r.code, Code::Suspended | Code::NodeDisabled | Code::Killswitch) {
                let limits = self.cfg().limits;
                if let Some(until) = inner.limiter.refused(now, &p.name, &limits) {
                    tracing::warn!(who = %p.name, until = %iso(until), "write.client_suspended");
                }
            }
        }
        let mut d = Map::new();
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
        let now = self.now();
        if !matches!(who.role.as_str(), "operator" | "admin") {
            return refuse(Code::Role, format!("role {} may not write", who.role));
        }
        if req.idempotency_key.trim().is_empty() || req.idempotency_key.len() > 200 {
            return refuse(Code::BadRequest, "the Idempotency-Key header is required (1 to 200 characters)");
        }
        let skew = (now - req.client_time).num_seconds().abs();
        if skew > CLOCK_SKEW_S {
            return refuse(
                Code::Replay,
                format!("the request's time is {skew} s from the node's (at most {CLOCK_SKEW_S})"),
            );
        }
        let c = self.checks(&[&who.role], &who.name, &req.device, &req.tag, &req.value, now).await?;
        let cfg = self.cfg();
        {
            let mut inner = lock(&self.inner);
            let keep = now - Duration::hours(cfg.idempotency_hours);
            inner.idem.retain(|_, t| *t >= keep);
            // check and reserve in one step: two requests with one key at the same moment cannot both pass
            if inner.idem.contains_key(&req.idempotency_key) {
                return refuse(Code::Replay, "this Idempotency-Key was used before");
            }
            inner.idem.insert(req.idempotency_key.clone(), now);
        }
        let confirm = c.grant.confirm;
        let id = format!("w_{}", random_hex(8));
        let expires = match confirm {
            Confirm::Single => Some(now + Duration::seconds(cfg.confirm_ttl_s)),
            Confirm::TwoPerson => Some(now + Duration::seconds(cfg.two_person_ttl_s)),
            Confirm::None => None,
        };
        let preview = self.preview(&id, &c, confirm, expires, now);
        let mut detail = self.detail_of(&c, &req.idempotency_key, None, now);
        detail.insert(
            "state".into(),
            json!(match confirm {
                Confirm::None => "executing",
                Confirm::Single => "previewed",
                Confirm::TwoPerson => "pending",
            }),
        );
        detail.insert("request_id".into(), json!(id));
        self.audit_line(who, "write.request", &format!("{}#{}", c.device.id, c.tag.name), detail).map_err(|e| {
            // nothing was accepted: the key is free again
            lock(&self.inner).idem.remove(&req.idempotency_key);
            Refusal::new(Code::AuditUnavailable, format!("the audit line could not be written: {e}"))
        })?;
        let token = (confirm == Confirm::Single).then(|| random_hex(32));
        let mut rec = Record {
            id: id.clone(),
            principal: who.clone(),
            device: req.device.clone(),
            tag: req.tag.clone(),
            value: req.value.clone(),
            token: token.clone(),
            state: match confirm {
                Confirm::Single => State::Previewed,
                Confirm::TwoPerson => State::Pending,
                Confirm::None => State::Sending,
            },
            created: now,
            expires,
            approver: None,
            revision: self.host.config_revision(),
            pin: c.device.writes.as_ref().and_then(|w| w.identity.clone()),
            confirm,
            idem: req.idempotency_key.clone(),
            preview: preview.clone(),
            result: None,
        };
        {
            let mut inner = lock(&self.inner);
            if confirm == Confirm::None {
                rec.state = State::Sending;
            }
            inner.records.push(rec);
            Self::trim(&mut inner);
        }
        match confirm {
            Confirm::Single => {
                let rec = lock(&self.inner)
                    .records
                    .iter()
                    .find(|r| r.id == id)
                    .map(|r| Self::reply(r, Some(json!({"token": token}))));
                Ok(rec.expect("just stored"))
            }
            Confirm::TwoPerson => Ok(lock(&self.inner)
                .records
                .iter()
                .find(|r| r.id == id)
                .map(|r| Self::reply(r, None))
                .expect("just stored")),
            Confirm::None => self.execute(&id, who, None).await,
        }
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
    fn expire_if_due(&self, id: &str, now: DateTime<Utc>) -> bool {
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
            Ok((r.revision.clone(), r.pin.clone(), r.device.clone()))
        });
        let Some(taken) = taken else { return refuse(Code::State, format!("unknown request {id:?}")) };
        let (revision, pin, device) = taken?;
        // the token is bound to the config and the identity pin it was issued under
        let bound = self.host.config_revision() == revision
            && self.host.device(&device).and_then(|d| d.writes.and_then(|w| w.identity)) == pin;
        if !bound {
            self.set_state(id, State::Refused, Some(json!({"reason": Code::Token.as_str()})));
            return refuse(Code::Token, "the configuration changed since the preview, so the token is void");
        }
        self.execute(id, who, None).await
    }

    /// `two_person`: the second principal approves.
    pub async fn approve(&self, who: &Principal, id: &str) -> Result<Json, Refusal> {
        let (device, tag) = self.target_of(id);
        match self.approve_inner(who, id).await {
            Ok(v) => Ok(v),
            Err(r) => Err(self.refused_by(who, &device, &tag, r)),
        }
    }

    async fn approve_inner(&self, who: &Principal, id: &str) -> Result<Json, Refusal> {
        let now = self.now();
        if !matches!(who.role.as_str(), "operator" | "admin") {
            return refuse(Code::Role, format!("role {} may not approve writes", who.role));
        }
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
            Ok((r.principal.clone(), r.value.clone(), r.revision.clone(), r.pin.clone(), r.device.clone()))
        });
        let Some(taken) = taken else { return refuse(Code::State, format!("unknown request {id:?}")) };
        let (requester, _value, revision, pin, device) = taken?;
        let bound = self.host.config_revision() == revision
            && self.host.device(&device).and_then(|d| d.writes.and_then(|w| w.identity)) == pin;
        if !bound {
            self.set_state(id, State::Refused, Some(json!({"reason": Code::State.as_str()})));
            return refuse(Code::State, "the configuration changed since the request");
        }
        self.execute(id, &requester, Some(who)).await
    }

    /// The requester (or an admin) cancels a waiting request.
    pub fn cancel(&self, who: &Principal, id: &str) -> Result<Json, Refusal> {
        let now = self.now();
        if self.expire_if_due(id, now) {
            return refuse(Code::Expired, "the request expired");
        }
        let out = self.with_record(id, |r, _| {
            if r.principal.name != who.name && who.role != "admin" {
                return Err(Refusal::new(Code::NotRequester, "only the requester or an admin may cancel"));
            }
            if !r.state.waiting() {
                return Err(Refusal::new(
                    Code::State,
                    format!("the request is {}, nothing to cancel", r.state.as_str()),
                ));
            }
            r.state = State::Cancelled;
            r.token = None;
            Ok((r.principal.clone(), r.device.clone(), r.tag.clone()))
        });
        let Some(out) = out else { return refuse(Code::State, format!("unknown request {id:?}")) };
        let (_, device, tag) = out?;
        let mut d = Map::new();
        d.insert("request_id".into(), json!(id));
        d.insert("reason".into(), json!("cancelled"));
        d.insert("cancelled_by".into(), json!(who.name));
        self.audit_best_effort(who, "write.cancelled", &format!("{device}#{tag}"), d);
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

    fn device_lock(&self, device: &str) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.device_locks).entry(device.to_string()).or_default().clone()
    }

    /// Checks again, the audit's "sending" line, the one attempt on the wire, the read-back and the audit's
    /// "done" line, all under the device's lock so writes to one device go out one at a time, in order.
    async fn execute(&self, id: &str, requester: &Principal, approver: Option<&Principal>) -> Result<Json, Refusal> {
        let (device_id, tag_name, value, idem) = {
            let inner = lock(&self.inner);
            let r = inner.records.iter().find(|r| r.id == id).expect("the record exists");
            (r.device.clone(), r.tag.clone(), r.value.clone(), r.idem.clone())
        };
        let guard = self.device_lock(&device_id);
        let _held = guard.lock().await;
        let now = self.now();
        let mut roles = vec![requester.role.as_str()];
        if let Some(a) = approver {
            roles.push(a.role.as_str());
        }
        let c = match self.checks(&roles, &requester.name, &device_id, &tag_name, &value, now).await {
            Ok(c) => c,
            Err(r) => {
                self.set_state(id, State::Refused, Some(json!({"reason": r.code.as_str(), "message": r.message})));
                return Err(r);
            }
        };
        let mut detail = self.detail_of(&c, &idem, approver.map(|a| a.name.as_str()), now);
        detail.insert("request_id".into(), json!(id));
        let target = format!("{}#{}", c.device.id, c.tag.name);
        if let Err(e) = self.audit_line(requester, "write.sending", &target, detail.clone()) {
            let r = Refusal::new(Code::AuditUnavailable, format!("the audit line could not be written: {e}"));
            self.set_state(id, State::Refused, Some(json!({"reason": r.code.as_str(), "message": r.message})));
            return Err(r);
        }
        lock(&self.inner).limiter.count(now, &requester.name, &device_id, &format!("{device_id}/{tag_name}"));
        let frame = WriteFrame::new(&c.device, &c.tag, c.validated.raw.clone());
        let started = Instant::now();
        let outcome = self.host.send(&device_id, &frame).await;
        let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
        // what the device holds now, to decide an unknown outcome and to compare a written one
        let read_back =
            if c.grant.read_back && !matches!(outcome, WriteOutcome::NotSent { .. } | WriteOutcome::Rejected { .. }) {
                self.host.read_back(&device_id, &tag_name).await
            } else {
                None
            };
        let matches_request = read_back.as_ref().is_some_and(|tv| self.read_back_matches(&c, tv));
        let read_back_json = match (&read_back, c.grant.read_back) {
            (_, false) => json!("not requested"),
            (Some(tv), _) => {
                json!({"value": value_json(&tv.value), "quality": tv.quality.as_str(), "matches": matches_request})
            }
            (None, _) => json!("unavailable"),
        };
        let (state, wire, note): (State, String, Option<String>) = match &outcome {
            WriteOutcome::Written { wire } => {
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
            WriteOutcome::Rejected { wire } => (State::Failed, wire.clone(), None),
            WriteOutcome::NotSent { reason } => (State::Refused, "not sent".into(), Some(reason.clone())),
            WriteOutcome::Unknown { reason } => {
                if matches_request {
                    (State::Written, "unknown, confirmed by the read-back".into(), Some(reason.clone()))
                } else {
                    (State::Unknown, "unknown".into(), Some(reason.clone()))
                }
            }
        };
        let mut done = detail;
        done.insert("outcome".into(), json!(state.as_str()));
        done.insert("wire_status".into(), json!(wire));
        done.insert("read_back".into(), read_back_json.clone());
        done.insert("latency_ms".into(), json!((latency_ms * 10.0).round() / 10.0));
        if let Some(n) = &note {
            done.insert("note".into(), json!(n));
        }
        if let Err(e) = self.audit_line(requester, "write.done", &target, done) {
            // the write happened; it is recorded in the next line that can be written
            lock(&self.unlogged).push(format!("{id}: {} ({wire})", state.as_str()));
            tracing::error!(event = "write.audit_failed", error = %e, request = id, "the outcome of a write could not be audited");
        }
        let result = json!({"outcome": state.as_str(), "wire_status": wire, "read_back": read_back_json, "latency_ms": (latency_ms * 10.0).round() / 10.0, "note": note});
        self.set_state(id, state, Some(result));
        let rec = self.get(id).unwrap_or(Json::Null);
        match &outcome {
            WriteOutcome::NotSent { reason } => Err(Refusal::new(Code::NotSent, format!("nothing was sent: {reason}"))),
            WriteOutcome::Rejected { wire } => {
                Err(Refusal::new(Code::DeviceRejected, format!("the device refused the write: {wire}")))
            }
            _ => Ok(rec),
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

    /// Waiting requests (`state=pending`), all requests, or the ones in `state`.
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

    pub fn status(&self) -> Json {
        let cfg = self.cfg();
        let now = self.now();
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
            "kill_switch": self.kill_file_exists(),
            "interfaces": cfg.interfaces,
            "audit_available": self.audit.path().is_some(),
            // the newest audit line's seq and hash: keep it off the node to detect a removed last line
            "audit_head": self.audit.head().map(|(seq, hash)| json!({"seq": seq, "hash": hash})),
            "waiting": inner.records.iter().filter(|r| r.state.waiting()).count(),
            "maintenance_windows": windows,
            "counters": {"requests": inner.counters.requests, "written": inner.counters.written,
                         "refused": inner.counters.refused, "unknown": inner.counters.unknown,
                         "failed": inner.counters.failed},
        })
    }

    // --- kill switch and maintenance --------------------------------------------

    /// Cancel everything waiting (the kill switch, a failover, `writes.enabled` turning off).
    pub fn cancel_all(&self, why: &str) -> usize {
        let cancelled: Vec<(Principal, String, String, String)> = {
            let mut inner = lock(&self.inner);
            inner
                .records
                .iter_mut()
                .filter(|r| r.state.waiting())
                .map(|r| {
                    r.state = State::Cancelled;
                    r.token = None;
                    (r.principal.clone(), r.id.clone(), r.device.clone(), r.tag.clone())
                })
                .collect()
        };
        for (p, id, device, tag) in &cancelled {
            let mut d = Map::new();
            d.insert("request_id".into(), json!(id));
            d.insert("reason".into(), json!(why));
            self.audit_best_effort(p, "write.cancelled", &format!("{device}#{tag}"), d);
        }
        cancelled.len()
    }

    /// The kill switch (RFC 0002 §13): creates `writes.disabled`, cancels what is waiting, refuses new requests.
    /// A write that is already on the wire finishes and is audited. There is no call that turns writes back on.
    pub fn kill(&self, who: &Principal, reason: &str) -> Result<Json, Refusal> {
        let text = format!("{} at {} : {}\n", who.name, iso(self.now()), reason);
        let persistent = match std::fs::write(&self.kill_file, text) {
            Ok(()) => true,
            Err(e) => {
                // a file that cannot be created must not leave writes running: hold the switch in memory
                self.killed.store(true, std::sync::atomic::Ordering::SeqCst);
                tracing::error!(event = "write.killswitch_failed", error = %e, "the kill switch file could not be created: writes are off until this process restarts");
                false
            }
        };
        let cancelled = self.cancel_all("killswitch");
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

    /// Open a maintenance window on a device (admin): at most `maintenance_max_hours`.
    pub fn open_window(&self, who: &Principal, device: &str, hours: f64, reason: &str) -> Result<Json, Refusal> {
        let cfg = self.cfg();
        let now = self.now();
        let r = (|| {
            if who.role != "admin" {
                return refuse(Code::Role, "only an admin opens a maintenance window");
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
        let until = now + Duration::milliseconds((hours * 3_600_000.0) as i64);
        let mut d = Map::new();
        d.insert("reason".into(), json!(reason));
        d.insert("until".into(), json!(iso(until)));
        d.insert("hours".into(), json!(hours));
        self.audit_line(who, "write.maintenance_open", device, d)
            .map_err(|e| Refusal::new(Code::AuditUnavailable, format!("the audit line could not be written: {e}")))?;
        lock(&self.inner)
            .windows
            .insert(device.to_string(), Window { until, reason: reason.to_string(), opened_by: who.name.clone() });
        Ok(json!({"device": device, "until": iso(until), "reason": reason}))
    }

    pub fn close_window(&self, who: &Principal, device: &str) -> Result<Json, Refusal> {
        if who.role != "admin" {
            return Err(self.refused_by(
                who,
                device,
                "-",
                Refusal::new(Code::Role, "only an admin closes a maintenance window"),
            ));
        }
        let was = lock(&self.inner).windows.remove(device);
        let mut d = Map::new();
        d.insert("was_open".into(), json!(was.is_some()));
        self.audit_best_effort(who, "write.maintenance_close", device, d);
        Ok(json!({"device": device, "closed": true, "was_open": was.is_some()}))
    }
}

/// Keeps `Self::system_principal` used where the engine audits on its own behalf (a restart, a reload).
impl WriteService {
    pub fn audit_system(&self, action: &str, target: &str, detail: Map<String, Json>) {
        self.audit_best_effort(&Self::system_principal(), action, target, detail);
    }
}
