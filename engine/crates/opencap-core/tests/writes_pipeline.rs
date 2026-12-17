//! The write pipeline against a fake host: every layer alone stops a write with the right reason and **zero**
//! frames, all of them on let exactly one through, the confirmation and two-person state machine, the kill switch,
//! maintenance windows, rate limits, replay, and the audit trail. A fake writer only (RFC 0002 §12): nothing here
//! can reach a device. Build with `--features writes`.
#![cfg(feature = "writes")]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use opencap_core::config::audit::{AuditFilter, AuditLog};
use opencap_core::config::grants::{Confirm, DeviceWrites, TagWrite, WriteLimits, WritesCfg};
use opencap_core::config::{DType, Device, Tag};
use opencap_core::value::{Clock, Quality, TagValue, Value};
use opencap_core::writes::service::{NewRequest, Principal, WriteService};
use opencap_core::writes::{Code, WriteFrame, WriteHost, WriteOutcome};
use serde_json::{json, Map, Value as Json};

const DEV: &str = "plant/pump";

/// A tag's stored value, quality and age in ms.
type Stored = (Option<Value>, Quality, i64);

struct Fake {
    device: Mutex<Device>,
    /// tag -> (value, quality, age in ms)
    values: Mutex<HashMap<String, Stored>>,
    clock: Arc<Mutex<DateTime<Utc>>>,
    sends: AtomicUsize,
    frames: Mutex<Vec<(String, Value)>>,
    outcome: Mutex<WriteOutcome>,
    /// What a read-back returns instead of the written value.
    read_back_override: Mutex<Option<Value>>,
    active: Mutex<bool>,
    identity: Mutex<Option<Map<String, Json>>>,
    revision: Mutex<String>,
}

impl Fake {
    fn now(&self) -> DateTime<Utc> {
        *self.clock.lock().unwrap()
    }
    fn tv(&self, name: &str) -> Option<TagValue> {
        let (v, q, age) = self.values.lock().unwrap().get(name).cloned()?;
        Some(TagValue::new(v, q, Some(self.now() - Duration::milliseconds(age))))
    }
    fn set(&self, name: &str, v: Value) {
        self.values.lock().unwrap().insert(name.into(), (Some(v), Quality::Good, 0));
    }
}

#[async_trait]
impl WriteHost for Fake {
    fn device(&self, id: &str) -> Option<Device> {
        (id == DEV).then(|| self.device.lock().unwrap().clone())
    }
    fn tag_value(&self, device: &str, tag: &str) -> Option<TagValue> {
        (device == DEV).then(|| self.tv(tag)).flatten()
    }
    fn is_active(&self) -> bool {
        *self.active.lock().unwrap()
    }
    fn config_revision(&self) -> String {
        self.revision.lock().unwrap().clone()
    }
    async fn identity(&self, _device: &str) -> Option<Map<String, Json>> {
        self.identity.lock().unwrap().clone()
    }
    async fn send(&self, _device: &str, frame: &WriteFrame) -> WriteOutcome {
        self.sends.fetch_add(1, Ordering::SeqCst);
        self.frames.lock().unwrap().push((frame.tag().to_string(), frame.raw().clone()));
        let out = self.outcome.lock().unwrap().clone();
        if matches!(out, WriteOutcome::Written { .. }) {
            self.set(frame.tag(), frame.raw().clone());
        }
        out
    }
    async fn read_back(&self, _device: &str, tag: &str) -> Option<TagValue> {
        if let Some(v) = self.read_back_override.lock().unwrap().clone() {
            return Some(TagValue::new(Some(v), Quality::Good, Some(self.now())));
        }
        self.tv(tag)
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
    clock: Arc<Mutex<DateTime<Utc>>>,
    n: AtomicUsize,
}

fn operator(name: &str) -> Principal {
    Principal { name: name.into(), role: "operator".into(), client: "192.0.2.50".into() }
}
fn admin(name: &str) -> Principal {
    Principal { name: name.into(), role: "admin".into(), client: "192.0.2.51".into() }
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opencap-wp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn rig_with(name: &str, confirm: Confirm, node: WritesCfg, with_audit: bool) -> Rig {
    let dir = dir(name);
    let clock = Arc::new(Mutex::new(Utc::now()));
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
    });
    host.set("SETPOINT", Value::Int(50));
    host.set("REMOTE", Value::Bool(true));
    host.set("FAULT", Value::Bool(false));
    let audit = Arc::new(AuditLog::new(with_audit.then(|| dir.join("audit.jsonl"))));
    let c2 = clock.clone();
    let clk: Clock = Arc::new(move || *c2.lock().unwrap());
    let svc = WriteService::new(host.clone(), audit.clone(), node, dir.join("writes.disabled"), Some(clk));
    Rig { svc, host, dir, audit, clock, n: AtomicUsize::new(0) }
}

fn rig(name: &str, confirm: Confirm) -> Rig {
    rig_with(name, confirm, cfg(), true)
}

impl Rig {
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
        *c += Duration::seconds(secs);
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

fn code<T: std::fmt::Debug>(r: Result<T, opencap_core::writes::Refusal>) -> Code {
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
    assert_eq!(code(r.svc.approve(&Principal { role: "admin".into(), ..op.clone() }, &id).await), Code::SamePrincipal);
    assert_eq!(
        code(r.svc.approve(&Principal { name: "v".into(), role: "viewer".into(), client: "-".into() }, &id).await),
        Code::Role
    );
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
    old.client_time -= Duration::seconds(61);
    assert_eq!(code(r.svc.request(&op, old).await), Code::Replay);
    let mut future = r.req("SETPOINT", json!(71));
    future.client_time += Duration::seconds(61);
    assert_eq!(code(r.svc.request(&op, future).await), Code::Replay);
    let mut blank = r.req("SETPOINT", json!(71));
    blank.idempotency_key = " ".into();
    assert_eq!(code(r.svc.request(&op, blank).await), Code::BadRequest);
    assert_eq!(r.sends(), 1);
    // a restart: a new service on the same audit file still knows the key
    let c2 = r.clock.clone();
    let clk: Clock = Arc::new(move || *c2.lock().unwrap());
    let audit2 = Arc::new(AuditLog::new(Some(r.dir.join("audit.jsonl"))));
    let svc2 = WriteService::new(r.host.clone(), audit2, cfg(), r.dir.join("writes.disabled"), Some(clk));
    assert_eq!(code(svc2.request(&op, first).await), Code::Replay);
    assert_eq!(r.sends(), 1);
}

#[tokio::test]
async fn outcomes_unknown_rejected_not_sent_and_never_retried() {
    for (outcome, state, expect_err) in [
        (WriteOutcome::Unknown { reason: "no answer".into() }, "unknown", None),
        (WriteOutcome::Rejected { wire: "exception 02".into() }, "failed", Some(Code::DeviceRejected)),
        (WriteOutcome::NotSent { reason: "not connected".into() }, "refused", Some(Code::NotSent)),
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
        assert_eq!(r.svc.get(&id).unwrap()["state"], state);
        let lines = r.audit.tail(10, 0, &AuditFilter::default());
        assert_eq!(lines[0]["action"], "write.done");
        assert_eq!(lines[0]["detail"]["outcome"], state);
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
    let r2 = WriteService::new(r.host.clone(), r.audit.clone(), cfg(), r.dir.join("writes.disabled"), None);
    assert_eq!(code(r2.request(&operator("olga"), r.req("SETPOINT", json!(71))).await), Code::Killswitch);
    r.svc.reconfigure(cfg());
    assert_eq!(code(r.svc.request(&operator("olga"), r.req("SETPOINT", json!(72))).await), Code::Killswitch);
    // only deleting the file on the node turns it back on
    std::fs::remove_file(r.dir.join("writes.disabled")).unwrap();
    assert!(r.svc.request(&operator("olga"), r.req("SETPOINT", json!(70))).await.is_ok());
}

#[tokio::test]
async fn a_write_in_flight_when_the_switch_is_thrown_finishes_and_the_next_is_refused() {
    struct Slow {
        inner: Arc<Fake>,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    #[async_trait]
    impl WriteHost for Slow {
        fn device(&self, id: &str) -> Option<Device> {
            self.inner.device(id)
        }
        fn tag_value(&self, d: &str, t: &str) -> Option<TagValue> {
            self.inner.tag_value(d, t)
        }
        fn config_revision(&self) -> String {
            self.inner.config_revision()
        }
        async fn identity(&self, d: &str) -> Option<Map<String, Json>> {
            self.inner.identity(d).await
        }
        async fn send(&self, d: &str, f: &WriteFrame) -> WriteOutcome {
            self.entered.notify_one();
            self.release.notified().await;
            self.inner.send(d, f).await
        }
        async fn read_back(&self, d: &str, t: &str) -> Option<TagValue> {
            self.inner.read_back(d, t).await
        }
    }
    let r = rig("inflight", Confirm::None);
    let slow = Arc::new(Slow { inner: r.host.clone(), entered: Default::default(), release: Default::default() });
    let c2 = r.clock.clone();
    let clk: Clock = Arc::new(move || *c2.lock().unwrap());
    let svc = WriteService::new(slow.clone(), r.audit.clone(), cfg(), r.dir.join("writes.disabled"), Some(clk));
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
    let svc = WriteService::new(r.host.clone(), broken, cfg(), r.dir.join("writes.disabled"), Some(clk));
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
    let svc = WriteService::new(r.host.clone(), broken, cfg(), r.dir.join("writes.disabled"), Some(clk));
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
    let svc = WriteService::new(r.host.clone(), r.audit.clone(), cfg(), nowhere.clone(), Some(clk));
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
