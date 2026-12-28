//! SNMP manager driver (SNMP v1, v2c and v3) on the `snmp2` crate (MIT OR Apache-2.0, pure Rust; ADR-0018, D-360).
//! A tag is an object identifier, as numbers or a name from a small table (`1.3.6.1.2.1.1.3.0`, `ifInOctets.2`);
//! `next:` in front reads with GETNEXT.
//!
//! Read-only (ADR-0008): the only requests it can send are GET, GETNEXT and GETBULK. `conn.rs` is the one module that
//! touches the session, and `tests/read_only.rs` fails if a source file of this driver names the crate's SET.
//!
//! - GET: the OIDs of a device's tags go in requests of `max_per_request`; an agent that answers `tooBig` gets
//!   half as many from then on; SNMPv1's `noSuchName` is pinned on the one object it names and the rest is asked
//!   again; v2c and v3 `noSuchObject`/`noSuchInstance` are `bad_config` for that tag only.
//! - GETNEXT and GETBULK: a `next:` tag reads the first object after its OID; a browse (and `walk`) steps through the
//!   tree with GETBULK (v2c, v3) or GETNEXT (v1, or `use_bulk: false`).
//! - Secrets (community, v3 user and passwords) are read from environment variables when the driver connects; the
//!   project holds only the variables' names (`params.rs`).
//! - A request without an answer is `bad_comm` for its tags; an agent that refuses the v3 credentials is a failed
//!   connect.

pub mod address;
pub mod browse;
pub mod conn;
pub mod names;
pub mod params;
pub mod plan;
pub mod trap;
pub mod value;

use opentag_core::net;

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Map, Value as Json};
use tracing::{debug, info, warn};

use opentag_core::config::{DType, Device, Tag};
use opentag_core::decode::{tag_values, DecodeError};
use opentag_core::driver::{
    Block, BlockRef, BrowseRequest, BrowseResult, Driver, DriverError, Plan, ReadResult, SubscribeRequest, Subscribed,
};
use opentag_core::push::PushSink;
use opentag_core::secrets;
use opentag_core::sync::lock;
use opentag_core::value::{now_utc, Quality, TagValue};

pub use address::{parse_snmp_address, AddressError, Reason, SnmpAddress};
pub use params::{SnmpParams, Version};
pub use plan::{plan_requests, OidRead, Request};
pub use value::{decode, to_tag_value, Raw};

use conn::{Conn, ConnError, Credentials, Op, Reply};

/// How long to wait before the notification listener is opened again after it could not be (port in use, no privilege).
const LISTENER_RETRY: Duration = Duration::from_secs(30);

/// SNMP's default agent port.
pub const DEFAULT_PORT: u16 = 161;

/// What the agent told us, shared by the instance that plans and the one that reads.
#[derive(Debug, Default)]
pub struct Shared {
    /// The most OIDs the agent has taken in one GET; 0 until it said `tooBig`.
    limit: AtomicUsize,
    /// What the device's notifications left behind (D-500); empty for a device that receives none.
    notices: Arc<trap::DeviceState>,
}

static SHARED: LazyLock<Mutex<HashMap<String, Arc<Shared>>>> = LazyLock::new(Default::default);

fn shared_for(device_id: &str) -> Arc<Shared> {
    lock(&SHARED).entry(device_id.to_string()).or_default().clone()
}

/// The value of a secret by the name of its variable; replaced in tests.
pub type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

#[derive(Debug)]
pub struct SnmpBlock {
    pub request: Request,
    tags: Vec<String>,
    shared: Arc<Shared>,
    max_per_request: usize,
}

impl Block for SnmpBlock {
    fn tags(&self) -> &[String] {
        &self.tags
    }

    fn describe(&self) -> String {
        self.request.describe()
    }

    fn wire_requests(&self) -> usize {
        match &self.request {
            Request::Get(reads) => {
                let limit = match self.shared.limit.load(Ordering::Relaxed) {
                    0 => self.max_per_request,
                    l => l.min(self.max_per_request),
                };
                reads.len().div_ceil(limit.max(1))
            }
            Request::Next(_) => 1,
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The tags that read the notification listener itself (`trap.count`, `trap.last_oid`): delivered by the push path, never
/// read from the agent (D-500).
#[derive(Debug)]
pub struct NoticeBlock {
    tags: Vec<String>,
    kinds: Vec<(String, DType, trap::Special)>,
}

impl Block for NoticeBlock {
    fn tags(&self) -> &[String] {
        &self.tags
    }

    fn describe(&self) -> String {
        "notification listener".to_string()
    }

    fn wire_requests(&self) -> usize {
        0
    }

    fn subscribed(&self) -> bool {
        true
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub fn plan_tags<'a>(p: &SnmpParams, tags: impl IntoIterator<Item = &'a Tag>, shared: &Arc<Shared>) -> Plan {
    let mut parsed = Vec::new();
    let mut invalid = BTreeMap::new();
    let mut notices: Vec<(String, DType, trap::Special)> = Vec::new();
    for tag in tags {
        if !tag.enabled {
            continue;
        }
        if let Some(special) = trap::special_address(&tag.address) {
            if p.traps {
                notices.push((tag.name.clone(), tag.dtype, special));
            } else {
                invalid.insert(
                    tag.name.clone(),
                    format!("{}: reads the notification listener: set the device parameter traps to true", tag.address),
                );
            }
            continue;
        }
        if let Some(why) = value::no_snmp_form(tag.dtype) {
            invalid.insert(tag.name.clone(), format!("{}: {why}", tag.address));
            continue;
        }
        match parse_snmp_address(&tag.address) {
            Ok(a) => parsed.push((tag.name.clone(), a, tag.dtype)),
            Err(e) => {
                invalid.insert(tag.name.clone(), e.message);
            }
        }
    }
    let mut blocks: Vec<BlockRef> = plan_requests(&parsed, p.max_per_request)
        .into_iter()
        .map(|request| {
            let tags = request.tag_names();
            Arc::new(SnmpBlock { request, tags, shared: shared.clone(), max_per_request: p.max_per_request })
                as BlockRef
        })
        .collect();
    if !notices.is_empty() {
        let tags = notices.iter().map(|n| n.0.clone()).collect();
        blocks.push(Arc::new(NoticeBlock { tags, kinds: notices }));
    }
    Plan { blocks, invalid }
}

/// What was read of one object, or why there is nothing.
pub(crate) type Cell = Result<Raw, DecodeError>;

enum Failure {
    Comm(String),
    Lost(String),
}

pub struct SnmpDriver {
    pub(crate) device: Device,
    pub params: SnmpParams,
    env: EnvFn,
    pub(crate) conn: Option<Conn>,
    shared: Arc<Shared>,
    /// The device's place on the notification listener, while it has one (D-500).
    lease: Option<trap::Lease>,
    /// The sink of the current subscription, kept to try the listener again.
    sink: Option<PushSink>,
}

/// The error status of an SNMPv1/v2 PDU, for the one object it names.
fn refused(status: u32) -> DecodeError {
    let bad_config = |why| DecodeError::new(Quality::BadConfig, why);
    match status {
        2 => bad_config("noSuchName: the agent has no such object"),
        6 => bad_config("noAccess: the agent's view does not allow reading it"),
        16 => bad_config("authorizationError: the agent does not allow this user to read it"),
        5 => DecodeError::new(Quality::BadComm, "genErr: the agent failed to read it"),
        other => DecodeError::new(Quality::BadComm, format!("the agent answered error status {other}")),
    }
}

impl SnmpDriver {
    /// Refuses bad params, so the device is refused when it is planned.
    pub fn new(device: &Device) -> Result<Self, String> {
        // D-781: snmp2 opens its socket itself, on any local address
        net::refuse_bind_address(&device.params, "snmp", "its SNMP library opens its own socket")?;
        Self::with_env(device, Arc::new(secrets::value))
    }

    pub fn with_env(device: &Device, env: EnvFn) -> Result<Self, String> {
        Ok(Self {
            params: SnmpParams::from_device(device)?,
            device: device.clone(),
            env,
            conn: None,
            shared: shared_for(&device.id),
            lease: None,
            sink: None,
        })
    }

    pub fn plan_tags<'a>(&self, tags: impl IntoIterator<Item = &'a Tag>) -> Plan {
        plan_tags(&self.params, tags, &self.shared)
    }

    pub(crate) fn timeout(&self) -> Duration {
        Duration::from_millis(self.device.timeout_ms.max(1) as u64)
    }

    pub(crate) fn where_(&self) -> String {
        format!("{} (snmp v{} {}:{})", self.device.id, self.params.version.as_str(), self.device.host, self.device.port)
    }

    fn credentials(&self) -> Result<Credentials, String> {
        let p = &self.params;
        let var = |name: &Option<String>, what: &str| -> Result<Vec<u8>, String> {
            let Some(name) = name else { return Ok(Vec::new()) };
            match (self.env)(name) {
                Some(v) if !v.is_empty() => Ok(v.into_bytes()),
                Some(_) => Err(format!("the environment variable {name} ({what}) is empty")),
                None => Err(format!("the environment variable {name} ({what}) is not set")),
            }
        };
        let community = match &p.community_env {
            Some(_) => var(&p.community_env, "community")?,
            None => b"public".to_vec(),
        };
        let v3 = p.version == Version::V3;
        Ok(Credentials {
            community,
            username: if v3 { var(&p.username_env, "SNMPv3 user name")? } else { Vec::new() },
            auth_password: if v3 { var(&p.auth_password_env, "SNMPv3 authentication password")? } else { Vec::new() },
            priv_password: if v3 && p.security_level == params::SecurityLevel::AuthPriv {
                var(&p.priv_password_env, "SNMPv3 privacy password")?
            } else {
                Vec::new()
            },
        })
    }

    fn failure(&self, e: ConnError, what: &str) -> Failure {
        let w = self.where_();
        let ms = self.device.timeout_ms;
        match e {
            ConnError::Timeout => Failure::Comm(format!("{w} {what}: no answer within {ms} ms")),
            ConnError::Lost(e) => Failure::Lost(format!("{w} {what}: {e}")),
            ConnError::Auth(e) => Failure::Lost(format!("{w} {what}: the agent refused the credentials: {e}")),
            ConnError::Bad(e) => Failure::Comm(format!("{w} {what}: bad answer: {e}")),
        }
    }

    fn driver_error(f: Failure) -> DriverError {
        match f {
            Failure::Comm(e) => DriverError::Comm(e),
            Failure::Lost(e) => DriverError::ConnectionLost(e),
        }
    }

    /// One request on the connection.
    pub(crate) async fn exchange(&mut self, op: &Op, what: &str) -> Result<Reply, DriverError> {
        let Some(conn) = self.conn.as_mut() else {
            return Err(DriverError::ConnectionLost(format!("{}: not connected", self.where_())));
        };
        match conn.request(op).await {
            Ok(r) => Ok(r),
            Err(e) => {
                let f = self.failure(e, what);
                if matches!(f, Failure::Lost(_)) {
                    self.conn = None;
                }
                Err(Self::driver_error(f))
            }
        }
    }

    /// GET the OIDs, in as many requests as the agent needs: split when it says `tooBig`, and for SNMPv1's
    /// `noSuchName` (which stops at the first object it dislikes) without the object it names.
    async fn get_cells(&mut self, oids: Vec<Vec<u32>>, what: &str) -> Result<HashMap<Vec<u32>, Cell>, DriverError> {
        let mut out: HashMap<Vec<u32>, Cell> = HashMap::with_capacity(oids.len());
        let limit = match self.shared.limit.load(Ordering::Relaxed) {
            0 => oids.len().max(1),
            l => l,
        };
        let mut work: Vec<Vec<Vec<u32>>> = oids.chunks(limit).rev().map(<[_]>::to_vec).collect();
        let mut requests = 0usize;
        let cap = oids.len() * 3 + 16;
        while let Some(chunk) = work.pop() {
            if chunk.is_empty() {
                continue;
            }
            requests += 1;
            if requests > cap {
                return Err(DriverError::Comm(format!(
                    "{}: {what}: the agent keeps rejecting requests",
                    self.where_()
                )));
            }
            let reply = self.exchange(&Op::Get(chunk.clone()), what).await?;
            match reply.error_status {
                0 => {
                    for (i, oid) in chunk.iter().enumerate() {
                        let found = reply
                            .varbinds
                            .iter()
                            .find(|(o, _)| o == oid)
                            .or_else(|| (reply.varbinds.len() == chunk.len()).then(|| &reply.varbinds[i]));
                        let raw = found.map(|(_, raw)| raw.clone());
                        out.insert(oid.clone(), raw.ok_or("the agent's answer lacks this object".into()));
                    }
                }
                1 if chunk.len() > 1 => {
                    let (a, b) = chunk.split_at(chunk.len() / 2);
                    self.shared.limit.store(a.len().max(1), Ordering::Relaxed);
                    info!(device = %self.device.id, per_request = a.len(), "snmp.too_big; asking for fewer objects per request");
                    work.push(b.to_vec());
                    work.push(a.to_vec());
                }
                1 => {
                    out.insert(chunk[0].clone(), Err("tooBig: the answer does not fit one message".into()));
                }
                status => {
                    let at = reply.error_index as usize;
                    if (1..=chunk.len()).contains(&at) {
                        let mut rest = chunk;
                        let oid = rest.remove(at - 1);
                        out.insert(oid, Err(refused(status)));
                        work.push(rest);
                    } else if chunk.len() == 1 {
                        out.insert(chunk[0].clone(), Err(refused(status)));
                    } else {
                        return Err(DriverError::Comm(format!(
                            "{}: {what}: the agent answered error status {status} without saying which object",
                            self.where_()
                        )));
                    }
                }
            }
        }
        Ok(out)
    }

    /// The community notifications from this device carry (D-500): `trap_community_env`, else the device's
    /// `community_env`, else `public`.
    fn notice_community(&self) -> Result<Vec<u8>, String> {
        let p = &self.params;
        match p.trap_community_env.as_ref().or(p.community_env.as_ref()) {
            None => Ok(b"public".to_vec()),
            Some(name) => match (self.env)(name) {
                Some(v) if !v.is_empty() => Ok(v.into_bytes()),
                Some(_) => Err(format!("the environment variable {name} (community of notifications) is empty")),
                None => Err(format!("the environment variable {name} (community of notifications) is not set")),
            },
        }
    }

    /// Take the device's place on the notification listener (opening it if it is the first device), and deliver what the
    /// special tags hold now.
    async fn open_listener(&mut self, sink: PushSink) -> Result<(), String> {
        let port = u16::try_from(self.device.port).unwrap_or(DEFAULT_PORT);
        let ips: Vec<IpAddr> = tokio::net::lookup_host((self.device.host.as_str(), port))
            .await
            .map_err(|e| format!("cannot find the address of {}: {e}", self.device.host))?
            .map(|a| a.ip())
            .collect();
        let Some(first) = ips.first().copied() else {
            return Err(format!("{} has no address", self.device.host));
        };
        let community = self.notice_community()?;
        let bind = self.params.trap_bind.unwrap_or_else(|| trap::auto_bind(first));
        let routes = trap::Routes::from_tags(&self.device.tags);
        let state = self.shared.notices.clone();
        let spec = trap::Spec {
            device_id: self.device.id.clone(),
            ips,
            community,
            routes: routes.clone(),
            sink: sink.clone(),
            state: state.clone(),
        };
        let lease = trap::register(bind, self.params.trap_port, spec).await?;
        info!(device = %self.device.id, listen = %lease.local_addr(), "snmp.notifications");
        self.lease = Some(lease);
        // what the special tags hold now: the count (0 until a notification came) and the last trap OID, if there was one
        let now = now_utc();
        for (name, dtype) in &routes.count {
            sink.push(name.clone(), to_tag_value(&Raw::Counter64(state.count()), *dtype, now));
        }
        if let Some(oid) = state.last_oid() {
            for (name, dtype) in &routes.last_oid {
                sink.push(name.clone(), to_tag_value(&Raw::Oid(oid.clone()), *dtype, now));
            }
        }
        Ok(())
    }

    /// The special tags as the listener's state has them: what a poll of them answers (they are normally delivered by the
    /// push path; this is the fallback when they are polled, and it never touches the wire).
    fn read_notices(&self, block: &NoticeBlock) -> HashMap<String, TagValue> {
        let ts = now_utc();
        let state = &self.shared.notices;
        block
            .kinds
            .iter()
            .map(|(name, dtype, kind)| {
                let v = match (kind, self.lease.is_some()) {
                    (_, false) => TagValue::bad(Quality::BadComm, Some(ts)),
                    (trap::Special::Count, true) => to_tag_value(&Raw::Counter64(state.count()), *dtype, ts),
                    (trap::Special::LastOid, true) => match state.last_oid() {
                        Some(oid) => to_tag_value(&Raw::Oid(oid), *dtype, ts),
                        None => TagValue::bad(Quality::BadComm, Some(ts)),
                    },
                };
                (name.clone(), v)
            })
            .collect()
    }

    /// Where the notification listener is bound while this device is on it (tests, diagnostics).
    pub fn trap_addr(&self) -> Option<std::net::SocketAddr> {
        self.lease.as_ref().map(|l| l.local_addr())
    }

    /// What the listener this device is on has counted (all devices of the listener together).
    pub fn trap_stats(&self) -> Option<Arc<trap::Stats>> {
        self.lease.as_ref().map(|l| l.stats())
    }

    /// The batch of objects after `from`: GETBULK, or GETNEXT for SNMPv1 and `use_bulk: false`. Empty at the end of the
    /// agent's tree. `repetitions` shrinks for good when the agent answers `tooBig`.
    pub(crate) async fn next_batch(&mut self, from: &[u32], what: &str) -> Result<Vec<(Vec<u32>, Raw)>, DriverError> {
        let bulk = self.params.bulk();
        let mut repetitions = self.params.bulk_repetitions;
        loop {
            let op = if bulk {
                Op::GetBulk { oid: from.to_vec(), max_repetitions: repetitions }
            } else {
                Op::GetNext(from.to_vec())
            };
            let reply = self.exchange(&op, what).await?;
            return match reply.error_status {
                0 => Ok(reply.varbinds.into_iter().filter(|(_, raw)| !matches!(raw, Raw::EndOfMibView)).collect()),
                // noSuchName answers a GETNEXT past the last object in SNMPv1
                2 => Ok(Vec::new()),
                1 if bulk && repetitions > 1 => {
                    repetitions = (repetitions / 2).max(1);
                    continue;
                }
                status => Err(DriverError::Comm(format!(
                    "{}: {what}: the agent answered error status {status}",
                    self.where_()
                ))),
            };
        }
    }

    /// The objects under `root` in the agent's order, at most `max` of them (and whether there were more): a walk.
    pub async fn walk(&mut self, root: &[u32], max: usize) -> Result<(Vec<(Vec<u32>, Raw)>, bool), DriverError> {
        let mut out: Vec<(Vec<u32>, Raw)> = Vec::new();
        let mut cursor = root.to_vec();
        loop {
            let batch = self.next_batch(&cursor, "walk").await?;
            if batch.is_empty() {
                return Ok((out, false));
            }
            for (oid, raw) in batch {
                if !oid.starts_with(root) {
                    return Ok((out, false));
                }
                if oid <= cursor {
                    return Err(DriverError::Comm(format!(
                        "{}: walk: the agent's object identifiers do not increase ({} after {})",
                        self.where_(),
                        names::dotted(&oid),
                        names::dotted(&cursor)
                    )));
                }
                if out.len() >= max {
                    return Ok((out, true));
                }
                cursor = oid.clone();
                out.push((oid, raw));
            }
        }
    }
}

#[async_trait]
impl Driver for SnmpDriver {
    fn name(&self) -> &'static str {
        "snmp"
    }

    fn plan(&self, tags: &[&Tag]) -> Plan {
        self.plan_tags(tags.iter().copied())
    }

    fn connected(&self) -> bool {
        self.conn.is_some()
    }

    fn reports_connection(&self) -> bool {
        true
    }

    /// The socket, the v3 engine discovery and the probe.
    fn connect_timeout(&self) -> Option<Duration> {
        Some(self.timeout() * 3 + Duration::from_secs(1))
    }

    async fn connect(&mut self) -> Result<(), DriverError> {
        self.close().await;
        let w = self.where_();
        let creds = self.credentials().map_err(|e| DriverError::ConnectionLost(format!("{w}: {e}")))?;
        let port = u16::try_from(self.device.port).unwrap_or(DEFAULT_PORT);
        let conn = match Conn::open(&self.device.host, port, &self.params, &creds, self.timeout()).await {
            Ok(c) => c,
            Err(e) => {
                let f = self.failure(e, "connect");
                return Err(DriverError::ConnectionLost(match f {
                    Failure::Comm(e) | Failure::Lost(e) => e,
                }));
            }
        };
        self.conn = Some(conn);
        // UDP connects to nothing: ask for sysUpTime to learn that an agent is there and takes our credentials. Any
        // answer will do, an error one too (a view that hides the system group is still an agent).
        let probe = Op::Get(vec![names::oid_of("sysUpTime")
            .map(|mut o| {
                o.push(0);
                o
            })
            .expect("in the table")]);
        match self.exchange(&probe, "connect").await {
            Ok(_) => {
                debug!(device = %self.device.id, version = self.params.version.as_str(), "snmp.connect");
                Ok(())
            }
            Err(e) => {
                self.conn = None;
                let hint = if matches!(self.params.version, Version::V3) {
                    ""
                } else {
                    " (an agent does not answer a wrong community, nor a request from an address it does not allow)"
                };
                Err(DriverError::ConnectionLost(format!("{}{hint}", e)))
            }
        }
    }

    async fn close(&mut self) {
        if self.conn.take().is_some() {
            debug!(device = %self.device.id, "snmp.close");
        }
        self.sink = None;
        if let Some(lease) = self.lease.take() {
            lease.release().await;
        }
    }

    /// True for a device that receives notifications: its tags stay polled, and a notification brings a value sooner
    /// (D-500).
    fn pushes(&self) -> bool {
        self.params.traps
    }

    async fn subscribe(&mut self, request: &SubscribeRequest, sink: PushSink) -> Result<Subscribed, DriverError> {
        self.sink = Some(sink.clone());
        match self.open_listener(sink).await {
            Ok(()) => Ok(Subscribed::default()),
            Err(why) => {
                // the polls go on; only what needs the listener is refused, and the bind is tried again
                warn!(device = %self.device.id, reason = %why, "snmp.trap_listener_failed; the device is polled only, trying again in {} s", LISTENER_RETRY.as_secs());
                Ok(Subscribed {
                    refused: request.tags().map(|t| (t.clone(), why.clone())).collect(),
                    keepalive: None,
                    service_in: Some(LISTENER_RETRY),
                })
            }
        }
    }

    /// Try the listener again after it could not be opened. Takes no wire time: nothing is sent to the agent.
    async fn service(&mut self) -> Result<Option<Duration>, DriverError> {
        if self.lease.is_some() {
            return Ok(None);
        }
        let Some(sink) = self.sink.clone() else { return Ok(None) };
        match self.open_listener(sink).await {
            Ok(()) => Ok(None),
            Err(why) => {
                debug!(device = %self.device.id, reason = %why, "snmp.trap_listener_failed_again");
                Ok(Some(LISTENER_RETRY))
            }
        }
    }

    async fn read(&mut self, block: &dyn Block) -> ReadResult {
        if let Some(notices) = block.as_any().downcast_ref::<NoticeBlock>() {
            return Ok(self.read_notices(notices));
        }
        let Some(block) = block.as_any().downcast_ref::<SnmpBlock>() else {
            return Err(DriverError::Other("snmp cannot read a non-SNMP block".into()));
        };
        // from here until the answers are in, a notification may overtake the poll (D-500)
        let started = Instant::now();
        let what = block.describe();
        if self.conn.is_none() {
            return Err(DriverError::ConnectionLost(format!("{}: not connected", self.where_())));
        }
        let ts = now_utc();
        let mut decoded = Vec::with_capacity(block.tags.len());
        let mut put = |read: &OidRead, cell: &Cell| {
            for (name, dtype) in &read.tags {
                let value = cell.as_ref().map_err(Clone::clone).and_then(|raw| value::decode(raw, *dtype));
                decoded.push((name.clone(), value));
            }
        };
        match &block.request {
            Request::Get(reads) => {
                let cells = self.get_cells(reads.iter().map(|r| r.oid.clone()).collect(), &what).await?;
                for read in reads {
                    put(read, cells.get(&read.oid).unwrap_or(&Err("not read".into())));
                }
            }
            Request::Next(read) => {
                let reply = self.exchange(&Op::GetNext(read.oid.clone()), &what).await?;
                let cell = match (reply.error_status, reply.varbinds.first()) {
                    (0, Some((_, Raw::EndOfMibView))) | (2, _) => {
                        Err(DecodeError::new(Quality::BadConfig, "no object after this OID"))
                    }
                    (0, Some((_, raw))) => Ok(raw.clone()),
                    (0, None) => Err("the agent's answer lacks the object".into()),
                    (status, _) => Err(refused(status)),
                };
                put(read, &cell);
            }
        }
        let mut out = tag_values(decoded, ts, |tag, e| {
            debug!(device = %self.device.id, %tag, reason = %e, quality = e.quality.as_str(), "snmp.read");
        });
        if self.params.traps {
            // A notification that arrived while this poll was on the wire may be newer or older than what the agent
            // answered: the poll cannot tell, so the value the notification gave stands and the next poll corrects it.
            // The store then never goes from the notification's value back to an older one (D-500).
            for name in &block.tags {
                if let Some(pushed) = self.shared.notices.pushed_since(name, started) {
                    out.insert(name.clone(), pushed);
                }
            }
        }
        Ok(out)
    }

    /// Walk the agent's tree from `browse_root` (or the folder asked for) and list what is there (browse.rs).
    async fn browse(&mut self, request: &BrowseRequest) -> Result<BrowseResult, DriverError> {
        self.browse_tree(request).await
    }

    /// The system group: description, object id, uptime, contact, name, location. Empty when not connected or when the
    /// agent hides it; never fails.
    async fn identity(&mut self) -> Map<String, Json> {
        if self.conn.is_none() {
            return Map::new();
        }
        let keys = ["sysDescr", "sysObjectID", "sysUpTime", "sysContact", "sysName", "sysLocation"];
        let oids: Vec<Vec<u32>> = keys
            .iter()
            .map(|k| {
                names::oid_of(k)
                    .map(|mut o| {
                        o.push(0);
                        o
                    })
                    .expect("in the table")
            })
            .collect();
        let Ok(cells) = self.get_cells(oids.clone(), "identity").await else { return Map::new() };
        let mut out = Map::new();
        for (key, oid) in keys.iter().zip(&oids) {
            if let Some(Ok(raw)) = cells.get(oid) {
                let json_key = match *key {
                    "sysDescr" => "model",
                    "sysObjectID" => "object_id",
                    "sysUpTime" => "uptime_s",
                    "sysContact" => "contact",
                    "sysName" => "name",
                    _ => "location",
                };
                let v = match raw {
                    Raw::TimeTicks(t) => Json::from(f64::from(*t) / 100.0),
                    other => match value::as_text(other) {
                        Some(t) if !t.is_empty() => Json::from(t),
                        _ => continue,
                    },
                };
                out.insert(json_key.into(), v);
            }
        }
        if !out.is_empty() {
            out.insert("snmp_version".into(), Json::from(self.params.version.as_str()));
            info!(device = %self.device.id, "snmp.identity");
        }
        out
    }
}
