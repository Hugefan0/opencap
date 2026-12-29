//! The write pipeline against a fake host: every layer alone stops a write with the right reason and **zero**
//! frames, all of them on let exactly one through, the confirmation and two-person state machine, the kill switch,
//! maintenance windows, rate limits, replay, and the audit trail. A fake writer only (RFC 0002 §12): nothing here
//! can reach a device. Build with `--features writes`.
#![cfg(feature = "writes")]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use opentag_core::config::audit::{AuditFilter, AuditLog};
use opentag_core::config::grants::{Confirm, DeviceWrites, TagWrite, WriteLimits, WritesCfg};
use opentag_core::config::{station_of, DType, Device, Permission, Permissions, Role, Scale, Stations, Tag};
use opentag_core::time::{Span, Timestamp};
use opentag_core::value::{Clock, Quality, TagValue, Value};
use opentag_core::writes::service::{
    BatchItem, Caller, NewBatch, NewRequest, People, Principal, State, Via, WriteService, ACCOUNT_CHANGED,
    BATCH_STOPPED,
};
use opentag_core::writes::{Code, Look, Refusal, WriteFrame, WriteHost, WriteOutcome};
#[cfg(target_os = "linux")]
use opentag_testkit::wait::until;
use serde_json::{json, Map, Value as Json};

const DEV: &str = "plant/pump";

/// A tag's stored value, quality and age in ms.
type Stored = (Option<Value>, Quality, i64);

/// The names whose account was deleted, disabled or given another role. Everybody else has the one they ask with.
type Gone = Arc<Mutex<Vec<String>>>;

struct Fake {
    device: Mutex<Device>,
    /// tag -> (value, quality, age in ms)
    values: Mutex<HashMap<String, Stored>>,
    clock: Arc<Mutex<Timestamp>>,
    sends: AtomicUsize,
    frames: Mutex<Vec<(String, Value)>>,
    outcome: Mutex<WriteOutcome>,
    /// What a read-back returns instead of the written value.
    read_back_override: Mutex<Option<Value>>,
    active: Mutex<bool>,
    identity: Mutex<Option<Map<String, Json>>>,
    revision: Mutex<String>,
    /// The revision of a reload that has read its files and not put its devices in place yet.
    loading: Mutex<Option<String>>,
    gone: Gone,
    /// Whose account goes while the device is asked for its identity, which is what the checks wait for.
    goes_during_the_checks: Mutex<Option<String>>,
    /// A reload takes place during the same wait, and moves the tag.
    reloads_during_the_checks: Mutex<bool>,
    /// A reload takes place between the frame and the read-back, and moves the tag.
    reloads_before_the_read_back: Mutex<bool>,
    /// A reload takes place right after the pipeline has asked what runs for this many times, and moves the tag.
    reloads_after_asking: AtomicUsize,
    /// The driver of the device cannot write, or cannot be built.
    no_writer: Mutex<bool>,
    /// The device as the one who sends knows it, when it is not the one that runs.
    of_the_sender: Mutex<Option<Device>>,
    /// For how many ms a reload that puts its devices in place holds up whoever asks for the device next.
    held_by_a_reload: Mutex<i64>,
}

impl Fake {
    fn now(&self) -> Timestamp {
        *self.clock.lock().unwrap()
    }
    fn tv(&self, name: &str) -> Option<TagValue> {
        let (v, q, age) = self.values.lock().unwrap().get(name).cloned()?;
        Some(TagValue::new(v, q, Some(self.now() - Span::from_millis(age))))
    }
    fn set(&self, name: &str, v: Value) {
        self.values.lock().unwrap().insert(name.into(), (Some(v), Quality::Good, 0));
    }
    /// The devices of a reload are in place: it has changed `SETPOINT` or its grant.
    fn reload(&self, change: impl FnOnce(&mut Tag)) {
        change(&mut self.device.lock().unwrap().tags[0]);
        *self.revision.lock().unwrap() = "rev2".into();
        *self.loading.lock().unwrap() = None;
    }
    /// The frame goes out.
    fn sent(&self, frame: &WriteFrame) -> WriteOutcome {
        self.sends.fetch_add(1, Ordering::SeqCst);
        self.frames.lock().unwrap().push((frame.tag().to_string(), frame.raw().clone()));
        let out = self.outcome.lock().unwrap().clone();
        if matches!(out, WriteOutcome::Written { .. }) {
            self.set(frame.tag(), frame.raw().clone());
        }
        out
    }
}

#[async_trait]
impl WriteHost for Fake {
    fn running(&self, id: &str) -> (String, Option<Device>) {
        let held = std::mem::take(&mut *self.held_by_a_reload.lock().unwrap());
        *self.clock.lock().unwrap() += Span::from_millis(held);
        self.values.lock().unwrap().values_mut().for_each(|(_, _, age)| *age += held);
        let device = (id == DEV).then(|| self.device.lock().unwrap().clone());
        let answer = (self.revision.lock().unwrap().clone(), device);
        let left = self.reloads_after_asking.load(Ordering::SeqCst);
        self.reloads_after_asking.store(left.saturating_sub(1), Ordering::SeqCst);
        if left == 1 {
            self.reload(|tag| tag.address = "40005".into());
        }
        answer
    }
    fn devices_with_grants(&self) -> Vec<String> {
        vec![DEV.into()]
    }
    fn tag_value(&self, device: &str, tag: &str) -> Option<TagValue> {
        (device == DEV).then(|| self.tv(tag)).flatten()
    }
    fn is_active(&self) -> bool {
        *self.active.lock().unwrap()
    }
    fn config_revision(&self) -> String {
        self.loading.lock().unwrap().clone().unwrap_or_else(|| self.revision.lock().unwrap().clone())
    }
    fn address_refusal(&self, _: &Device, _: &Tag) -> Option<Refusal> {
        self.no_writer.lock().unwrap().then(|| Refusal::new(Code::NoWriter, "the device's driver cannot be built"))
    }
    async fn identity(&self, _device: &str) -> Option<Map<String, Json>> {
        self.gone.lock().unwrap().extend(self.goes_during_the_checks.lock().unwrap().take());
        if *self.reloads_during_the_checks.lock().unwrap() {
            self.reload(|tag| tag.address = "40005".into());
        }
        self.identity.lock().unwrap().clone()
    }
    async fn send(&self, _device: &str, frame: &WriteFrame, look: Look<'_>) -> Result<WriteOutcome, Refusal> {
        let device = self.of_the_sender.lock().unwrap().clone();
        look.take(&device.unwrap_or_else(|| self.device.lock().unwrap().clone()))?;
        Ok(self.sent(frame))
    }
    async fn read_back(&self, _device: &str, tag: &str) -> Option<TagValue> {
        if *self.reloads_before_the_read_back.lock().unwrap() {
            self.reload(|tag| tag.address = "40005".into());
        }
        if let Some(v) = self.read_back_override.lock().unwrap().clone() {
            return Some(TagValue::new(Some(v), Quality::Good, Some(self.now())));
        }
        self.tv(tag)
    }
}

/// Where a write is held up.
#[derive(Clone, Copy, PartialEq)]
enum Held {
    /// In its checks, which wait for the identity of the device.
    InItsChecks,
    /// The wire is busy with a request of somebody else: the write waits for it.
    BeforeTheWire,
    /// The frame has gone out, and the device takes its time to answer.
    OnTheWire,
}

/// The device takes its time: `entered` says that a write is [`Held`], and it goes on after `release`.
struct Slow {
    inner: Arc<Fake>,
    held: Mutex<Option<Held>>,
    /// The next one waits for it as the next poll of the device does.
    wire: tokio::sync::Mutex<()>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl Slow {
    async fn hold(&self, at: Held) {
        if *self.held.lock().unwrap() == Some(at) {
            self.entered.notify_one();
            self.release.notified().await;
        }
    }
}

#[async_trait]
impl WriteHost for Slow {
    fn running(&self, id: &str) -> (String, Option<Device>) {
        self.inner.running(id)
    }
    fn devices_with_grants(&self) -> Vec<String> {
        self.inner.devices_with_grants()
    }
    fn tag_value(&self, d: &str, t: &str) -> Option<TagValue> {
        self.inner.tag_value(d, t)
    }
    fn is_active(&self) -> bool {
        self.inner.is_active()
    }
    fn config_revision(&self) -> String {
        self.inner.config_revision()
    }
    async fn identity(&self, d: &str) -> Option<Map<String, Json>> {
        self.hold(Held::InItsChecks).await;
        self.inner.identity(d).await
    }
    async fn send(&self, _: &str, f: &WriteFrame, look: Look<'_>) -> Result<WriteOutcome, Refusal> {
        // the worker knows the device since it was started
        let device = self.inner.device.lock().unwrap().clone();
        let _wire = self.wire.lock().await;
        self.hold(Held::BeforeTheWire).await;
        look.take(&device)?;
        self.hold(Held::OnTheWire).await;
        Ok(self.inner.sent(f))
    }
    async fn read_back(&self, d: &str, t: &str) -> Option<TagValue> {
        self.inner.read_back(d, t).await
    }
}

fn grant(confirm: Confirm) -> TagWrite {
    TagWrite {
        roles: vec!["operator".into(), "admin".into()],
        interfaces: vec!["rest".into()],
        min: Some(0.0),
        max: Some(100.0),
        max_step: Some(60.0),
        max_length: None,
        allowed: None,
        labels: Vec::new(),
        max_per_minute: 6,
        confirm,
        interlocks: vec!["REMOTE == true && FAULT == false".into()],
        maintenance_only: false,
        read_back: true,
    }
}

fn device(confirm: Confirm) -> Device {
    let mut set = Tag::new("SETPOINT", "40001", DType::Int16);
    set.write = Some(Box::new(grant(confirm)));
    let mut tags = vec![set, Tag::new("REMOTE", "00001", DType::Bool), Tag::new("FAULT", "00002", DType::Bool)];
    tags.push(Tag::new("READONLY", "40009", DType::Int16));
    let mut d = Device::new(DEV, "plant", "pump", "simulator", "192.0.2.10", 502, tags);
    d.scan_ms = 1000;
    d.min_scan_ms = 100;
    d.writes = Some(DeviceWrites { enabled: true, identity: Some(json!("none")) });
    d
}

fn cfg() -> WritesCfg {
    WritesCfg {
        enabled: true,
        interfaces: vec!["rest".into()],
        limits: WriteLimits { refusals_before_suspension: 1000, ..WriteLimits::default() },
        ..WritesCfg::default()
    }
}

struct Rig {
    svc: Arc<WriteService>,
    host: Arc<Fake>,
    dir: PathBuf,
    audit: Arc<AuditLog>,
    clock: Arc<Mutex<Timestamp>>,
    n: AtomicUsize,
}

fn role(name: &str) -> Role {
    Role::built_in(name).unwrap()
}
fn operator(name: &str) -> Principal {
    Principal { name: name.into(), person: 1, role: role("operator"), client: "192.0.2.50".into(), via: Via::Rest }
}
fn admin(name: &str) -> Principal {
    Principal { name: name.into(), person: 1, role: role("admin"), client: "192.0.2.51".into(), via: Via::Rest }
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opentag-wp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn rig_with(name: &str, confirm: Confirm, node: WritesCfg, with_audit: bool) -> Rig {
    let dir = dir(name);
    let clock = Arc::new(Mutex::new(Timestamp::now()));
    let host = Arc::new(Fake {
        device: Mutex::new(device(confirm)),
        values: Mutex::new(HashMap::new()),
        clock: clock.clone(),
        sends: AtomicUsize::new(0),
        frames: Mutex::new(Vec::new()),
        outcome: Mutex::new(WriteOutcome::Written { wire: "ok".into() }),
        read_back_override: Mutex::new(None),
        active: Mutex::new(true),
        identity: Mutex::new(Some(Map::new())),
        revision: Mutex::new("rev1".into()),
        loading: Mutex::default(),
        gone: Gone::default(),
        goes_during_the_checks: Mutex::default(),
        reloads_during_the_checks: Mutex::default(),
        reloads_before_the_read_back: Mutex::default(),
        reloads_after_asking: AtomicUsize::default(),
        no_writer: Mutex::default(),
        of_the_sender: Mutex::default(),
        held_by_a_reload: Mutex::default(),
    });
    host.set("SETPOINT", Value::Int(50));
    host.set("REMOTE", Value::Bool(true));
    host.set("FAULT", Value::Bool(false));
    let audit = Arc::new(AuditLog::new(with_audit.then(|| dir.join("audit.jsonl"))));
    let c2 = clock.clone();
    let clk: Clock = Arc::new(move || *c2.lock().unwrap());
    let people = people(&host.gone);
    let svc = WriteService::new(host.clone(), people, audit.clone(), node, dir.join("writes.disabled"), Some(clk));
    Rig { svc, host, dir, audit, clock, n: AtomicUsize::new(0) }
}

fn rig(name: &str, confirm: Confirm) -> Rig {
    rig_with(name, confirm, cfg(), true)
}

fn people(gone: &Gone) -> People {
    let gone = gone.clone();
    // everybody is person 1 at first
    Arc::new(move |who| who.person != 1 || !gone.lock().unwrap().contains(&who.name))
}

impl Rig {
    fn people(&self) -> People {
        people(&self.host.gone)
    }
    /// Another service of the same node, whose device is a [`Slow`] one.
    fn slowly(&self, held: Held) -> (Arc<Slow>, Arc<WriteService>) {
        self.slowly_with(held, cfg())
    }
    fn slowly_with(&self, held: Held, node: WritesCfg) -> (Arc<Slow>, Arc<WriteService>) {
        let (wire, entered, release) = Default::default();
        let slow = Arc::new(Slow { inner: self.host.clone(), held: Mutex::new(Some(held)), wire, entered, release });
        let clock = self.clock.clone();
        let clock: Clock = Arc::new(move || *clock.lock().unwrap());
        let (audit, kill_file) = (self.audit.clone(), self.dir.join("writes.disabled"));
        let svc = WriteService::new(slow.clone(), self.people(), audit, node, kill_file, Some(clock));
        (slow, svc)
    }
    fn goes(&self, name: &str) {
        self.host.gone.lock().unwrap().push(name.into());
    }
    fn req(&self, tag: &str, value: Json) -> NewRequest {
        let n = self.n.fetch_add(1, Ordering::SeqCst);
        NewRequest {
            device: DEV.into(),
            tag: tag.into(),
            value,
            idempotency_key: format!("key-{n}"),
            client_time: *self.clock.lock().unwrap(),
        }
    }
    fn sends(&self) -> usize {
        self.host.sends.load(Ordering::SeqCst)
    }
    fn advance(&self, secs: i64) {
        let mut c = self.clock.lock().unwrap();
        *c += Span::from_secs(secs);
    }
    fn actions(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .audit
            .tail(1000, 0, &AuditFilter::default())
            .iter()
            .map(|e| e["action"].as_str().unwrap().to_string())
            .collect();
        v.reverse();
        v
    }
}

fn code<T: std::fmt::Debug>(r: Result<T, Refusal>) -> Code {
    r.unwrap_err().code
}

#[tokio::test]
async fn single_confirmation_end_to_end_and_the_audit_trail() {
    let r = rig("single", Confirm::Single);
    let op = operator("olga");
    let preview = r.svc.request(&op, r.req("SETPOINT", json!(70))).await.unwrap();
    assert_eq!(preview["state"], "previewed");
    assert_eq!(preview["preview"]["requested"], json!(70));
    assert_eq!(preview["preview"]["current"]["value"], json!(50));
    assert_eq!(preview["preview"]["device"]["id"], DEV);
    assert_eq!(preview["token"].as_str().unwrap().len(), 64, "a 256-bit token");
    assert_eq!(r.sends(), 0, "a preview puts nothing on the wire");
    let id = preview["request_id"].as_str().unwrap();
    let token = preview["token"].as_str().unwrap();
    let done = r.svc.confirm(&op, id, token, &json!(70)).await.unwrap();
    assert_eq!(done["state"], "written");
    assert_eq!(done["result"]["read_back"]["matches"], json!(true));
    assert_eq!(r.sends(), 1);
    assert_eq!(r.host.frames.lock().unwrap()[0], ("SETPOINT".to_string(), Value::Int(70)));
    assert_eq!(r.actions(), ["write.request", "write.sending", "write.done"]);
    let lines = r.audit.tail(10, 0, &AuditFilter::default());
    let done_line = &lines[0];
    assert_eq!(done_line["who"], "olga");
    assert_eq!(done_line["role"], "operator");
    assert_eq!(done_line["detail"]["outcome"], "written");
    assert_eq!(done_line["detail"]["requested"], json!(70));
    assert_eq!(done_line["detail"]["previous"]["value"], json!(50));
    assert_eq!(done_line["detail"]["device"]["id"], DEV);
    assert_eq!(done_line["detail"]["address"], "40001");
    assert!(done_line["detail"]["idempotency_key"].as_str().unwrap().starts_with("key-"));
    assert!(done_line["detail"]["latency_ms"].is_number());
    let rep = r.audit.verify();
    assert!(rep.ok() && rep.chained == 3, "{rep:?}");
    // a token works once
    assert_eq!(code(r.svc.confirm(&op, id, token, &json!(70)).await), Code::State);
}

#[tokio::test]
async fn the_token_is_bound_and_single_use() {
    let r = rig("token", Confirm::Single);
    let op = operator("olga");
    let p = r.svc.request(&op, r.req("SETPOINT", json!(70))).await.unwrap();
    let (id, token) = (p["request_id"].as_str().unwrap().to_string(), p["token"].as_str().unwrap().to_string());
    assert_eq!(code(r.svc.confirm(&op, &id, "wrong", &json!(70)).await), Code::Token);
    assert_eq!(code(r.svc.confirm(&op, &id, &token, &json!(71)).await), Code::Token, "typed again, and different");
    assert_eq!(code(r.svc.confirm(&operator("other"), &id, &token, &json!(70)).await), Code::NotRequester);
    assert_eq!(r.sends(), 0);
    // the config changes between preview and confirm: the token is void
    *r.host.revision.lock().unwrap() = "rev2".into();
    assert_eq!(code(r.svc.confirm(&op, &id, &token, &json!(70)).await), Code::Token);
    assert_eq!(r.sends(), 0);
    // a changed pin voids it too
    let r2 = rig("token2", Confirm::Single);
    let p = r2.svc.request(&op, r2.req("SETPOINT", json!(70))).await.unwrap();
    r2.host.device.lock().unwrap().writes.as_mut().unwrap().identity = Some(json!({"model": "x"}));
    *r2.host.identity.lock().unwrap() = Some(json!({"model": "x"}).as_object().unwrap().clone());
    let (id, token) = (p["request_id"].as_str().unwrap(), p["token"].as_str().unwrap());
    assert_eq!(code(r2.svc.confirm(&op, id, token, &json!(70)).await), Code::Token);
    assert_eq!(r2.sends(), 0);
}

#[tokio::test]
async fn previews_and_pending_requests_expire() {
    let r = rig("expire", Confirm::Single);
    let op = operator("olga");
    let p = r.svc.request(&op, r.req("SETPOINT", json!(70))).await.unwrap();
    let (id, token) = (p["request_id"].as_str().unwrap().to_string(), p["token"].as_str().unwrap().to_string());
    r.advance(59);
    r.host.set("SETPOINT", Value::Int(50)); // the store keeps it fresh
    r.advance(2);
    assert_eq!(code(r.svc.confirm(&op, &id, &token, &json!(70)).await), Code::Expired);
    assert_eq!(r.svc.get(&id).unwrap()["state"], "expired");
    assert!(r.actions().contains(&"write.cancelled".to_string()), "an expired request stays in the audit log");
    assert_eq!(r.sends(), 0);

    let t = rig("expire2", Confirm::TwoPerson);
    let p = t.svc.request(&operator("olga"), t.req("SETPOINT", json!(70))).await.unwrap();
    assert_eq!(p["state"], "pending");
    let id = p["request_id"].as_str().unwrap();
    t.advance(301);
    assert_eq!(code(t.svc.approve(&admin("ada"), id).await), Code::Expired);
    assert_eq!(t.sends(), 0);
}

#[tokio::test]
async fn two_person_needs_a_second_principal() {
    let r = rig("two", Confirm::TwoPerson);
    let op = operator("olga");
    let p = r.svc.request(&op, r.req("SETPOINT", json!(70))).await.unwrap();
    assert_eq!(p["state"], "pending");
    assert!(p.get("token").is_none(), "no token: the approval is the confirmation");
    let id = p["request_id"].as_str().unwrap().to_string();
    assert_eq!(r.svc.list(Some("pending")).len(), 1);
    assert_eq!(code(r.svc.approve(&op, &id).await), Code::SamePrincipal);
    // the same person with another token is another name: allowed only if that name is another person,
    // but one name can never approve itself
    assert_eq!(code(r.svc.approve(&Principal { role: role("admin"), ..op.clone() }, &id).await), Code::SamePrincipal);
    assert_eq!(code(r.svc.approve(&Principal { role: role("viewer"), ..operator("v") }, &id).await), Code::Role);
    assert_eq!(r.sends(), 0);
    let done = r.svc.approve(&admin("ada"), &id).await.unwrap();
    assert_eq!(done["state"], "written");
    assert_eq!(done["approver"], "ada");
    assert_eq!(r.sends(), 1);
    let lines = r.audit.tail(10, 0, &AuditFilter::default());
    assert_eq!(lines[0]["detail"]["approver"], "ada");
    assert_eq!(lines[0]["who"], "olga");
    // approving twice is a state error and sends nothing more
    assert_eq!(code(r.svc.approve(&admin("ada"), &id).await), Code::State);
    assert_eq!(r.sends(), 1);
}

#[tokio::test]
async fn approval_runs_the_checks_again() {
    let r = rig("approve-checks", Confirm::TwoPerson);
    let p = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
    let id = p["request_id"].as_str().unwrap().to_string();
    // the interlock changes while it waits
    r.host.set("FAULT", Value::Bool(true));
    assert_eq!(code(r.svc.approve(&admin("ada"), &id).await), Code::Interlock);
    assert_eq!(r.sends(), 0);
    assert_eq!(r.svc.get(&id).unwrap()["state"], "refused");
}

#[tokio::test]
async fn the_requester_can_cancel_and_nobody_else() {
    let r = rig("cancel", Confirm::TwoPerson);
    let op = operator("olga");
    let p = r.svc.request(&op, r.req("SETPOINT", json!(70))).await.unwrap();
    let id = p["request_id"].as_str().unwrap().to_string();
    assert_eq!(r.svc.cancel(&operator("eve"), &id).unwrap_err().code, Code::NotRequester);
    assert_eq!(r.svc.cancel(&op, &id).unwrap()["state"], "cancelled");
    assert_eq!(code(r.svc.approve(&admin("ada"), &id).await), Code::State);
    assert_eq!(r.sends(), 0);
}

#[tokio::test]
async fn confirm_none_writes_at_once() {
    let r = rig("none", Confirm::None);
    let done = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
    assert_eq!(done["state"], "written");
    assert_eq!(r.sends(), 1);
}

/// Each layer alone, with every other layer on: the refusal and **no frame**.
#[tokio::test]
async fn every_layer_alone_stops_the_write_with_zero_frames() {
    type Tweak = Box<dyn Fn(&Rig)>;
    let cases: Vec<(&str, Code, Tweak)> = vec![
        (
            "node switch",
            Code::NodeDisabled,
            Box::new(|r| {
                r.svc.reconfigure(WritesCfg { enabled: false, ..cfg() });
            }),
        ),
        (
            "node interfaces",
            Code::Interface,
            Box::new(|r| {
                r.svc.reconfigure(WritesCfg { interfaces: vec![], ..cfg() });
            }),
        ),
        ("kill switch", Code::Killswitch, Box::new(|r| std::fs::write(r.dir.join("writes.disabled"), "x").unwrap())),
        (
            "device switch",
            Code::DeviceDisabled,
            Box::new(|r| {
                r.host.device.lock().unwrap().writes.as_mut().unwrap().enabled = false;
            }),
        ),
        ("device has no writes block", Code::DeviceDisabled, Box::new(|r| r.host.device.lock().unwrap().writes = None)),
        // it is not polled, but an admin can read it once: its values can be good and fresh all the same
        ("device disabled", Code::DeviceDisabled, Box::new(|r| r.host.device.lock().unwrap().enabled = false)),
        (
            "tag grant",
            Code::NoGrant,
            Box::new(|r| {
                r.host.device.lock().unwrap().tags[0].write = None;
            }),
        ),
        (
            "tag interfaces",
            Code::Interface,
            Box::new(|r| {
                r.host.device.lock().unwrap().tags[0].write.as_mut().unwrap().interfaces = vec!["opcua_server".into()];
            }),
        ),
        (
            "role",
            Code::Role,
            Box::new(|r| {
                r.host.device.lock().unwrap().tags[0].write.as_mut().unwrap().roles = vec!["admin".into()];
            }),
        ),
        ("standby", Code::Standby, Box::new(|r| *r.host.active.lock().unwrap() = false)),
        (
            "current value stale",
            Code::Stale,
            Box::new(|r| {
                r.host.values.lock().unwrap().get_mut("SETPOINT").unwrap().2 = 2100;
            }),
        ),
        (
            "current value bad",
            Code::Stale,
            Box::new(|r| {
                r.host.values.lock().unwrap().get_mut("SETPOINT").unwrap().1 = Quality::BadComm;
            }),
        ),
        (
            "current value never read",
            Code::Stale,
            Box::new(|r| {
                r.host.values.lock().unwrap().remove("SETPOINT");
            }),
        ),
        ("interlock false", Code::Interlock, Box::new(|r| r.host.set("FAULT", Value::Bool(true)))),
        (
            "interlock unknown",
            Code::InterlockUnknown,
            Box::new(|r| {
                r.host.values.lock().unwrap().remove("REMOTE");
            }),
        ),
        (
            "interlock stale",
            Code::InterlockUnknown,
            Box::new(|r| {
                r.host.values.lock().unwrap().get_mut("FAULT").unwrap().2 = 5000;
            }),
        ),
        (
            "maintenance closed",
            Code::MaintenanceClosed,
            Box::new(|r| {
                r.host.device.lock().unwrap().tags[0].write.as_mut().unwrap().maintenance_only = true;
            }),
        ),
        (
            "identity pin",
            Code::Identity,
            Box::new(|r| {
                r.host.device.lock().unwrap().writes.as_mut().unwrap().identity = Some(json!({"model": "A"}));
                *r.host.identity.lock().unwrap() = Some(json!({"model": "B"}).as_object().unwrap().clone());
            }),
        ),
        (
            "identity unreadable",
            Code::Identity,
            Box::new(|r| {
                r.host.device.lock().unwrap().writes.as_mut().unwrap().identity = Some(json!({"model": "A"}));
                *r.host.identity.lock().unwrap() = None;
            }),
        ),
        (
            "no pin",
            Code::Identity,
            Box::new(|r| r.host.device.lock().unwrap().writes.as_mut().unwrap().identity = None),
        ),
    ];
    for (name, expect, tweak) in cases {
        for confirm in [Confirm::Single, Confirm::TwoPerson, Confirm::None] {
            let r = rig("layer", confirm);
            tweak(&r);
            let got = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await;
            assert_eq!(code(got), expect, "{name} ({confirm:?})");
            assert_eq!(r.sends(), 0, "{name} ({confirm:?}) must put no frame on the wire");
            assert!(r.actions().iter().any(|a| a == "write.refused"), "{name}: a refusal is audited");
        }
    }
}

#[tokio::test]
async fn validation_rules_refuse_with_their_reasons_and_no_frame() {
    let r = rig("validate", Confirm::None);
    let op = operator("olga");
    let ask = |tag: &str, v: Json| r.req(tag, v);
    assert_eq!(code(r.svc.request(&op, ask("SETPOINT", json!("70"))).await), Code::Type);
    assert_eq!(code(r.svc.request(&op, ask("SETPOINT", json!(70.5))).await), Code::Type);
    assert_eq!(code(r.svc.request(&op, ask("SETPOINT", json!(101))).await), Code::Range);
    assert_eq!(code(r.svc.request(&op, ask("SETPOINT", json!(-1))).await), Code::Range);
    // the step is checked against the current good value (50): 50 -> 100 is 50 (ok), limit is 60
    r.host.set("SETPOINT", Value::Int(0));
    assert_eq!(code(r.svc.request(&op, ask("SETPOINT", json!(61))).await), Code::Step);
    assert_eq!(code(r.svc.request(&op, ask("NOPE", json!(1))).await), Code::UnknownTag);
    // a dynamic tag (TAG-13, D-650) is not a tag of the project: its key is as unknown as any other name, so it can never be
    // written, whatever an OPC UA client made of it
    assert_eq!(code(r.svc.request(&op, ask("400005@uint16", json!(1))).await), Code::UnknownTag);
    assert_eq!(code(r.svc.request(&op, ask("400005", json!(1))).await), Code::UnknownTag);
    assert_eq!(code(r.svc.request(&op, ask("READONLY", json!(1))).await), Code::NoGrant);
    let mut other = ask("SETPOINT", json!(1));
    other.device = "plant/none".into();
    assert_eq!(code(r.svc.request(&op, other).await), Code::UnknownDevice);
    assert_eq!(r.sends(), 0);
    let ok = r.svc.request(&op, ask("SETPOINT", json!(60))).await.unwrap();
    assert_eq!(ok["state"], "written");
    assert_eq!(r.sends(), 1, "the boundary of the step is allowed");
}

/// Over every combination of six switches a frame appears **iff** all of them are on.
#[tokio::test]
async fn a_frame_appears_if_and_only_if_every_layer_is_on() {
    const LAYERS: usize = 6;
    for mask in 0..(1u32 << LAYERS) {
        let on = |i: usize| mask & (1 << i) != 0;
        let r = rig("prop", Confirm::None);
        if !on(0) {
            r.svc.reconfigure(WritesCfg { enabled: false, ..cfg() });
        }
        if !on(1) {
            std::fs::write(r.dir.join("writes.disabled"), "x").unwrap();
        }
        if !on(2) {
            r.host.device.lock().unwrap().writes.as_mut().unwrap().enabled = false;
        }
        if !on(3) {
            r.host.device.lock().unwrap().tags[0].write = None;
        }
        if !on(4) {
            if let Some(w) = r.host.device.lock().unwrap().tags[0].write.as_mut() {
                w.roles = vec!["admin".into()];
            }
        }
        if !on(5) {
            *r.host.active.lock().unwrap() = false;
        }
        let res = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await;
        assert_eq!(r.sends() == 1, mask == (1 << LAYERS) - 1, "mask {mask:06b}");
        assert_eq!(res.is_ok(), mask == (1 << LAYERS) - 1, "mask {mask:06b}");
        assert!(r.sends() <= 1);
    }
}

#[tokio::test]
async fn rate_limits_per_tag_device_principal_and_node() {
    let mut g = cfg();
    g.limits =
        WriteLimits { per_device_per_min: 1000, per_principal_per_min: 1000, per_node_per_min: 1000, ..g.limits };
    let r = rig_with("rate-tag", Confirm::None, g, true);
    r.host.device.lock().unwrap().tags[0].write.as_mut().unwrap().max_per_minute = 2;
    let op = operator("olga");
    for v in [10, 20] {
        r.svc.request(&op, r.req("SETPOINT", json!(v))).await.unwrap();
    }
    assert_eq!(code(r.svc.request(&op, r.req("SETPOINT", json!(30))).await), Code::RateTag);
    assert_eq!(r.sends(), 2);
    r.advance(61);
    r.host.set("SETPOINT", Value::Int(20));
    r.svc.request(&op, r.req("SETPOINT", json!(30))).await.unwrap();
    assert_eq!(r.sends(), 3, "a minute later there is room again");

    for (which, expect) in [("device", Code::RateDevice), ("principal", Code::RatePrincipal), ("node", Code::RateNode)]
    {
        let mut l = WriteLimits {
            per_device_per_min: 1000,
            per_principal_per_min: 1000,
            per_node_per_min: 1000,
            ..cfg().limits
        };
        match which {
            "device" => l.per_device_per_min = 1,
            "principal" => l.per_principal_per_min = 1,
            _ => l.per_node_per_min = 1,
        }
        let r = rig_with("rate-x", Confirm::None, WritesCfg { limits: l, ..cfg() }, true);
        r.svc.request(&operator("olga"), r.req("SETPOINT", json!(10))).await.unwrap();
        assert_eq!(code(r.svc.request(&operator("olga"), r.req("SETPOINT", json!(20))).await), expect, "{which}");
        assert_eq!(r.sends(), 1, "{which}");
    }
}

#[tokio::test]
async fn repeated_refusals_suspend_the_client() {
    let g = WritesCfg {
        limits: WriteLimits { refusals_before_suspension: 3, suspension_minutes: 10, ..cfg().limits },
        ..cfg()
    };
    let r = rig_with("suspend", Confirm::None, g, true);
    let op = operator("olga");
    for _ in 0..3 {
        assert_eq!(code(r.svc.request(&op, r.req("SETPOINT", json!(500))).await), Code::Range);
    }
    // now even a good request is refused, and nothing is sent
    assert_eq!(code(r.svc.request(&op, r.req("SETPOINT", json!(70))).await), Code::Suspended);
    assert_eq!(r.sends(), 0);
    // another client is not affected
    assert!(r.svc.request(&operator("omar"), r.req("SETPOINT", json!(70))).await.is_ok());
    r.advance(601);
    r.host.set("SETPOINT", Value::Int(70));
    assert!(r.svc.request(&op, r.req("SETPOINT", json!(71))).await.is_ok(), "the suspension ended");
}

#[tokio::test]
async fn replays_are_refused_and_survive_a_restart() {
    let r = rig("replay", Confirm::None);
    let op = operator("olga");
    let first = r.req("SETPOINT", json!(70));
    r.svc.request(&op, first.clone()).await.unwrap();
    assert_eq!(code(r.svc.request(&op, first.clone()).await), Code::Replay, "same Idempotency-Key");
    assert_eq!(r.sends(), 1);
    // a stale or future request time
    let mut old = r.req("SETPOINT", json!(71));
    old.client_time -= Span::from_secs(61);
    assert_eq!(code(r.svc.request(&op, old).await), Code::Replay);
    let mut future = r.req("SETPOINT", json!(71));
    future.client_time += Span::from_secs(61);
    assert_eq!(code(r.svc.request(&op, future).await), Code::Replay);
    let mut blank = r.req("SETPOINT", json!(71));
    blank.idempotency_key = " ".into();
    assert_eq!(code(r.svc.request(&op, blank).await), Code::BadRequest);
    assert_eq!(r.sends(), 1);
    // a restart: a new service on the same audit file still knows the key
    let c2 = r.clock.clone();
    let clk: Clock = Arc::new(move || *c2.lock().unwrap());
    let audit2 = Arc::new(AuditLog::new(Some(r.dir.join("audit.jsonl"))));
    let svc2 = WriteService::new(r.host.clone(), r.people(), audit2, cfg(), r.dir.join("writes.disabled"), Some(clk));
    assert_eq!(code(svc2.request(&op, first).await), Code::Replay);
    assert_eq!(r.sends(), 1);
}

#[tokio::test]
async fn outcomes_unknown_rejected_not_sent_and_never_retried() {
    for (outcome, state, expect_err, reason) in [
        (WriteOutcome::Unknown { reason: "no answer".into() }, "unknown", None, Json::Null),
        (WriteOutcome::Rejected { wire: "exception 02".into() }, "failed", Some(Code::DeviceRejected), Json::Null),
        (
            WriteOutcome::NotSent { reason: "not connected".into() },
            "refused",
            Some(Code::NotSent),
            json!("write.not_sent"),
        ),
    ] {
        let r = rig("outcome", Confirm::None);
        *r.host.outcome.lock().unwrap() = outcome;
        let res = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await;
        match expect_err {
            None => assert_eq!(res.unwrap()["state"], state),
            Some(c) => assert_eq!(code(res), c),
        }
        assert_eq!(r.sends(), 1, "one attempt, no retry ({state})");
        let id = r.svc.list(None)[0]["request_id"].as_str().unwrap().to_string();
        let record = r.svc.get(&id).unwrap();
        assert_eq!((&record["state"], &record["result"]["reason"]), (&json!(state), &reason));
        let lines = r.audit.tail(10, 0, &AuditFilter::default());
        assert_eq!(lines[0]["action"], "write.done");
        assert_eq!((&lines[0]["detail"]["outcome"], &lines[0]["detail"]["reason"]), (&json!(state), &reason));
    }
}

#[tokio::test]
async fn an_unknown_outcome_is_settled_by_the_read_back() {
    let r = rig("unknown-rb", Confirm::None);
    *r.host.outcome.lock().unwrap() = WriteOutcome::Unknown { reason: "no answer".into() };
    // the device did take the value: the read-back shows it
    *r.host.read_back_override.lock().unwrap() = Some(Value::Int(70));
    let done = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
    assert_eq!(done["state"], "written");
    assert_eq!(done["result"]["wire_status"], "unknown, confirmed by the read-back");
    assert_eq!(r.sends(), 1);
}

/// Whatever is there says nothing about the write: neither that it took place nor that the device holds something else.
#[tokio::test]
async fn a_read_back_from_where_a_reload_moved_the_tag_does_not_count() {
    let unknown = WriteOutcome::Unknown { reason: "no answer".into() };
    for (outcome, state) in [(unknown, "unknown"), (WriteOutcome::Written { wire: "ok".into() }, "written")] {
        for held_there in [70, 12] {
            let r = rig(&format!("moved-read-back-{state}-{held_there}"), Confirm::None);
            *r.host.outcome.lock().unwrap() = outcome.clone();
            *r.host.reloads_before_the_read_back.lock().unwrap() = true;
            *r.host.read_back_override.lock().unwrap() = Some(Value::Int(held_there));
            let done = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
            assert_eq!(
                (&done["state"], &done["result"]["read_back"]),
                (&json!(state), &json!("unavailable")),
                "{outcome:?}, {held_there} at the other address"
            );
        }
    }
}

#[tokio::test]
async fn a_read_back_mismatch_is_reported_not_hidden() {
    let r = rig("mismatch", Confirm::None);
    *r.host.read_back_override.lock().unwrap() = Some(Value::Int(65)); // the PLC clamped it
    let done = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
    assert_eq!(done["state"], "read_back_mismatch");
    assert_eq!(done["result"]["read_back"]["value"], json!(65));
    let lines = r.audit.tail(1, 0, &AuditFilter::default());
    assert_eq!(lines[0]["detail"]["outcome"], "read_back_mismatch");
}

#[tokio::test]
async fn the_kill_switch_cancels_pending_survives_a_restart_and_has_no_off_call() {
    let r = rig("kill", Confirm::TwoPerson);
    let p = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
    let id = p["request_id"].as_str().unwrap().to_string();
    let out = r.svc.kill(&operator("olga"), "smoke in the pump house").unwrap();
    assert_eq!(out["cancelled"], 1);
    assert_eq!(r.svc.get(&id).unwrap()["state"], "cancelled");
    assert_eq!(code(r.svc.approve(&admin("ada"), &id).await), Code::State);
    assert_eq!(code(r.svc.request(&operator("olga"), r.req("SETPOINT", json!(71))).await), Code::Killswitch);
    assert_eq!(r.sends(), 0);
    assert!(r.dir.join("writes.disabled").exists());
    assert!(r.actions().contains(&"write.killswitch".to_string()));
    assert_eq!(r.svc.status()["kill_switch"], json!(true));
    // a restart (a new service) and a reload with new settings do not turn it off
    let r2 = WriteService::new(r.host.clone(), r.people(), r.audit.clone(), cfg(), r.dir.join("writes.disabled"), None);
    assert_eq!(code(r2.request(&operator("olga"), r.req("SETPOINT", json!(71))).await), Code::Killswitch);
    r.svc.reconfigure(cfg());
    assert_eq!(code(r.svc.request(&operator("olga"), r.req("SETPOINT", json!(72))).await), Code::Killswitch);
    // only deleting the file on the node turns it back on
    std::fs::remove_file(r.dir.join("writes.disabled")).unwrap();
    assert!(r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.is_ok());
}

#[tokio::test]
async fn a_write_in_flight_when_the_switch_is_thrown_finishes_and_the_next_is_refused() {
    let r = rig("inflight", Confirm::None);
    let (slow, svc) = r.slowly(Held::OnTheWire);
    let op = operator("olga");
    let first = {
        let (svc, op, req) = (svc.clone(), op.clone(), r.req("SETPOINT", json!(70)));
        tokio::spawn(async move { svc.request(&op, req).await })
    };
    slow.entered.notified().await; // the first write is on the wire
    svc.kill(&op, "test").unwrap();
    let second = svc.request(&op, r.req("SETPOINT", json!(71))).await;
    assert_eq!(code(second), Code::Killswitch, "the next one is refused");
    slow.release.notify_one();
    let done = first.await.unwrap().unwrap();
    assert_eq!(done["state"], "written", "the one on the wire finishes");
    assert_eq!(r.sends(), 1);
    let actions = r.actions();
    assert!(actions.contains(&"write.done".to_string()) && actions.contains(&"write.killswitch".to_string()));
}

#[tokio::test]
async fn maintenance_windows_are_admin_only_capped_and_expire() {
    let r = rig("maint", Confirm::None);
    r.host.device.lock().unwrap().tags[0].write.as_mut().unwrap().maintenance_only = true;
    let op = operator("olga");
    assert_eq!(code(r.svc.request(&op, r.req("SETPOINT", json!(70))).await), Code::MaintenanceClosed);
    assert_eq!(r.svc.open_window(&op, DEV, 1.0, "commissioning").unwrap_err().code, Code::Role);
    assert_eq!(
        r.svc.open_window(&admin("ada"), DEV, 8.5, "commissioning").unwrap_err().code,
        Code::BadRequest,
        "8 hours at most"
    );
    assert_eq!(r.svc.open_window(&admin("ada"), DEV, 0.0, "commissioning").unwrap_err().code, Code::BadRequest);
    assert_eq!(
        r.svc.open_window(&admin("ada"), DEV, 1.0, " ").unwrap_err().code,
        Code::BadRequest,
        "a reason is required"
    );
    assert_eq!(r.svc.open_window(&admin("ada"), "plant/none", 1.0, "x").unwrap_err().code, Code::UnknownDevice);
    r.svc.open_window(&admin("ada"), DEV, 8.0, "commissioning").unwrap();
    assert_eq!(r.svc.status()["maintenance_windows"].as_array().unwrap().len(), 1);
    assert!(r.svc.request(&op, r.req("SETPOINT", json!(70))).await.is_ok());
    // it ends by itself
    r.advance(8 * 3600 + 1);
    r.host.set("SETPOINT", Value::Int(70));
    r.host.set("REMOTE", Value::Bool(true));
    r.host.set("FAULT", Value::Bool(false));
    assert_eq!(code(r.svc.request(&op, r.req("SETPOINT", json!(71))).await), Code::MaintenanceClosed);
    // closing it ends it at once
    r.svc.open_window(&admin("ada"), DEV, 1.0, "again").unwrap();
    assert!(r.svc.close_window(&op, DEV).is_err());
    r.svc.close_window(&admin("ada"), DEV).unwrap();
    assert_eq!(code(r.svc.request(&op, r.req("SETPOINT", json!(71))).await), Code::MaintenanceClosed);
    let actions = r.actions();
    assert!(
        actions.contains(&"write.maintenance_open".to_string())
            && actions.contains(&"write.maintenance_close".to_string())
    );
}

#[tokio::test]
async fn a_node_that_cannot_write_its_audit_does_not_write() {
    // no audit file configured
    let r = rig_with("noaudit", Confirm::None, cfg(), false);
    assert_eq!(code(r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await), Code::AuditUnavailable);
    assert_eq!(r.sends(), 0);
    // an audit file whose directory cannot be created: the file path sits under a regular file
    let dir = dir("badaudit");
    std::fs::write(dir.join("file"), "x").unwrap();
    let r = rig_with("badaudit2", Confirm::None, cfg(), true);
    let broken = Arc::new(AuditLog::new(Some(dir.join("file").join("audit.jsonl"))));
    let c2 = r.clock.clone();
    let clk: Clock = Arc::new(move || *c2.lock().unwrap());
    let svc = WriteService::new(r.host.clone(), r.people(), broken, cfg(), r.dir.join("writes.disabled"), Some(clk));
    assert_eq!(code(svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await), Code::AuditUnavailable);
    assert_eq!(r.sends(), 0, "fail closed: no audit line, no write");
}

#[tokio::test]
async fn turning_writes_off_in_the_config_cancels_what_is_waiting() {
    let r = rig("reconf", Confirm::TwoPerson);
    let p = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
    let id = p["request_id"].as_str().unwrap().to_string();
    r.svc.reconfigure(WritesCfg { enabled: false, ..cfg() });
    assert_eq!(r.svc.get(&id).unwrap()["state"], "cancelled");
    assert_eq!(r.svc.status()["enabled"], json!(false));
}

#[tokio::test]
async fn writes_to_one_device_go_out_one_at_a_time() {
    let r = rig("order", Confirm::None);
    let mut handles = Vec::new();
    for v in [10, 20, 30, 40] {
        let (svc, req) = (r.svc.clone(), r.req("SETPOINT", json!(v)));
        handles.push(tokio::spawn(async move { svc.request(&operator("olga"), req).await }));
    }
    for h in handles {
        let _ = h.await.unwrap();
    }
    // whichever order they got the lock in, each frame is one complete request and the audit shows a request
    // per frame in the same order
    let frames = r.host.frames.lock().unwrap().clone();
    let done: Vec<Json> = r
        .audit
        .tail(100, 0, &AuditFilter { action: Some("write.done".into()), ..Default::default() })
        .into_iter()
        .rev()
        .map(|e| e["detail"]["raw"].clone())
        .collect();
    assert_eq!(frames.len(), done.len());
    for (f, d) in frames.iter().zip(done) {
        assert_eq!(f.1.to_json(), d);
    }
    assert!(r.audit.verify().ok());
}

// --- the threat-model pass (docs/plan/writes-threat-model.md) ---------------------------------------------

/// Two requests with one Idempotency-Key at the same moment: one is accepted, the other is a replay, and one frame goes
/// out (the key is reserved when it is checked, not when the request is stored).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_key_used_by_many_requests_at_once_writes_once() {
    let r = rig("race", Confirm::None);
    let key = "same-key".to_string();
    let mut handles = Vec::new();
    for v in [10, 20, 30, 40, 50, 60] {
        let svc = r.svc.clone();
        let mut req = r.req("SETPOINT", json!(v));
        req.idempotency_key = key.clone();
        handles.push(tokio::spawn(async move { svc.request(&operator("olga"), req).await }));
    }
    let mut ok = 0;
    let mut replay = 0;
    for h in handles {
        match h.await.unwrap() {
            Ok(_) => ok += 1,
            Err(e) if e.code == Code::Replay => replay += 1,
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!((ok, replay), (1, 5));
    assert_eq!(r.sends(), 1);
}

/// A key whose request could not be accepted (the audit line failed) is free again.
#[tokio::test]
async fn a_key_is_not_burned_by_a_request_that_was_never_accepted() {
    let r = rig("keyfree", Confirm::None);
    let dir = dir("keyfree-bad");
    std::fs::write(dir.join("file"), "x").unwrap();
    let broken = Arc::new(AuditLog::new(Some(dir.join("file").join("audit.jsonl"))));
    let c2 = r.clock.clone();
    let clk: Clock = Arc::new(move || *c2.lock().unwrap());
    let svc = WriteService::new(r.host.clone(), r.people(), broken, cfg(), r.dir.join("writes.disabled"), Some(clk));
    let req = r.req("SETPOINT", json!(70));
    assert_eq!(code(svc.request(&operator("olga"), req.clone()).await), Code::AuditUnavailable);
    assert_eq!(code(svc.request(&operator("olga"), req).await), Code::AuditUnavailable, "still not a replay");
    assert_eq!(r.sends(), 0);
}

/// If `writes.disabled` cannot be created, the kill switch still holds in memory, and the answer says it is not persistent.
#[tokio::test]
async fn the_kill_switch_holds_even_when_its_file_cannot_be_created() {
    let r = rig("killmem", Confirm::TwoPerson);
    let c2 = r.clock.clone();
    let clk: Clock = Arc::new(move || *c2.lock().unwrap());
    let nowhere = r.dir.join("no-such-dir").join("writes.disabled");
    let svc = WriteService::new(r.host.clone(), r.people(), r.audit.clone(), cfg(), nowhere.clone(), Some(clk));
    let p = svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
    let id = p["request_id"].as_str().unwrap().to_string();
    let out = svc.kill(&operator("olga"), "test").unwrap();
    assert_eq!((out["kill_switch"].clone(), out["persistent"].clone()), (json!(true), json!(false)));
    assert!(out["warning"].as_str().unwrap().contains("restart"), "{out}");
    assert!(!nowhere.exists());
    assert_eq!(svc.status()["kill_switch"], json!(true));
    assert_eq!(code(svc.approve(&admin("ada"), &id).await), Code::State, "the pending request was cancelled");
    assert_eq!(code(svc.request(&operator("olga"), r.req("SETPOINT", json!(71))).await), Code::Killswitch);
    assert_eq!(r.sends(), 0);
}

/// The log shows when writes were switched on or off by a reload, and the status gives the audit head to keep elsewhere.
#[tokio::test]
async fn a_changed_node_switch_is_audited_and_the_status_gives_the_audit_head() {
    let r = rig("nodestate", Confirm::None);
    r.svc.reconfigure(cfg()); // no change: no line
    assert!(r.actions().is_empty());
    r.svc.reconfigure(WritesCfg { enabled: false, ..cfg() });
    r.svc.reconfigure(cfg());
    assert_eq!(r.actions(), ["write.node_state", "write.node_state"]);
    let lines = r.audit.tail(2, 0, &AuditFilter::default());
    assert_eq!(lines[0]["detail"]["enabled"], json!(true));
    assert_eq!(lines[1]["detail"]["enabled"], json!(false));
    assert_eq!(lines[0]["who"], "system");
    let head = r.svc.status()["audit_head"].clone();
    let (seq, hash) = r.audit.head().unwrap();
    assert_eq!(head, json!({"seq": seq, "hash": hash}));
    r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
    assert_ne!(r.svc.status()["audit_head"], head, "the head moves with every line");
}

/// A name that differs only in case is the same person for the two-person rule; a request is approved or confirmed only the way
/// its mode says.
#[tokio::test]
async fn the_two_person_rule_ignores_case_and_the_modes_do_not_mix() {
    let r = rig("modes", Confirm::TwoPerson);
    let p = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
    let id = p["request_id"].as_str().unwrap().to_string();
    assert_eq!(code(r.svc.approve(&admin("OLGA"), &id).await), Code::SamePrincipal);
    assert_eq!(
        code(r.svc.confirm(&operator("olga"), &id, "x", &json!(70)).await),
        Code::State,
        "no token for a two-person request"
    );
    assert_eq!(r.sends(), 0);
    let s = rig("modes2", Confirm::Single);
    let p = s.svc.request(&operator("olga"), s.req("SETPOINT", json!(70))).await.unwrap();
    let id = p["request_id"].as_str().unwrap().to_string();
    assert_eq!(
        code(s.svc.approve(&admin("ada"), &id).await),
        Code::State,
        "a single-confirmation request is not approved by another"
    );
    assert_eq!(s.sends(), 0);
}

// --- the accounts of the people (RFC 0005 section 6) -------------------------------------------------------

/// The account is asked for after everything the checks wait for: the last moment it can go is while the device answers.
#[tokio::test]
async fn a_write_is_not_sent_when_an_account_goes_before_the_sending() {
    let refused = |r: &Rig, id: &str, who: &str| {
        assert_eq!((r.sends(), r.svc.get(id).unwrap()["state"].clone()), (0, json!("refused")), "{who}");
        let last = &r.audit.tail(1, 0, &AuditFilter::default())[0];
        assert_eq!((&last["action"], &last["detail"]["reason"]), (&json!("write.refused"), &json!("write.account")));
        assert!(last["detail"]["message"].as_str().unwrap().starts_with(who), "{last}");
        assert!(!r.actions().contains(&"write.sending".to_string()), "{who}");
    };
    let r = rig("gone-none", Confirm::None);
    *r.host.goes_during_the_checks.lock().unwrap() = Some("olga".into());
    assert_eq!(code(r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await), Code::Account);
    let id = r.svc.list(None)[0]["request_id"].as_str().unwrap().to_string();
    refused(&r, &id, "olga");

    let r = rig("gone-single", Confirm::Single);
    let p = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
    let (id, token) = (p["request_id"].as_str().unwrap(), p["token"].as_str().unwrap());
    *r.host.goes_during_the_checks.lock().unwrap() = Some("olga".into());
    assert_eq!(code(r.svc.confirm(&operator("olga"), id, token, &json!(70)).await), Code::Account);
    refused(&r, id, "olga");

    // the requester, who has long left, as well as the approver, who is asking
    for who in ["olga", "ada"] {
        let r = rig(&format!("gone-two-{who}"), Confirm::TwoPerson);
        let p = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
        let id = p["request_id"].as_str().unwrap();
        *r.host.goes_during_the_checks.lock().unwrap() = Some(who.into());
        assert_eq!(code(r.svc.approve(&admin("ada"), id).await), Code::Account);
        refused(&r, id, who);
        assert_eq!(code(r.svc.approve(&admin("eve"), id).await), Code::State, "it cannot be approved again");
    }
}

/// The line of the audit log waits for the disk, so there is a last look behind it.
#[tokio::test]
async fn a_write_is_not_sent_when_an_account_goes_while_the_audit_line_is_written() {
    let r = rig("gone-audit", Confirm::None);
    let looks = AtomicUsize::new(0);
    let there_once: People = Arc::new(move |_| looks.fetch_add(1, Ordering::SeqCst) == 0);
    let clock = r.clock.clone();
    let clock: Clock = Arc::new(move || *clock.lock().unwrap());
    let kill_file = r.dir.join("writes.disabled");
    let svc = WriteService::new(r.host.clone(), there_once, r.audit.clone(), cfg(), kill_file, Some(clock));
    let refused = svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap_err();
    assert_eq!(refused.code, Code::Account);
    assert!(refused.message.starts_with("nothing was sent: olga has no enabled account"), "{refused}");
    assert_eq!(
        (r.sends(), r.actions()),
        (0, ["write.request", "write.sending", "write.done"].map(String::from).into())
    );
    let detail = &r.audit.tail(1, 0, &AuditFilter::default())[0]["detail"];
    assert_eq!((&detail["wire_status"], &detail["reason"]), (&json!("not sent"), &json!("write.account")));
}

#[tokio::test]
async fn a_write_that_waits_for_the_device_is_not_sent_when_its_account_goes_meanwhile() {
    let r = rig("gone-waiting", Confirm::None);
    let (slow, svc) = r.slowly(Held::OnTheWire);
    let ask = |name: &str, value: i64| {
        let (svc, who, req) = (svc.clone(), operator(name), r.req("SETPOINT", json!(value)));
        tokio::spawn(async move { svc.request(&who, req).await })
    };
    let first = ask("olga", 70);
    slow.entered.notified().await;
    let second = ask("omar", 71);
    let requests = AuditFilter { action: Some("write.request".into()), ..Default::default() };
    while r.audit.tail(10, 0, &requests).len() < 2 {
        tokio::task::yield_now().await;
    }
    r.goes("omar");
    slow.release.notify_one();
    assert_eq!(first.await.unwrap().unwrap()["state"], "written");
    assert_eq!(code(second.await.unwrap()), Code::Account);
    assert_eq!(r.sends(), 1);
}

#[tokio::test]
async fn what_somebody_asked_for_is_cancelled_with_their_account_and_nothing_else() {
    for confirm in [Confirm::Single, Confirm::TwoPerson] {
        let r = rig(&format!("cancel-of-{confirm:?}"), confirm);
        let mut ids = Vec::new();
        for (name, value) in [("Olga", 70), ("Olga", 71), ("omar", 72)] {
            let p = r.svc.request(&operator(name), r.req("SETPOINT", json!(value))).await.unwrap();
            ids.push(p["request_id"].as_str().unwrap().to_string());
        }
        // names are compared without regard to case, as everywhere
        assert_eq!(r.svc.cancel_of("olga", ACCOUNT_CHANGED), 2);
        assert_eq!(r.svc.cancel_of("olga", ACCOUNT_CHANGED), 0);
        let states: Vec<Json> = ids.iter().map(|id| r.svc.get(id).unwrap()["state"].clone()).collect();
        assert_eq!((&states[0], &states[1]), (&json!("cancelled"), &json!("cancelled")));
        assert_ne!(states[2], "cancelled");
        let filter = AuditFilter { action: Some("write.cancelled".into()), ..Default::default() };
        let lines = r.audit.tail(10, 0, &filter);
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| l["who"] == "Olga" && l["detail"]["reason"] == ACCOUNT_CHANGED), "{lines:?}");
        assert_eq!(r.sends(), 0);
    }
}

/// Whoever takes an account away cancels what waits at that moment. A request that is still in its checks then is not there yet,
/// so it looks for itself.
#[tokio::test]
async fn a_request_that_begins_to_wait_after_its_account_went_is_cancelled_too() {
    for confirm in [Confirm::Single, Confirm::TwoPerson] {
        let r = rig(&format!("late-{confirm:?}"), confirm);
        *r.host.goes_during_the_checks.lock().unwrap() = Some("olga".into());
        assert_eq!(code(r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await), Code::Account);
        assert!(r.svc.list(Some("pending")).is_empty());
        assert_eq!(r.svc.list(None)[0]["state"], "cancelled");
        assert_eq!(r.actions(), ["write.request", "write.cancelled"]);
        assert_eq!(r.svc.status()["counters"]["refused"], 1);
    }
}

/// It is no fault of the approver that the requester is gone, and a suspension would keep them from the next write.
#[tokio::test]
async fn an_account_that_is_gone_counts_against_nobody() {
    let limits = WriteLimits { refusals_before_suspension: 1, ..WriteLimits::default() };
    let r = rig_with("gone-suspend", Confirm::TwoPerson, WritesCfg { limits, ..cfg() }, true);
    let p = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
    r.goes("olga");
    assert_eq!(code(r.svc.approve(&admin("ada"), p["request_id"].as_str().unwrap()).await), Code::Account);
    assert!(r.svc.request(&admin("ada"), r.req("SETPOINT", json!(70))).await.is_ok(), "ada may still ask");
}

/// Nothing can be sent in this state, and the client can do nothing about it. It is an attempt all the same.
#[tokio::test]
async fn a_device_without_a_writer_is_refused_on_the_record_and_counts_against_nobody() {
    let limits = WriteLimits { refusals_before_suspension: 1, ..WriteLimits::default() };
    let r = rig_with("no-writer", Confirm::None, WritesCfg { limits, ..cfg() }, true);
    *r.host.no_writer.lock().unwrap() = true;
    for value in [70, 71] {
        assert_eq!(code(r.svc.request(&operator("olga"), r.req("SETPOINT", json!(value))).await), Code::NoWriter);
    }
    assert_eq!((r.sends(), r.actions()), (0, vec!["write.refused".to_string(); 2]));
    assert_eq!(r.audit.tail(1, 0, &AuditFilter::default())[0]["detail"]["reason"], "write.no_writer");
    assert_eq!(r.svc.status()["counters"]["refused"], 2);
    *r.host.no_writer.lock().unwrap() = false;
    let next = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(72))).await;
    assert_eq!(next.unwrap()["state"], "written", "olga is not suspended");
}

// --- what cancels everything that waits (D-754) -------------------------------------------------------------

/// Whoever has to confirm or approve this answer to a request of `olga` does.
async fn confirmed(svc: &WriteService, asked: &Json) -> Result<Json, Refusal> {
    let id = asked["request_id"].as_str().unwrap();
    if asked["preview"]["confirm"] == "two_person" {
        return svc.approve(&admin("ada"), id).await;
    }
    svc.confirm(&operator("olga"), id, asked["token"].as_str().unwrap_or("-"), &asked["preview"]["requested"]).await
}

/// The reason in the log, the one in the answer, what stops all writes, and what lets them go again.
const STOPS: [(&str, Code, Meanwhile, Meanwhile); 3] = [
    (
        "killswitch",
        Code::Killswitch,
        |_, svc| drop(svc.kill(&admin("ada"), "test").unwrap()),
        |r, _| std::fs::remove_file(r.dir.join("writes.disabled")).unwrap(),
    ),
    (
        "writes.enabled turned off",
        Code::NodeDisabled,
        |_, svc| svc.reconfigure(WritesCfg { enabled: false, ..one_refusal() }),
        |_, svc| svc.reconfigure(one_refusal()),
    ),
    (
        "failover",
        Code::Standby,
        |r, svc| {
            *r.host.active.lock().unwrap() = false;
            svc.failover();
        },
        |r, _| *r.host.active.lock().unwrap() = true,
    ),
];

/// Whoever is refused once is suspended.
fn one_refusal() -> WritesCfg {
    WritesCfg { limits: WriteLimits { refusals_before_suspension: 1, ..WriteLimits::default() }, ..cfg() }
}

/// A request in its checks is not stored yet, so whoever cancels what waits does not find it. It can be for a long time: the device is
/// asked for its identity, and the wire of its channel can be busy.
#[tokio::test]
async fn a_request_that_was_in_its_checks_when_everything_was_cancelled_does_not_begin_to_wait() {
    for (n, (why, reason, stop, end)) in STOPS.into_iter().enumerate() {
        for confirm in [Confirm::Single, Confirm::TwoPerson] {
            for is_over in [false, true] {
                let what = format!("{why}, {confirm:?}, over when the checks are: {is_over}");
                let r = rig(&format!("late-stop-{n}-{confirm:?}-{is_over}"), confirm);
                let (slow, svc) = r.slowly_with(Held::InItsChecks, one_refusal());
                // it is not the first stop of this node
                stop(&r, &svc);
                end(&r, &svc);
                let ask = |value: i64| {
                    let (svc, req) = (svc.clone(), r.req("SETPOINT", json!(value)));
                    tokio::spawn(async move { svc.request(&operator("olga"), req).await })
                };
                let asked = ask(70);
                slow.entered.notified().await;
                stop(&r, &svc);
                if is_over {
                    end(&r, &svc);
                }
                slow.release.notify_one();
                let refusal = asked.await.unwrap().expect_err(&what);
                assert_eq!(refusal.code, reason, "{what}");

                // one request, which was cancelled: the record, the status and the log say the same
                let record = svc.list(None).remove(0);
                assert_eq!((&record["state"], &svc.status()["waiting"]), (&json!("cancelled"), &json!(0)), "{what}");
                let counted = json!({"requests": 1, "written": 0, "refused": 1, "unknown": 0, "failed": 0});
                assert_eq!(svc.status()["counters"], counted, "{what}");
                let mut lines = r.audit.tail(9, 0, &AuditFilter::default());
                lines.retain(|l| l["who"] == "olga");
                let said = |l: &Json| json!([l["action"], l["detail"]["request_id"], l["detail"]["reason"]]);
                let id = &record["request_id"];
                assert_eq!(
                    lines.iter().map(said).collect::<Vec<_>>(),
                    [json!(["write.cancelled", id, why]), json!(["write.request", id, null])],
                    "{what}"
                );

                // nobody brings it back when the stop is over, and it is no fault of olga, who may ask again
                if !is_over {
                    end(&r, &svc);
                }
                let next = ask(71);
                slow.entered.notified().await;
                slow.release.notify_one();
                next.await.unwrap().expect(&what);
                assert_eq!(code(confirmed(&svc, &record).await), Code::State, "{what}");
                assert_eq!(r.sends(), 0, "{what}");
            }
        }
    }
}

/// Only the late one: whoever asks when the stop is over, or with a new account of the name, waits for a confirmation as always.
#[tokio::test]
async fn a_request_that_is_cancelled_after_its_checks_takes_no_other_one_with_it() {
    let account: (&str, Code, Meanwhile, Meanwhile) = ("account", Code::Account, |r, _| r.goes("olga"), |_, _| ());
    for (n, (why, reason, stop, end)) in STOPS.into_iter().chain([account]).enumerate() {
        let r = rig(&format!("late-alone-{n}"), Confirm::Single);
        let (slow, svc) = r.slowly(Held::InItsChecks);
        let late = tokio::spawn({
            let (svc, req) = (svc.clone(), r.req("SETPOINT", json!(70)));
            async move { svc.request(&operator("olga"), req).await }
        });
        slow.entered.notified().await;
        stop(&r, &svc);
        end(&r, &svc);
        *slow.held.lock().unwrap() = None;
        let olga = Principal { person: 2, ..operator("olga") };
        let next = svc.request(&olga, r.req("SETPOINT", json!(71))).await.expect(why);
        slow.release.notify_one();
        assert_eq!(late.await.unwrap().expect_err(why).code, reason);
        let (id, token) = (next["request_id"].as_str().unwrap(), next["token"].as_str().unwrap());
        assert_eq!(svc.confirm(&olga, id, token, &json!(71)).await.expect(why)["state"], "written", "{why}");
        assert_eq!(r.sends(), 1, "{why}");
    }
}

/// It waits for nobody's word, so there is nothing to cancel: what is true when it goes decides.
#[tokio::test]
async fn a_write_that_needs_no_confirmation_goes_when_the_stop_is_over_by_the_end_of_its_checks() {
    for (n, (why, reason, stop, end)) in STOPS.into_iter().enumerate() {
        for is_over in [false, true] {
            let r = rig(&format!("none-stop-{n}-{is_over}"), Confirm::None);
            let (slow, svc) = r.slowly(Held::InItsChecks);
            let asked = tokio::spawn({
                let (svc, req) = (svc.clone(), r.req("SETPOINT", json!(70)));
                async move { svc.request(&operator("olga"), req).await }
            });
            slow.entered.notified().await;
            stop(&r, &svc);
            if is_over {
                end(&r, &svc);
                slow.release.notify_one();
                slow.entered.notified().await; // the checks before the frame
            }
            slow.release.notify_one();
            let answer = asked.await.unwrap();
            let mut actions = r.actions();
            actions.retain(|a| !["write.killswitch", "write.node_state"].contains(&a.as_str()));
            if is_over {
                assert_eq!((answer.unwrap()["state"].as_str(), r.sends()), (Some("written"), 1), "{why}");
                assert_eq!(actions, ["write.request", "write.sending", "write.done"], "{why}");
            } else {
                assert_eq!((code(answer), r.sends()), (reason, 0), "{why}");
                assert_eq!(actions, ["write.request", "write.refused"], "{why}");
            }
        }
    }
}

// --- the last look (D-753) ----------------------------------------------------------------------------------

/// Something that happens while an approved write waits for the wire.
type Meanwhile = fn(&Rig, &Arc<WriteService>);

/// The wire of a channel can be busy for a long time, with the timeout of a poll or with a browse. Whatever is true when it is
/// free decides, and not what was true when the write began to wait.
#[tokio::test]
async fn a_write_that_waited_for_the_wire_goes_out_only_if_it_would_still_be_allowed() {
    let cases: &[(&str, Meanwhile, Option<Code>)] = &[
        ("nothing", |_, _| (), None),
        ("a fresh value came in", |r, _| r.host.set("SETPOINT", Value::Int(51)), None),
        ("the kill switch", |_, svc| drop(svc.kill(&operator("olga"), "test").unwrap()), Some(Code::Killswitch)),
        (
            "its file made by hand",
            |r, _| std::fs::write(r.dir.join("writes.disabled"), "").unwrap(),
            Some(Code::Killswitch),
        ),
        (
            "writes.enabled off",
            |_, svc| svc.reconfigure(WritesCfg { enabled: false, ..cfg() }),
            Some(Code::NodeDisabled),
        ),
        ("no interface", |_, svc| svc.reconfigure(WritesCfg { interfaces: vec![], ..cfg() }), Some(Code::Interface)),
        ("the node a standby", |r, _| *r.host.active.lock().unwrap() = false, Some(Code::Standby)),
        ("an interlock false", |r, _| r.host.set("REMOTE", Value::Bool(false)), Some(Code::Interlock)),
        (
            "an interlock tag bad",
            |r, _| r.host.values.lock().unwrap().get_mut("FAULT").unwrap().1 = Quality::BadComm,
            Some(Code::InterlockUnknown),
        ),
        (
            "the value too old",
            |r, _| r.host.values.lock().unwrap().get_mut("SETPOINT").unwrap().2 = 2001,
            Some(Code::Stale),
        ),
        (
            "the value too old when a reload lets the look go on",
            |r, _| *r.host.held_by_a_reload.lock().unwrap() = 2001,
            Some(Code::Stale),
        ),
        ("the step too big", |r, _| r.host.set("SETPOINT", Value::Int(5)), Some(Code::Step)),
        ("the account gone", |r, _| r.goes("olga"), Some(Code::Account)),
        (
            "the device switched off",
            |r, _| r.host.device.lock().unwrap().writes.as_mut().unwrap().enabled = false,
            Some(Code::DeviceDisabled),
        ),
        ("the device disabled", |r, _| r.host.device.lock().unwrap().enabled = false, Some(Code::DeviceDisabled)),
        ("the grant gone", |r, _| r.host.reload(|t| t.write = None), Some(Code::NoGrant)),
        ("the grant narrower", |r, _| r.host.reload(|t| t.write.as_mut().unwrap().max = Some(60.0)), Some(Code::Range)),
        (
            "the grant without the role",
            |r, _| r.host.reload(|t| t.write.as_mut().unwrap().roles = vec!["admin".into()]),
            Some(Code::Role),
        ),
        (
            "another confirmation",
            |r, _| r.host.reload(|t| t.write.as_mut().unwrap().confirm = Confirm::TwoPerson),
            Some(Code::State),
        ),
        ("another address", |r, _| r.host.reload(|t| t.address = "40002".into()), Some(Code::State)),
        (
            "another address, and nothing read there yet",
            |r, _| {
                r.host.reload(|t| t.address = "40002".into());
                r.host.values.lock().unwrap().clear();
            },
            Some(Code::State),
        ),
        ("nothing read yet since a reload", |r, _| r.host.values.lock().unwrap().clear(), Some(Code::Stale)),
        (
            "an interlock tag not read yet since a reload",
            |r, _| drop(r.host.values.lock().unwrap().remove("REMOTE")),
            Some(Code::InterlockUnknown),
        ),
        ("another host", |r, _| r.host.device.lock().unwrap().host = "192.0.2.11".into(), Some(Code::State)),
        (
            "another pin",
            |r, _| r.host.device.lock().unwrap().writes.as_mut().unwrap().identity = Some(json!({"model": "x"})),
            Some(Code::State),
        ),
    ];
    let mut wrong = Vec::new();
    for (n, (what, meanwhile, refused)) in cases.iter().enumerate() {
        let r = rig(&format!("look-{n}"), Confirm::None);
        let (slow, svc) = r.slowly(Held::BeforeTheWire);
        let asked = {
            let (svc, req) = (svc.clone(), r.req("SETPOINT", json!(70)));
            tokio::spawn(async move { svc.request(&operator("olga"), req).await })
        };
        slow.entered.notified().await;
        meanwhile(&r, &svc);
        slow.release.notify_one();
        let answer = asked.await.unwrap();
        if r.sends() != usize::from(refused.is_none()) || answer.as_ref().err().map(|e| e.code) != *refused {
            let answer = answer.map(|done| done["state"].to_string()).map_err(|refusal| refusal.to_string());
            wrong.push(format!("{what}: {} frame(s), {answer:?}, expected {refused:?}", r.sends()));
        }
    }
    assert!(wrong.is_empty(), "after the wait:\n{}", wrong.join("\n"));
}

/// Nothing was sent, and why: the answer, the record and the log say the same. It is one refused request, and it is no fault of
/// the client, who would be suspended for some of these reasons before the wait.
#[tokio::test]
async fn what_the_last_look_refuses_is_recorded_once_and_counts_against_nobody() {
    let limits = WriteLimits { refusals_before_suspension: 1, ..WriteLimits::default() };
    let r = rig("look-record", Confirm::None);
    let (slow, svc) = r.slowly_with(Held::BeforeTheWire, WritesCfg { limits, ..cfg() });
    let ask = |value: i64| {
        let (svc, req) = (svc.clone(), r.req("SETPOINT", json!(value)));
        tokio::spawn(async move { svc.request(&operator("olga"), req).await })
    };
    let refused = ask(70);
    slow.entered.notified().await;
    r.host.set("REMOTE", Value::Bool(false));
    slow.release.notify_one();
    let refused = refused.await.unwrap().unwrap_err();
    assert_eq!(refused.code, Code::Interlock);
    let why = refused.message.strip_prefix("nothing was sent: ").expect("it says that nothing was sent").to_string();
    assert!(why.contains("REMOTE is False"), "{why}");

    assert_eq!(
        (r.sends(), r.actions()),
        (0, ["write.request", "write.sending", "write.done"].map(String::from).into())
    );
    let done = r.audit.tail(1, 0, &AuditFilter::default())[0]["detail"].clone();
    let record = svc.list(None)[0].clone();
    assert_eq!(record["state"], "refused");
    for (what, said) in [("the log", &done), ("the record", &record["result"])] {
        assert_eq!(
            (&said["outcome"], &said["wire_status"], &said["reason"], &said["note"]),
            (&json!("refused"), &json!("not sent"), &json!("write.interlock"), &json!(why)),
            "{what}"
        );
    }
    let counted = |requests: u64, written: u64| json!({"requests": requests, "written": written, "refused": 1, "unknown": 0, "failed": 0});
    assert_eq!(svc.status()["counters"], counted(1, 0));

    r.host.set("REMOTE", Value::Bool(true));
    let next = ask(71);
    slow.release.notify_one();
    assert_eq!(next.await.unwrap().unwrap()["state"], "written", "olga is not suspended");
    assert_eq!(svc.status()["counters"], counted(2, 1));
    assert!(r.audit.verify().ok());
}

/// The checks look at the devices that run, and a worker sends to the device it was started with.
#[tokio::test]
async fn a_write_is_not_sent_by_a_worker_that_knows_another_device_than_the_one_that_was_checked() {
    let r = rig("look-sender", Confirm::None);
    let mut other = device(Confirm::None);
    other.host = "192.0.2.11".into();
    *r.host.of_the_sender.lock().unwrap() = Some(other);
    assert_eq!(code(r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await), Code::State);
    assert_eq!(r.sends(), 0);
}

/// What somebody confirmed is the preview, so a reload voids it as long as the write waits for its turn at the device too.
#[tokio::test]
async fn a_confirmed_write_that_waits_its_turn_is_void_when_the_configuration_changes_meanwhile() {
    for (confirm, void) in [(Confirm::Single, Code::Token), (Confirm::TwoPerson, Code::State)] {
        let r = rig(&format!("void-{confirm:?}"), confirm);
        let (slow, svc) = r.slowly(Held::OnTheWire);
        let mut ids = Vec::new();
        let mut asked = Vec::new();
        for value in [70, 71] {
            let p = svc.request(&operator("olga"), r.req("SETPOINT", json!(value))).await.unwrap();
            let id = p["request_id"].as_str().unwrap().to_string();
            ids.push(id.clone());
            let (me, token) = (svc.clone(), p["token"].as_str().map(String::from));
            asked.push(tokio::spawn(async move {
                match token {
                    Some(token) => me.confirm(&operator("olga"), &id, &token, &json!(value)).await,
                    None => me.approve(&admin("ada"), &id).await,
                }
            }));
            while svc.get(ids.last().unwrap()).unwrap()["state"] != "sending" {
                tokio::task::yield_now().await;
            }
        }
        slow.entered.notified().await; // the first is on the wire, and the second waits for it
        r.host.device.lock().unwrap().host = "192.0.2.11".into();
        *r.host.revision.lock().unwrap() = "rev2".into();
        slow.release.notify_one();
        let second = asked.pop().unwrap();
        assert_eq!(asked.pop().unwrap().await.unwrap().unwrap()["state"], "written", "the one on the wire finishes");
        slow.release.notify_one();
        assert_eq!(code(second.await.unwrap()), void, "{confirm:?}");
        assert_eq!((r.sends(), svc.get(&ids[1]).unwrap()["state"].clone()), (1, json!("refused")), "{confirm:?}");
    }
}

/// Nobody can say whether the switch is off when its file cannot be looked at, so it counts as on.
#[cfg(unix)]
#[tokio::test]
async fn a_kill_switch_file_that_cannot_be_looked_at_counts_as_there() {
    let r = rig("unseen", Confirm::None);
    let kill_file = r.dir.join("writes.disabled");
    std::os::unix::fs::symlink(&kill_file, &kill_file).unwrap(); // a loop
    let refused = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await;
    assert_eq!((code(refused), r.sends()), (Code::Killswitch, 0));
    assert_eq!(r.svc.status()["kill_switch"], json!(true));
}

/// Somebody saw an address, a scale and a host, and only that may be confirmed. A reload can come while the request still waits for
/// the device, and it has read its files some time before its devices are in place.
#[tokio::test]
async fn a_preview_of_the_configuration_before_a_reload_is_void_after_it() {
    for (confirm, void) in [(Confirm::Single, Code::Token), (Confirm::TwoPerson, Code::State)] {
        for during_the_checks in [true, false] {
            let what = format!("{confirm:?}, during its checks: {during_the_checks}");
            let r = rig(&format!("void-preview-{confirm:?}-{during_the_checks}"), confirm);
            if during_the_checks {
                *r.host.reloads_during_the_checks.lock().unwrap() = true;
            } else {
                *r.host.loading.lock().unwrap() = Some("rev2".into());
            }
            let p = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
            assert_eq!(p["preview"]["address"], "40001", "{what}");
            r.host.reload(|tag| tag.address = "40005".into());
            let id = p["request_id"].as_str().unwrap();
            let answer = match p["token"].as_str() {
                Some(token) => r.svc.confirm(&operator("olga"), id, token, &json!(70)).await,
                None => r.svc.approve(&admin("ada"), id).await,
            };
            assert_eq!((answer.map_err(|refusal| refusal.code), r.sends()), (Err(void), 0), "{what}");
            // and the log says of which revision the address was
            let filter = AuditFilter { action: Some("write.request".into()), ..Default::default() };
            let line = r.audit.tail(1, 0, &filter).remove(0);
            assert_eq!((&line["detail"]["address"], &line["revision"]), (&json!("40001"), &json!("rev1")), "{what}");
        }
    }
}

/// One reload has read its files when the write is asked for, and its devices come before the outcome is recorded.
#[tokio::test]
async fn every_line_about_a_write_has_the_revision_whose_address_it_names() {
    let r = rig("revision-of-the-lines", Confirm::None);
    *r.host.loading.lock().unwrap() = Some("rev2".into());
    *r.host.reloads_before_the_read_back.lock().unwrap() = true;
    r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
    let lines = r.audit.tail(9, 0, &AuditFilter::default()); // the newest first
    let said: Vec<_> = lines.iter().map(|l| json!([l["action"], l["revision"], l["detail"]["address"]])).collect();
    assert_eq!(said, ["write.done", "write.sending", "write.request"].map(|line| json!([line, "rev1", "40001"])));
}

/// A revision that is another one after the checks tells of a reload during them.
#[tokio::test]
async fn a_confirmed_write_is_void_when_a_reload_begins_during_its_checks() {
    let r = rig("void-checks", Confirm::Single);
    let p = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
    *r.host.reloads_during_the_checks.lock().unwrap() = true;
    let (id, token) = (p["request_id"].as_str().unwrap(), p["token"].as_str().unwrap());
    assert_eq!(code(r.svc.confirm(&operator("olga"), id, token, &json!(70)).await), Code::Token);
    assert_eq!(r.sends(), 0);
}

/// Nobody had to confirm it when it was asked for, and nobody was asked to. The reload comes during the checks of the request, or during
/// those that come when the write has its turn at the device.
#[tokio::test]
async fn a_write_that_nobody_confirmed_is_not_sent_when_its_grant_wants_a_confirmation_by_then() {
    for confirm in [Confirm::Single, Confirm::TwoPerson] {
        for in_its_turn in [false, true] {
            let r = rig(&format!("unconfirmed-{confirm:?}-{in_its_turn}"), Confirm::None);
            let (slow, svc) = r.slowly(Held::InItsChecks);
            let (me, req) = (svc.clone(), r.req("SETPOINT", json!(70)));
            let waiting = tokio::spawn(async move { me.request(&operator("olga"), req).await });
            slow.entered.notified().await;
            if in_its_turn {
                slow.release.notify_one();
                slow.entered.notified().await;
            }
            r.host.reload(|tag| tag.write.as_mut().unwrap().confirm = confirm);
            *slow.held.lock().unwrap() = None;
            slow.release.notify_one();
            assert_eq!(code(waiting.await.unwrap()), Code::State, "{confirm:?}, {in_its_turn}");
            assert_eq!(r.sends(), 0, "{confirm:?}, {in_its_turn}");
        }
    }
}

/// The host says in one answer what runs and of which revision it is, so a reload comes before that or after it: whenever it comes, a
/// line has the address of its revision, and the address that somebody confirms is the one that is written.
#[tokio::test]
async fn an_address_and_its_revision_belong_together_whenever_a_reload_comes() {
    let lines = |r: &Rig| -> Vec<(Json, Json)> {
        let lines = r.audit.tail(9, 0, &AuditFilter::default());
        lines.iter().map(|l| (l["revision"].clone(), l["detail"]["address"].clone())).collect()
    };
    for asked in 1..=4 {
        let r = rig(&format!("one-moment-{asked}"), Confirm::None);
        r.host.reloads_after_asking.store(asked, Ordering::SeqCst);
        // the last look refuses it when the reload came between its checks and that
        let _ = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await;
        assert_eq!(*r.host.revision.lock().unwrap(), "rev2", "the reload came after question {asked}");
        for (revision, address) in lines(&r) {
            assert_eq!(address, if revision == "rev1" { "40001" } else { "40005" }, "{revision}, question {asked}");
        }
    }
    for confirm in [Confirm::Single, Confirm::TwoPerson] {
        let r = rig(&format!("one-moment-{confirm:?}"), confirm);
        r.host.reloads_after_asking.store(1, Ordering::SeqCst);
        let p = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
        // the reload is undone: the same project has the same revision, and what was shown of it is good again
        r.host.reload(|tag| tag.address = "40001".into());
        *r.host.revision.lock().unwrap() = "rev1".into();
        confirmed(&r.svc, &p).await.unwrap();
        assert_eq!(lines(&r), vec![(json!("rev1"), p["preview"]["address"].clone()); 3], "{confirm:?}");
    }
}

/// The look can be held up itself, by a reload that is putting its devices in place. What stops every write is asked at its end.
#[tokio::test]
async fn what_is_switched_off_during_the_last_look_still_stops_the_write() {
    let cases: [(&str, Meanwhile, Code); 3] = [
        ("the kill switch", |_, svc| drop(svc.kill(&admin("ada"), "test").unwrap()), Code::Killswitch),
        ("writes.enabled off", |_, svc| svc.reconfigure(WritesCfg { enabled: false, ..cfg() }), Code::NodeDisabled),
        ("the node a standby", |r, _| *r.host.active.lock().unwrap() = false, Code::Standby),
    ];
    for (n, (what, meanwhile, reason)) in cases.into_iter().enumerate() {
        let r = Arc::new(rig(&format!("look-end-{n}"), Confirm::None));
        let this: Arc<OnceLock<Arc<WriteService>>> = Arc::default();
        // the accounts come after everything else that is asked of the write: at first before `write.sending`, then in the look
        let looks = AtomicUsize::new(0);
        let people: People = Arc::new({
            let (r, this) = (r.clone(), this.clone());
            move |_| {
                if looks.fetch_add(1, Ordering::SeqCst) == 1 {
                    meanwhile(&r, this.get().unwrap());
                }
                true
            }
        });
        let (clock, kill_file) = (r.clock.clone(), r.dir.join("writes.disabled"));
        let clock: Clock = Arc::new(move || *clock.lock().unwrap());
        let svc = WriteService::new(r.host.clone(), people, r.audit.clone(), cfg(), kill_file, Some(clock));
        let _ = this.set(svc.clone());
        let answer = svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await;
        assert_eq!(
            (r.sends(), answer.as_ref().err().map(|refusal| refusal.code)),
            (0, Some(reason)),
            "{what}: {answer:?}"
        );
    }
}

/// The line `write.done` waits for the disk with the thread it runs on, and whoever was next for the wire was woken on that same
/// thread: it has to get its turn before.
#[tokio::test]
async fn the_next_in_line_for_the_wire_does_not_wait_for_the_disk_of_the_log() {
    let r = Arc::new(rig("look-next", Confirm::None));
    let (slow, svc) = r.slowly(Held::BeforeTheWire);
    let asked = {
        let (svc, req) = (svc.clone(), r.req("SETPOINT", json!(70)));
        tokio::spawn(async move { svc.request(&operator("olga"), req).await })
    };
    slow.entered.notified().await;
    let next = tokio::spawn({
        let (r, slow) = (r.clone(), slow.clone());
        async move {
            let _wire = slow.wire.lock().await;
            r.actions()
        }
    });
    tokio::task::yield_now().await; // it is in the queue
    r.host.set("REMOTE", Value::Bool(false));
    slow.release.notify_one();
    assert_eq!(
        next.await.unwrap(),
        ["write.request", "write.sending"],
        "it had the wire before `write.done` was written"
    );
    assert_eq!(code(asked.await.unwrap()), Code::Interlock);
    assert_eq!(r.actions().last().unwrap(), "write.done");
}

/// The status says how the audit log ends, and whoever asks for that waits while the disk does not answer. They must not have the
/// lock of the pipeline then: the last look takes it, with the wire of the channel in its hand.
#[cfg(target_os = "linux")]
#[test]
fn whoever_asks_for_the_status_while_the_disk_hangs_holds_up_nobody_else() {
    use std::os::unix::fs::OpenOptionsExt;
    const O_NONBLOCK: i32 = 0o4000;
    let r = rig("look-status", Confirm::None);
    // a pipe that nobody writes to: whoever reads the log waits
    let pipe = r.dir.join("audit.jsonl");
    assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
    let status = std::thread::spawn({
        let svc = r.svc.clone();
        move || svc.status()
    });
    // it can be opened for writing like this only when somebody reads it, who then waits for what comes or for its end
    let open = || std::fs::OpenOptions::new().write(true).custom_flags(O_NONBLOCK).open(&pipe).ok();
    let mut writer = None;
    until("the status waits for the disk", 30, || {
        writer = open();
        writer.is_some()
    });
    let (tx, rx) = std::sync::mpsc::channel();
    let other = std::thread::spawn({
        let svc = r.svc.clone();
        move || tx.send(svc.list(None).len())
    });
    let answered = rx.recv_timeout(std::time::Duration::from_secs(10));
    assert!(!status.is_finished());
    drop(writer);
    assert_eq!(status.join().unwrap()["counters"]["requests"], 0);
    other.join().unwrap().unwrap();
    assert_eq!(answered, Ok(0), "the other one waited for the disk too");
}

/// The list for the page Writes says of each tag with a grant what a request would be told first, and changes nothing.
#[tokio::test]
async fn the_list_of_writable_tags_says_who_can_write_what_now() {
    let r = rig("list", Confirm::None);
    let one = |who: &Principal| {
        let mut items = r.svc.writable_tags(who);
        assert_eq!(items.len(), 1, "only the tag with a grant: {items:?}");
        items.remove(0)
    };
    let olga = operator("olga");
    let item = one(&olga);
    assert_eq!((&item["device"], &item["tag"], &item["dtype"]), (&json!(DEV), &json!("SETPOINT"), &json!("int16")));
    assert_eq!((&item["value"], &item["quality"], &item["write"]["max"]), (&json!(50), &json!("good"), &json!(100.0)));
    assert_eq!((&item["can_write"], &item["reason"], &item["last"]), (&json!(true), &json!(null), &json!(null)));

    // each layer that is off is the reason, and is the one the request gets too
    let off = |why: &str| {
        let item = one(&olga);
        assert_eq!((&item["can_write"], &item["reason"]), (&json!(false), &json!(why)), "{item}");
        assert!(item["message"].as_str().is_some_and(|m| !m.is_empty()));
    };
    r.host.set("REMOTE", Value::Bool(false));
    off("write.interlock");
    assert_eq!(code(r.svc.request(&olga, r.req("SETPOINT", json!(55))).await), Code::Interlock);
    r.host.set("REMOTE", Value::Bool(true));
    r.host.device.lock().unwrap().tags[0].write.as_mut().unwrap().maintenance_only = true;
    off("write.maintenance_closed");
    r.host.device.lock().unwrap().tags[0].write.as_mut().unwrap().maintenance_only = false;
    r.host.device.lock().unwrap().tags[0].write.as_mut().unwrap().roles = vec!["admin".into()];
    off("write.role");
    assert_eq!(one(&admin("ada"))["can_write"], true, "it depends on who asks");
    r.host.device.lock().unwrap().tags[0].write.as_mut().unwrap().roles.push("operator".into());
    r.host.device.lock().unwrap().writes.as_mut().unwrap().enabled = false;
    off("write.device_disabled");
    r.host.device.lock().unwrap().writes.as_mut().unwrap().enabled = true;
    *r.host.active.lock().unwrap() = false;
    off("write.standby");
    *r.host.active.lock().unwrap() = true;

    // the last request, and looking at the list was no request and no refusal
    let refused = r.svc.status()["counters"]["refused"].clone();
    r.svc.request(&olga, r.req("SETPOINT", json!(60))).await.unwrap();
    let last = one(&olga)["last"].clone();
    assert_eq!(
        (&last["state"], &last["requested"], &last["requested_by"]),
        (&json!("written"), &json!(60), &json!("olga"))
    );
    std::fs::write(r.dir.join("writes.disabled"), "").unwrap();
    off("write.killswitch");
    assert_eq!(r.svc.status()["counters"]["refused"], refused);
    assert_eq!(r.sends(), 1);
}

// --- several values together (D-759) --------------------------------------------------------------------------------------

/// The device with the settings `A`, `B` and `C` as well, each with its own confirmation. They take 0 to 100 and are 50.
fn batch_rig(name: &str, confirm: [Confirm; 3], node: WritesCfg) -> Rig {
    let r = rig_with(name, Confirm::Single, node, true);
    for (n, (tag, confirm)) in ["A", "B", "C"].into_iter().zip(confirm).enumerate() {
        let mut t = Tag::new(tag, &format!("4010{n}"), DType::Int16);
        t.write = Some(Box::new(grant(confirm)));
        r.host.device.lock().unwrap().tags.push(t);
        r.host.set(tag, Value::Int(50));
    }
    r
}

impl Rig {
    fn batch(&self, values: &[(&str, i64)]) -> NewBatch {
        let one = self.req("-", Json::Null);
        let item = |(tag, v): &(&str, i64)| BatchItem { device: DEV.into(), tag: (*tag).into(), value: json!(v) };
        NewBatch {
            items: values.iter().map(item).collect(),
            idempotency_key: one.idempotency_key,
            client_time: one.client_time,
        }
    }
    fn written(&self) -> Vec<(String, Value)> {
        self.host.frames.lock().unwrap().clone()
    }
}

fn states(batch: &Json) -> Vec<&str> {
    batch["items"].as_array().unwrap().iter().map(|i| i["state"].as_str().unwrap()).collect()
}

const ABC: [(&str, i64); 3] = [("C", 1), ("A", 2), ("B", 3)];

fn abc() -> Vec<(String, Value)> {
    ABC.iter().map(|(tag, v)| ((*tag).to_string(), Value::Int(*v))).collect()
}

#[tokio::test]
async fn a_batch_is_previewed_and_confirmed_as_one_and_written_in_its_order() {
    let r = batch_rig("batch", [Confirm::Single, Confirm::None, Confirm::Single], cfg());
    let op = operator("olga");
    let p = r.svc.request_batch(&op, r.batch(&ABC)).await.unwrap();
    assert_eq!((p["state"].as_str().unwrap(), states(&p)), ("previewed", vec!["previewed"; 3]));
    assert!(r.written().is_empty(), "a preview puts nothing on the wire, also of a tag without a confirmation");
    let (id, token) = (p["batch_id"].as_str().unwrap(), p["token"].as_str().unwrap());
    let one = p["items"][0]["request_id"].as_str().unwrap();
    assert!(p["items"][0].get("token").is_none());
    // one value of it cannot go alone, nor can somebody else, another token, or other values
    assert_eq!(code(r.svc.confirm(&op, one, token, &json!(1)).await), Code::State);
    let values = [json!(1), json!(2), json!(3)];
    assert_eq!(code(r.svc.confirm_batch(&operator("omar"), id, token, &values).await), Code::NotRequester);
    assert_eq!(code(r.svc.confirm_batch(&op, id, "nonsense", &values).await), Code::Token);
    assert_eq!(code(r.svc.confirm_batch(&op, id, token, &values[..2]).await), Code::Token);
    assert_eq!(code(r.svc.confirm_batch(&op, id, token, &[json!(2), json!(1), json!(3)]).await), Code::Token);
    assert_eq!(code(r.svc.confirm_batch(&op, "b_none", token, &values).await), Code::State);
    assert!(r.written().is_empty());

    let done = r.svc.confirm_batch(&op, id, token, &values).await.unwrap();
    assert_eq!((done["state"].as_str().unwrap(), done["written"].clone()), ("written", json!(3)), "{done}");
    assert_eq!(done["items"][1]["result"]["read_back"]["matches"], json!(true));
    assert_eq!(r.written(), abc());
    assert_eq!(code(r.svc.confirm_batch(&op, id, token, &values).await), Code::State, "once");
    // every value has the lines of a request of its own, with the batch in them
    let lines = r.audit.tail(100, 0, &AuditFilter::default());
    for action in ["write.request", "write.sending", "write.done"] {
        let of: Vec<&Json> = lines.iter().filter(|l| l["action"] == action).collect();
        assert!(of.len() == 3 && of.iter().all(|l| l["detail"]["batch_id"] == json!(id)), "{action}: {of:?}");
    }
    assert!(r.audit.verify().ok());
}

#[tokio::test]
async fn a_batch_nobody_has_to_confirm_is_written_at_once() {
    let r = batch_rig("batch-none", [Confirm::None; 3], cfg());
    let request = r.batch(&ABC);
    let done = r.svc.request_batch(&operator("olga"), request.clone()).await.unwrap();
    assert_eq!((done["state"].as_str().unwrap(), done.get("token")), ("written", None));
    assert_eq!(r.written(), abc());
    let again = r.svc.request_batch(&operator("olga"), request).await.unwrap_err();
    assert_eq!(again.refusal.code, Code::Replay);
    assert_eq!(r.sends(), 3);
}

#[tokio::test]
async fn one_value_that_is_refused_refuses_the_batch_and_every_reason_is_given() {
    let g = WritesCfg { limits: WriteLimits { refusals_before_suspension: 2, ..cfg().limits }, ..cfg() };
    let r = batch_rig("batch-refused", [Confirm::None, Confirm::None, Confirm::TwoPerson], g);
    let op = operator("olga");
    let e = r.svc.request_batch(&op, r.batch(&[("A", 60), ("B", 500), ("READONLY", 1), ("C", 1)])).await.unwrap_err();
    assert_eq!(e.refusal.code, Code::Range);
    assert!(e.refusal.message.contains("plant/pump#B"), "{}", e.refusal.message);
    let reasons: Vec<&Json> = e.items.iter().map(|i| &i["reason"]).collect();
    assert_eq!(reasons, [&Json::Null, &json!("write.range"), &json!("write.no_grant"), &json!("write.bad_request")]);
    assert_eq!(r.sends(), 0, "not even the good one");
    assert_eq!(r.svc.list(None).len(), 0);
    assert_eq!(r.actions(), ["write.refused"; 3]);
    // that was one refusal of the two that suspend somebody
    assert!(r.svc.request_batch(&op, r.batch(&[("A", 60), ("B", 60)])).await.is_ok());

    for (what, items) in [("none", vec![]), ("twice", vec![("A", 1), ("A", 2)]), ("too many", vec![("A", 1); 51])] {
        let r = batch_rig("batch-shape", [Confirm::None; 3], cfg());
        let e = r.svc.request_batch(&op, r.batch(&items)).await.unwrap_err();
        assert_eq!((e.refusal.code, r.sends()), (Code::BadRequest, 0), "{what}");
    }
}

#[tokio::test]
async fn a_layer_that_is_off_refuses_a_batch_once() {
    let op = operator("olga");
    let r = batch_rig("batch-off", [Confirm::None; 3], WritesCfg { enabled: false, ..cfg() });
    let e = r.svc.request_batch(&op, r.batch(&ABC)).await.unwrap_err();
    assert_eq!((e.refusal.code, r.actions()), (Code::NodeDisabled, vec!["write.refused".to_string()]));
    let r = batch_rig("batch-kill", [Confirm::None; 3], cfg());
    r.svc.kill(&op, "test").unwrap();
    assert_eq!(r.svc.request_batch(&op, r.batch(&ABC)).await.unwrap_err().refusal.code, Code::Killswitch);
    let viewer = Principal { role: role("viewer"), ..op };
    assert_eq!(r.svc.request_batch(&viewer, r.batch(&ABC)).await.unwrap_err().refusal.code, Code::Role);
    assert_eq!(r.sends(), 0);
}

#[tokio::test]
async fn a_batch_that_would_run_into_a_limit_does_not_begin() {
    for (which, expect) in [("device", Code::RateDevice), ("principal", Code::RatePrincipal), ("node", Code::RateNode)]
    {
        let mut limits = cfg().limits;
        match which {
            "device" => limits.per_device_per_min = 2,
            "principal" => limits.per_principal_per_min = 2,
            _ => limits.per_node_per_min = 2,
        }
        let r = batch_rig("batch-rate", [Confirm::None; 3], WritesCfg { limits, ..cfg() });
        let op = operator("olga");
        assert_eq!(r.svc.request_batch(&op, r.batch(&ABC)).await.unwrap_err().refusal.code, expect);
        assert_eq!(r.sends(), 0, "{which}");
        let done = r.svc.request_batch(&op, r.batch(&ABC[..2])).await.unwrap();
        assert_eq!(done["state"], "written", "{which}: two fit");
    }
}

#[tokio::test]
async fn a_batch_stops_at_the_first_value_that_is_not_written_for_certain() {
    let rejected = WriteOutcome::Rejected { wire: "exception 2".into() };
    let unknown = WriteOutcome::Unknown { reason: "no reply".into() };
    for (outcome, state) in [(rejected, "failed"), (unknown, "unknown")] {
        let r = batch_rig("batch-stop", [Confirm::None; 3], cfg());
        *r.host.outcome.lock().unwrap() = outcome;
        let done = r.svc.request_batch(&operator("olga"), r.batch(&ABC)).await.unwrap();
        assert_eq!((done["state"].as_str().unwrap(), done["written"].clone()), ("stopped", json!(0)));
        assert_eq!(states(&done), [state, "cancelled", "cancelled"]);
        assert_eq!(done["items"][2]["result"]["note"], BATCH_STOPPED);
        assert_eq!(r.sends(), 1, "{state}: nothing goes out after it, and it is not retried");
        let cancelled = r.actions().iter().filter(|a| *a == "write.cancelled").count();
        assert_eq!(cancelled, 2, "{state}");
    }
    // the PLC keeps another value than the first one that was sent
    let r = batch_rig("batch-mismatch", [Confirm::None; 3], cfg());
    *r.host.read_back_override.lock().unwrap() = Some(Value::Int(7));
    let done = r.svc.request_batch(&operator("olga"), r.batch(&ABC)).await.unwrap();
    assert_eq!(states(&done), ["read_back_mismatch", "cancelled", "cancelled"]);
}

#[tokio::test]
async fn what_changes_while_a_batch_is_written_stops_the_rest_of_it() {
    // the first value is on its way when the switch is thrown, or the configuration changes: it finishes, and is the last
    for reload in [false, true] {
        let r = batch_rig("batch-during", [Confirm::None; 3], cfg());
        let (slow, svc) = r.slowly(Held::OnTheWire);
        let (batch, s) = (r.batch(&ABC), svc.clone());
        let going = tokio::spawn(async move { s.request_batch(&operator("olga"), batch).await });
        slow.entered.notified().await;
        *slow.held.lock().unwrap() = None;
        if reload {
            *r.host.revision.lock().unwrap() = "rev2".into();
        } else {
            svc.kill(&operator("omar"), "test").unwrap();
        }
        slow.release.notify_one();
        let done = going.await.unwrap().unwrap();
        assert_eq!(
            (done["state"].as_str().unwrap(), states(&done)),
            ("stopped", vec!["written", "refused", "cancelled"])
        );
        let reason = if reload { "write.state" } else { "write.killswitch" };
        assert_eq!(done["items"][1]["result"]["reason"], reason);
        assert_eq!(r.written(), abc()[..1]);
    }
}

#[tokio::test]
async fn a_batch_that_waits_is_cancelled_or_expires_as_a_whole() {
    let op = operator("olga");
    let values = [json!(1), json!(2), json!(3)];
    for (what, state) in [("cancel", "cancelled"), ("kill", "cancelled"), ("account", "cancelled"), ("time", "expired")]
    {
        let r = batch_rig("batch-gone", [Confirm::Single; 3], cfg());
        let p = r.svc.request_batch(&op, r.batch(&ABC)).await.unwrap();
        let (id, token) = (p["batch_id"].as_str().unwrap(), p["token"].as_str().unwrap());
        match what {
            "cancel" => {
                let one = p["items"][1]["request_id"].as_str().unwrap();
                assert_eq!(code(r.svc.cancel(&operator("omar"), one)), Code::NotRequester);
                r.svc.cancel(&op, one).unwrap();
            }
            "kill" => assert_eq!(r.svc.kill(&op, "test").unwrap()["cancelled"], json!(3)),
            "account" => assert_eq!(r.svc.cancel_of("olga", ACCOUNT_CHANGED), 3),
            _ => r.advance(61),
        }
        let expect = if state == "expired" { Code::Expired } else { Code::State };
        assert_eq!(code(r.svc.confirm_batch(&op, id, token, &values).await), expect, "{what}");
        let list = r.svc.list(None);
        assert!(list.len() == 3 && list.iter().all(|i| i["state"] == state && i["batch_id"] == json!(id)), "{what}");
        assert_eq!(r.sends(), 0, "{what}");
    }
}

#[tokio::test]
async fn a_batch_whose_audit_lines_cannot_be_written_is_not_accepted() {
    let r = batch_rig("batch-audit", [Confirm::None; 3], cfg());
    let mut batch = r.batch(&ABC);
    std::fs::create_dir_all(r.dir.join("audit.jsonl")).unwrap();
    let e = r.svc.request_batch(&operator("olga"), batch.clone()).await.unwrap_err();
    assert_eq!((e.refusal.code, r.sends()), (Code::AuditUnavailable, 0));
    // its key is free again
    std::fs::remove_dir_all(r.dir.join("audit.jsonl")).unwrap();
    batch.client_time = *r.clock.lock().unwrap();
    assert_eq!(r.svc.request_batch(&operator("olga"), batch).await.unwrap()["state"], "written");
}

/// Somebody with a role of the node's own, which may do this.
fn own_role(who: &str, role: &str, may: &[Permission]) -> Principal {
    Principal { role: Role::new(role, Permissions::of(may)).unwrap(), ..operator(who) }
}

#[tokio::test]
async fn a_write_takes_the_permission_and_the_grant_of_the_tag() {
    let grant = |r: &Rig, role: &str| {
        r.host.device.lock().unwrap().tags[0].write.as_mut().unwrap().roles = vec![role.into()];
    };
    let r = rig("own-role", Confirm::None);
    let fitter = own_role("fred", "fitter", &[Permission::Read, Permission::WritePlc]);
    // the permission alone, while the grant of the tag names other roles
    assert_eq!(code(r.svc.request(&fitter, r.req("SETPOINT", json!(70))).await), Code::Role);
    // the grant alone, for a role that lost the permission
    grant(&r, "fitter");
    let without = own_role("fred", "fitter", &[Permission::Read, Permission::EditProject, Permission::GrantWrites]);
    assert_eq!(code(r.svc.request(&without, r.req("SETPOINT", json!(70))).await), Code::Role);
    assert_eq!(r.sends(), 0);
    // both
    assert_eq!(r.svc.request(&fitter, r.req("SETPOINT", json!(70))).await.unwrap()["state"], "written");
    assert_eq!(r.sends(), 1);

    // and so for the second person
    let r = rig("own-role-two", Confirm::TwoPerson);
    grant(&r, "fitter");
    let p = r.svc.request(&fitter, r.req("SETPOINT", json!(70))).await.unwrap();
    let id = p["request_id"].as_str().unwrap();
    let another = Principal { name: "gina".into(), ..fitter };
    assert_eq!(code(r.svc.approve(&another, id).await), Code::Role, "who may write may not approve for that");
    assert_eq!(r.sends(), 0);
    let lead = own_role("lena", "fitter", &[Permission::Read, Permission::ApproveWrites]);
    assert_eq!(r.svc.approve(&lead, id).await.unwrap()["state"], "written");
    assert_eq!(r.sends(), 1);
}

#[tokio::test]
async fn only_who_may_switch_writes_on_takes_the_kill_switch_away() {
    let r = rig("resume", Confirm::None);
    let op = operator("olga");
    let chief = own_role("carl", "chief", &[Permission::Read, Permission::SwitchWrites]);
    assert!(!r.svc.resume(&chief).unwrap(), "it was not on");
    r.svc.kill(&op, "test").unwrap();
    for who in [&op, &own_role("eve", "editor", &[Permission::Read, Permission::GrantWrites, Permission::Maintain])] {
        assert_eq!(code(r.svc.resume(who)), Code::Role, "{}", who.name);
        assert_eq!(code(r.svc.request(&op, r.req("SETPOINT", json!(70))).await), Code::Killswitch);
    }
    assert!(r.svc.resume(&chief).unwrap());
    assert_eq!(r.actions().last().unwrap(), "write.killswitch_off");
    assert_eq!(r.svc.request(&op, r.req("SETPOINT", json!(70))).await.unwrap()["state"], "written");
    assert_eq!(r.sends(), 1);
    // an admin too
    r.svc.kill(&op, "test").unwrap();
    assert!(r.svc.resume(&admin("ada")).unwrap());
}

/// Somebody with access to some stations; the device of the rig is at the station `station` of the test.
fn at_stations(who: &str, stations: Json) -> Principal {
    Principal { role: Role::at(Stations::from_json(&stations).unwrap()), ..operator(who) }
}

#[tokio::test]
async fn access_to_a_station_writes_there_as_an_operator_and_nowhere_else() {
    let r = rig("station", Confirm::None);
    let station = station_of(&r.host.device.lock().unwrap().id).to_string();
    let ask = async |who: &Principal| code(r.svc.request(who, r.req("SETPOINT", json!(70))).await);
    // who has no access there does not learn that there is such a device
    let elsewhere = at_stations("eva", json!({"Elsewhere": ["write"]}));
    assert_eq!(ask(&elsewhere).await, Code::UnknownDevice);
    assert_eq!(r.svc.writable_tags(&elsewhere).len(), 0);
    // to read or to edit there is not to write there, though it may be somewhere else
    for rights in ["read", "edit"] {
        let who = at_stations(rights, json!({station.as_str(): [rights], "Elsewhere": ["write"]}));
        assert_eq!(ask(&who).await, Code::Role, "{rights}");
        assert_eq!(r.svc.writable_tags(&who)[0]["can_write"], false);
    }
    assert_eq!(r.sends(), 0);
    let writer = at_stations("will", json!({station.as_str(): ["write"]}));
    assert_eq!(r.svc.writable_tags(&writer)[0]["can_write"], true);
    let done = r.svc.request(&writer, r.req("SETPOINT", json!(70))).await.unwrap();
    assert_eq!((&done["state"], r.sends()), (&json!("written"), 1));
    // the requests are heard of only there
    let id = done["request_id"].as_str().unwrap();
    assert!(r.svc.get_for(&writer, id).is_some() && r.svc.get_for(&elsewhere, id).is_none());
    assert!(!r.svc.list_for(&writer, None).is_empty() && r.svc.list_for(&elsewhere, None).is_empty());
    // a tag that only admins write is not theirs
    r.host.device.lock().unwrap().tags[0].write.as_mut().unwrap().roles = vec!["admin".into()];
    assert_eq!(ask(&writer).await, Code::Role);
    assert_eq!(r.sends(), 1);
}

#[tokio::test]
async fn the_second_person_needs_the_station_too() {
    let r = rig("station-two", Confirm::TwoPerson);
    let station = station_of(&r.host.device.lock().unwrap().id).to_string();
    let p = r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
    let id = p["request_id"].as_str().unwrap();
    let elsewhere = at_stations("eva", json!({"Elsewhere": ["write"]}));
    assert_eq!(code(r.svc.approve(&elsewhere, id).await), Code::State, "there is no such request for them");
    let reader = at_stations("rita", json!({station.as_str(): ["read"], "Elsewhere": ["write"]}));
    assert_eq!(code(r.svc.approve(&reader, id).await), Code::Role);
    assert_eq!(r.sends(), 0);
    let writer = at_stations("will", json!({station.as_str(): ["write"]}));
    assert_eq!(r.svc.approve(&writer, id).await.unwrap()["state"], "written");
    assert_eq!(r.sends(), 1);
}

/// D-780: a tag that reads as a whole number takes a whole number, writes the raw value the scale gives for it, and only
/// that number read back confirms it (one raw step is 10 here, which the half step of D-280 would have let through).
#[tokio::test]
async fn a_write_to_a_tag_with_a_whole_number_scale_is_exact_or_refused() {
    let r = rig("scale-dtype", Confirm::None);
    r.host.device.lock().unwrap().tags[0].scale =
        Some(Box::new(Scale { raw_hi: 10.0, eng_hi: 100.0, dtype: Some(DType::Int8), ..Default::default() }));
    let op = operator("olga");
    assert_eq!(code(r.svc.request(&op, r.req("SETPOINT", json!(70.5))).await), Code::Type);
    assert_eq!(r.sends(), 0, "nothing rounded on the way to the device");

    *r.host.read_back_override.lock().unwrap() = Some(Value::Int(71));
    let done = r.svc.request(&op, r.req("SETPOINT", json!(70))).await.unwrap();
    assert_eq!(done["state"], "read_back_mismatch");
    assert_eq!(r.host.frames.lock().unwrap()[0], ("SETPOINT".to_string(), Value::Int(7)));

    r.advance(30);
    r.host.set("SETPOINT", Value::Int(50));
    *r.host.read_back_override.lock().unwrap() = Some(Value::Int(80));
    let done = r.svc.request(&op, r.req("SETPOINT", json!(75))).await.unwrap();
    assert_eq!(done["state"], "written", "75 is raw 8 (7.5, rounded), which reads 80: {done}");
    assert_eq!(done["preview"]["effective"], json!(80.0), "{done}");
}

// ------------------------------------------------------------------------------------------------ the OPC UA server

/// A client of the OPC UA server as the pipeline sees it.
#[derive(Debug, Default)]
struct Scada {
    /// It stops waiting after it has been asked this many times whether it still does.
    leaves_after: Mutex<Option<usize>>,
}

impl Caller for Scada {
    fn stands(&self) -> Result<(), Refusal> {
        let mut left = self.leaves_after.lock().unwrap();
        match left.as_mut() {
            Some(0) => Err(Refusal::new(Code::Cancelled, "the client does not wait any more")),
            Some(n) => {
                *n -= 1;
                Ok(())
            }
            None => Ok(()),
        }
    }
    fn identity(&self) -> Map<String, Json> {
        json!({"session": "s1", "certificate": "ab12"}).as_object().unwrap().clone()
    }
}

fn scada(name: &str) -> (Principal, Arc<Scada>) {
    let caller = Arc::new(Scada::default());
    (Principal { person: 0, client: "SCADA".into(), via: Via::OpcUa(caller.clone()), ..operator(name) }, caller)
}

fn both() -> WritesCfg {
    WritesCfg { interfaces: vec!["rest".into(), "opcua_server".into()], ..cfg() }
}

/// A node that takes writes from both, and a tag that lets both.
fn scada_rig(name: &str, confirm: Confirm) -> Rig {
    let r = rig_with(name, confirm, both(), true);
    grant_of(&r, |g| g.interfaces = vec!["rest".into(), "opcua_server".into()]);
    r
}

fn grant_of(r: &Rig, change: impl FnOnce(&mut TagWrite)) {
    change(r.host.device.lock().unwrap().tags[0].write.as_mut().unwrap());
}

fn lines(r: &Rig, action: &str) -> Vec<Json> {
    r.audit.tail(1000, 0, &AuditFilter { action: Some(action.into()), ..Default::default() }).to_vec()
}

#[tokio::test]
async fn a_write_of_scada_goes_out_at_once_and_its_lines_say_who_it_was() {
    for confirm in [Confirm::None, Confirm::Single] {
        let r = scada_rig("ua-written", confirm);
        let (who, _) = scada("hmi");
        let state = r.svc.write_at_once(&who, DEV, "SETPOINT", &json!(70)).await.unwrap();
        assert_eq!(state, State::Written);
        assert_eq!(*r.host.frames.lock().unwrap(), [("SETPOINT".to_string(), Value::Int(70))]);
        for action in ["write.sending", "write.done"] {
            let found = lines(&r, action);
            assert_eq!(found.len(), 1, "{action}");
            let (line, detail) = (&found[0], &found[0]["detail"]);
            assert_eq!((&line["who"], &line["via"]), (&json!("hmi"), &json!("opcua_server")), "{line}");
            assert_eq!(detail["interface"], "opcua_server", "{line}");
            assert_eq!(detail["caller"], json!({"session": "s1", "certificate": "ab12"}), "{line}");
            assert_eq!((&detail["client"], &detail["confirm"]), (&json!("SCADA"), &json!("none")), "{line}");
            assert!(detail.get("idempotency_key").is_none(), "{line}");
        }
        // the same value once more is another write: its secure channel is what stops a replay
        r.svc.write_at_once(&who, DEV, "SETPOINT", &json!(70)).await.unwrap();
        assert_eq!(r.sends(), 2);
        let listed = json!(r.svc.list(None));
        assert_eq!(listed[0]["interface"], "opcua_server", "{listed}");
    }
}

#[tokio::test]
async fn every_layer_alone_stops_a_write_of_scada_with_zero_frames() {
    type Off = fn(&Rig, &mut Principal, &Scada);
    let layers: [(&str, Code, Off); 13] = [
        ("master", Code::NodeDisabled, |r, _, _| r.svc.reconfigure(WritesCfg { enabled: false, ..both() })),
        ("node-interface", Code::Interface, |r, _, _| r.svc.reconfigure(cfg())),
        ("grant-interface", Code::Interface, |r, _, _| grant_of(r, |g| g.interfaces = vec!["rest".into()])),
        ("two-people", Code::Interface, |r, _, _| grant_of(r, |g| g.confirm = Confirm::TwoPerson)),
        ("device", Code::DeviceDisabled, |r, _, _| {
            r.host.device.lock().unwrap().writes.as_mut().unwrap().enabled = false;
        }),
        ("grant", Code::NoGrant, |r, _, _| r.host.device.lock().unwrap().tags[0].write = None),
        ("role", Code::Role, |_, who, _| who.role = role("viewer")),
        ("standby", Code::Standby, |r, _, _| *r.host.active.lock().unwrap() = false),
        ("kill-switch", Code::Killswitch, |r, _, _| std::fs::write(r.dir.join("writes.disabled"), "").unwrap()),
        ("range", Code::Range, |r, _, _| grant_of(r, |g| g.max = Some(60.0))),
        ("interlock", Code::Interlock, |r, _, _| r.host.set("REMOTE", Value::Bool(false))),
        ("maintenance", Code::MaintenanceClosed, |r, _, _| grant_of(r, |g| g.maintenance_only = true)),
        ("client", Code::Cancelled, |_, _, caller| *caller.leaves_after.lock().unwrap() = Some(0)),
    ];
    for (layer, reason, off) in layers {
        let r = scada_rig(&format!("ua-{layer}"), Confirm::Single);
        let (mut who, caller) = scada("hmi");
        off(&r, &mut who, &caller);
        let refusal = r.svc.write_at_once(&who, DEV, "SETPOINT", &json!(70)).await.unwrap_err();
        assert_eq!(refusal.code, reason, "{layer}: {refusal}");
        assert_eq!(r.sends(), 0, "{layer}");
        assert_eq!(lines(&r, "write.refused").len(), 1, "{layer}");
        assert_eq!(lines(&r, "write.sending").len(), 0, "{layer}");
    }
}

#[tokio::test]
async fn a_client_that_leaves_before_the_frame_goes_out_has_written_nothing() {
    // asked first of all, before the line that says it is sent, and once more with the wire in hand
    for (asked, lines_of_request, lines_of_sending) in [(0, 0, 0), (1, 1, 0), (2, 1, 1)] {
        let r = scada_rig(&format!("ua-left-{asked}"), Confirm::None);
        let (who, caller) = scada("hmi");
        *caller.leaves_after.lock().unwrap() = Some(asked);
        assert_eq!(code(r.svc.write_at_once(&who, DEV, "SETPOINT", &json!(70)).await), Code::Cancelled);
        assert_eq!(r.sends(), 0);
        assert_eq!(lines(&r, "write.request").len(), lines_of_request);
        assert_eq!(lines(&r, "write.sending").len(), lines_of_sending);
    }
}

/// The values of a long request to a slow device are late one after the other, and the client has done nothing wrong.
#[tokio::test]
async fn a_client_whose_writes_are_late_is_not_suspended() {
    let r = scada_rig("ua-late", Confirm::None);
    r.svc.reconfigure(WritesCfg {
        limits: WriteLimits { refusals_before_suspension: 3, ..WriteLimits::default() },
        ..both()
    });
    let (who, caller) = scada("hmi");
    for asked in [0, 1, 2, 0, 1, 2] {
        *caller.leaves_after.lock().unwrap() = Some(asked);
        assert_eq!(code(r.svc.write_at_once(&who, DEV, "SETPOINT", &json!(70)).await), Code::Cancelled);
    }
    *caller.leaves_after.lock().unwrap() = None;
    r.svc.write_at_once(&who, DEV, "SETPOINT", &json!(70)).await.unwrap();
    assert_eq!(r.sends(), 1);
}

#[tokio::test]
async fn a_grant_for_scada_alone_does_not_let_the_api_write() {
    let r = scada_rig("ua-only", Confirm::None);
    grant_of(&r, |g| g.interfaces = vec!["opcua_server".into()]);
    assert_eq!(code(r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await), Code::Interface);
    assert_eq!(r.sends(), 0);
    // and the API cannot use the way of SCADA, which asks for no key
    assert_eq!(code(r.svc.write_at_once(&operator("olga"), DEV, "SETPOINT", &json!(70)).await), Code::BadRequest);
    r.svc.write_at_once(&scada("hmi").0, DEV, "SETPOINT", &json!(70)).await.unwrap();
}

#[tokio::test]
async fn a_scada_client_that_is_refused_again_and_again_is_suspended_and_does_not_fill_the_log() {
    let r = scada_rig("ua-suspended", Confirm::None);
    r.svc.reconfigure(WritesCfg {
        limits: WriteLimits { refusals_before_suspension: 3, ..WriteLimits::default() },
        ..both()
    });
    let (who, _) = scada("olga");
    for _ in 0..2 {
        assert_eq!(code(r.svc.write_at_once(&who, DEV, "SETPOINT", &json!(500)).await), Code::Range);
    }
    // what its own server refuses counts as well
    let no_value = r.svc.turn_away(&who, DEV, "SETPOINT", Refusal::new(Code::Type, "no value for the tag"));
    assert_eq!(no_value.code, Code::Type);
    for _ in 0..120 {
        assert_eq!(code(r.svc.write_at_once(&who, DEV, "SETPOINT", &json!(70)).await), Code::Suspended);
    }
    let still = r.svc.turn_away(&who, DEV, "SETPOINT", Refusal::new(Code::Type, "no value for the tag"));
    assert_eq!(still.code, Code::Suspended);
    let of = |reason: &str| {
        lines(&r, "write.refused")
            .into_iter()
            .filter(|l| l["detail"]["reason"] == json!(format!("write.{reason}")))
            .count()
    };
    assert_eq!((of("range"), of("type"), of("suspended")), (2, 1, 3), "the 1st, the 10th and the 100th");
    assert_eq!(r.sends(), 0);
    // an account of the same name is somebody else
    r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.unwrap();
    assert_eq!(r.sends(), 1);
}

#[tokio::test]
async fn a_scada_client_can_do_no_more_than_the_limits_allow() {
    let r = scada_rig("ua-rate", Confirm::None);
    let (who, _) = scada("hmi");
    grant_of(&r, |g| g.max_per_minute = 2);
    for value in [60, 70] {
        r.svc.write_at_once(&who, DEV, "SETPOINT", &json!(value)).await.unwrap();
    }
    assert_eq!(code(r.svc.write_at_once(&who, DEV, "SETPOINT", &json!(80)).await), Code::RateTag);
    assert_eq!(r.sends(), 2);
}
