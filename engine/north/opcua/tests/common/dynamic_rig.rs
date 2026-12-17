//! A server with dynamic tags (TAG-13, D-650) for the client tests: the engine's registry, a planner for Modbus-looking
//! addresses and a stand-in for the channel worker (it registers the slot of the dynamic tags and writes a value for each key,
//! as the worker does; the real one is tested in `opencap-core/tests/worker.rs`).
#![allow(dead_code)]

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use opencap_core::config::arrays::tag_dims;
use opencap_core::config::{DType, Device, DynamicTagsCfg, Tag};
use opencap_core::driver::{Block, BlockRef, Driver, DriverFactory, Plan, ReadResult};
use opencap_core::dynamic::{slot_name, DynamicTags};
use opencap_core::store::{TagLayout, TagStore};
use opencap_core::value::{now_utc, TagValue, Value};
use opencap_north_opcua::dynamic::Gate;

use super::{rig_with, Rig};

pub const PLC: &str = "SITE/PLC";

#[derive(Debug)]
struct OneBlock(Vec<String>);
impl Block for OneBlock {
    fn tags(&self) -> &[String] {
        &self.0
    }
    fn describe(&self) -> String {
        format!("fake {:?}", self.0)
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A planner for addresses of five or six digits, with an optional `[n]`: what a Modbus address looks like.
struct Planner;

fn plans(address: &str) -> bool {
    let digits = address.split('[').next().unwrap_or("");
    (5..=6).contains(&digits.len()) && digits.chars().all(|c| c.is_ascii_digit())
}

#[async_trait]
impl Driver for Planner {
    fn name(&self) -> &'static str {
        "fake"
    }
    fn plan(&self, tags: &[&Tag]) -> Plan {
        let mut plan = Plan::default();
        let mut ok = Vec::new();
        for t in tags {
            if plans(&t.address) {
                ok.push(t.name.clone());
            } else {
                plan.invalid.insert(t.name.clone(), format!("{:?} is not a fake address", t.address));
            }
        }
        if !ok.is_empty() {
            plan.blocks.push(Arc::new(OneBlock(ok)) as BlockRef);
        }
        plan
    }
    async fn read(&mut self, _block: &dyn Block) -> ReadResult {
        Ok(Default::default())
    }
}

pub fn factory() -> DriverFactory {
    Arc::new(|_d: &Device| Ok(Box::new(Planner) as Box<dyn Driver>))
}

pub fn dyn_device(name: &str, dynamic: Option<DynamicTagsCfg>) -> Device {
    let mut tags = vec![Tag::new("Raw", "30002", DType::Int16)];
    // a configured tag named like an address: the configured tag wins
    tags.push(Tag::new("40099", "30003", DType::Int16));
    let mut d = Device::new(&format!("SITE/{name}"), "SITE", name, "modbus_tcp", "192.0.2.1", 502, tags);
    d.dynamic_tags = dynamic;
    d.timeout_ms = 200;
    d.retries = 0;
    d
}

pub fn on(max: i64, idle_s: i64) -> Option<DynamicTagsCfg> {
    Some(DynamicTagsCfg { enabled: true, max, idle_s })
}

/// The value the stand-in worker gives a key: the number in the address plus `bump`; an array of its own length.
pub fn value_of(key: &str, address: &str, bump: i64) -> Value {
    let n: i64 =
        address.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0) % 1000 + bump;
    match tag_dims("modbus_tcp", &Tag::new(key, address, DType::Uint16)).unwrap_or(None) {
        Some(dims) => Value::List((0..dims[0] as i64).map(|i| Value::Int(n + i)).collect()),
        None => Value::Int(n),
    }
}

pub struct Ctx {
    pub rig: Rig,
    pub reg: Arc<DynamicTags>,
    pub bump: Arc<AtomicI64>,
    pub worker: tokio::task::JoinHandle<()>,
}

impl Ctx {
    pub async fn stop(self) {
        self.worker.abort();
        self.rig.stop().await;
    }
}

/// The stand-in for the channel worker of `device`: follows the registry's set, registers its slot, writes a value for each key
/// every 20 ms. `answer` false: it never writes (a device that does not answer).
pub fn spawn_worker(
    store: Arc<TagStore>,
    reg: Arc<DynamicTags>,
    device: &'static str,
    bump: Arc<AtomicI64>,
    answer: bool,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut seen = 0u64;
        let mut writer = None;
        loop {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let (version, specs) = reg.snapshot(device);
            if version != seen && version != 0 {
                writer =
                    Some(store.register_layout(TagLayout::new(slot_name(device), specs.iter().map(|s| s.key.clone()))));
                seen = version;
            }
            let Some(w) = &writer else { continue };
            if !answer {
                continue;
            }
            let b = bump.load(Ordering::SeqCst);
            let now = now_utc();
            let values: Vec<_> = specs
                .iter()
                .enumerate()
                .map(|(i, s)| (i as u32, TagValue::good(value_of(&s.key, &s.address, b), now)))
                .collect();
            w.update_indexed(values);
        }
    })
}

pub async fn ctx_with(
    plc: Option<DynamicTagsCfg>,
    anonymous_dynamic: bool,
    answer: bool,
    gate: Option<Gate>,
    edit: impl FnOnce(&mut opencap_core::config::OpcUaServerCfg),
) -> Ctx {
    let devices = vec![dyn_device("PLC", plc), dyn_device("OFF", None)];
    let reg = DynamicTags::new(factory());
    reg.configure(devices.iter().cloned().map(Arc::new));
    let (r2, g2) = (reg.clone(), gate);
    let rig = rig_with(
        devices,
        |c| {
            c.dynamic_tags_anonymous = anonymous_dynamic;
            edit(c);
        },
        &|n| match n {
            "OPC_U" => Some("operator".to_string()),
            "OPC_P" => Some("s3cret-pw".to_string()),
            _ => None,
        },
        None,
        move |n| {
            let n = n.with_dynamic_tags(r2);
            match g2 {
                Some(g) => n.with_dynamic_gate(g),
                None => n,
            }
        },
    )
    .await;
    let bump = Arc::new(AtomicI64::new(0));
    let worker = spawn_worker(rig.store.clone(), reg.clone(), PLC, bump.clone(), answer);
    Ctx { rig, reg, bump, worker }
}

pub async fn ctx(plc: Option<DynamicTagsCfg>) -> Ctx {
    ctx_with(plc, true, true, None, |_| {}).await
}
