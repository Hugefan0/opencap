//! Generic EtherNet/IP driver: CIP explicit messaging to non-Logix devices (drives, I/O blocks, meters, sensors), a
//! native Rust codec (ADR-0022, D-519). A tag is the data of an assembly instance (`asm:100`), one attribute of any object
//! (`attr:0x01/1/7`) or every attribute of an instance (`all:0x01/1`), with a byte offset and optionally a bit
//! (`asm:100+2.3`). Allen-Bradley Logix controllers have their own driver (`ab_logix`, symbolic tags); this one is for
//! devices that are described by an EDS file rather than a tag database.
//!
//! Read-only (ADR-0008): the codec can encode four requests, RegisterSession and UnregisterSession (the encapsulation
//! session) and the CIP services Get_Attribute_Single (0x0E) and Get_Attributes_All (0x01) inside SendRRData. There is no
//! other service in it, no connected messaging (no I/O connection is opened, so nothing is exchanged cyclically with the
//! device) and no request data; `tests/read_only.rs` checks exactly that boundary, and the simulator and the engine tests
//! count what reaches the device.
//!
//! - One request reads a whole object; the tags of one object are slices of its reply.
//! - A request without an answer closes the connection; the worker reconnects.
//! - There is no password: access control is the device's.

pub mod address;
pub mod codec;
pub mod conn;
pub mod params;
pub mod plan;
pub mod value;

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value as Json};
use tracing::{debug, info};

use opencap_core::config::arrays::tag_dims;
use opencap_core::config::{Device, Tag};
use opencap_core::driver::{Block, BlockRef, Driver, DriverError, Plan, ReadResult};
use opencap_core::value::{now_utc, Quality, TagValue};

pub use address::{parse_enip_address, AddressError, EnipAddress, Reason, StringKind, Target};
pub use params::EnipParams;
pub use plan::{plan_work, Work};

use codec::CipReply;
use conn::{Conn, ConnError};

/// The TCP port of EtherNet/IP encapsulation.
pub const DEFAULT_PORT: u16 = params::DEFAULT_PORT;

#[derive(Debug)]
pub struct EnipBlock {
    pub work: Work,
    tags: Vec<String>,
}

impl Block for EnipBlock {
    fn tags(&self) -> &[String] {
        &self.tags
    }

    fn describe(&self) -> String {
        self.work.describe()
    }

    fn wire_requests(&self) -> usize {
        self.work.wire_requests()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub fn plan_tags<'a>(p: &EnipParams, tags: impl IntoIterator<Item = &'a Tag>) -> Plan {
    let mut parsed = Vec::new();
    let mut invalid = BTreeMap::new();
    for tag in tags {
        if !tag.enabled {
            continue;
        }
        // an EtherNet/IP tag is one value; the core says what to do instead for an array
        if let Err(e) = tag_dims("enip", tag) {
            invalid.insert(tag.name.clone(), e);
            continue;
        }
        match parse_enip_address(&tag.address) {
            Ok(a) => parsed.push((tag.name.clone(), a, tag.dtype.as_str().to_string())),
            Err(e) => {
                invalid.insert(tag.name.clone(), e.message);
            }
        }
    }
    let (work, bad) = plan_work(&parsed, p);
    invalid.extend(bad);
    let blocks = work
        .into_iter()
        .map(|work| {
            let tags = work.tag_names();
            std::sync::Arc::new(EnipBlock { work, tags }) as BlockRef
        })
        .collect();
    Plan { blocks, invalid }
}

/// How a CIP status that is a refusal turns into a tag's quality: an address the device does not have, a service or a
/// privilege it does not give, is a configuration problem; anything else a communication problem.
pub fn quality_of_status(status: u8) -> Quality {
    match status {
        0x04 | 0x05 | 0x08 | 0x0F | 0x14 | 0x16 | 0x20 | 0x26 => Quality::BadConfig,
        _ => Quality::BadComm,
    }
}

/// The vendors whose Identity vendor id this driver names; any other is reported by number only.
fn vendor_name(id: u16) -> Option<&'static str> {
    match id {
        1 => Some("Rockwell Automation / Allen-Bradley"),
        _ => None,
    }
}

pub struct EnipDriver {
    pub(crate) device: Device,
    pub params: EnipParams,
    conn: Option<Conn>,
}

impl EnipDriver {
    /// Errors (bad params) are refused when the device is planned.
    pub fn new(device: &Device) -> Result<Self, String> {
        Ok(Self { params: EnipParams::from_device(device)?, device: device.clone(), conn: None })
    }

    pub fn plan_tags<'a>(&self, tags: impl IntoIterator<Item = &'a Tag>) -> Plan {
        plan_tags(&self.params, tags)
    }

    fn timeout(&self) -> Duration {
        Duration::from_millis(self.device.timeout_ms.max(1) as u64)
    }

    fn where_(&self) -> String {
        format!("{} (enip {}:{})", self.device.id, self.device.host, self.device.port)
    }

    fn lost(&mut self, what: &str, why: String) -> DriverError {
        self.conn = None;
        DriverError::ConnectionLost(format!("{} {what}: {why}", self.where_()))
    }

    /// One read. The device's refusal is `Ok` with a status for the caller to judge; a failure of the connection is the
    /// error (and the connection is dropped, so the worker reconnects).
    async fn ask(&mut self, object: address::ObjectKey, what: &str) -> Result<CipReply, DriverError> {
        let Some(conn) = self.conn.as_mut() else {
            return Err(DriverError::ConnectionLost(format!("{}: not connected", self.where_())));
        };
        let request = if object.all {
            conn.request_for_all(object.class, object.instance)
        } else {
            conn.request_for_single(object.class, object.instance, object.attribute)
        };
        match conn.read(request).await {
            Ok(r) => Ok(r),
            Err(ConnError::Timeout) => {
                let ms = self.device.timeout_ms;
                Err(self.lost(what, format!("no answer within {ms} ms; the connection is closed")))
            }
            Err(ConnError::Lost(e)) => Err(self.lost(what, e)),
            Err(ConnError::Bad(m)) => {
                self.conn = None;
                Err(DriverError::Comm(format!("{} {what}: bad answer: {m}; the connection is closed", self.where_())))
            }
        }
    }

    fn failed(
        &self,
        tag: &str,
        q: Quality,
        why: &str,
        out: &mut HashMap<String, TagValue>,
        ts: chrono::DateTime<chrono::Utc>,
    ) {
        debug!(tag = %tag, reason = %why, quality = q.as_str(), "enip read");
        out.insert(tag.to_string(), TagValue::bad(q, Some(ts)));
    }
}

#[async_trait]
impl Driver for EnipDriver {
    fn name(&self) -> &'static str {
        "enip"
    }

    fn plan(&self, tags: &[&Tag]) -> Plan {
        self.plan_tags(tags.iter().copied())
    }

    fn connected(&self) -> bool {
        self.conn.as_ref().is_some_and(Conn::is_open)
    }

    fn reports_connection(&self) -> bool {
        true
    }

    /// The socket and the session.
    fn connect_timeout(&self) -> Option<Duration> {
        Some(self.timeout() * 2 + Duration::from_secs(1))
    }

    async fn connect(&mut self) -> Result<(), DriverError> {
        self.close().await;
        let w = self.where_();
        let port = u16::try_from(self.device.port).unwrap_or(DEFAULT_PORT);
        let conn =
            Conn::open(&self.device.host, port, self.timeout(), self.params.max_reply_bytes).await.map_err(|e| {
                DriverError::ConnectionLost(match e {
                    ConnError::Timeout => format!("{w} connect: no answer within {} ms", self.device.timeout_ms),
                    ConnError::Lost(e) | ConnError::Bad(e) => format!("{w} connect: {e}"),
                })
            })?;
        debug!(device = %self.device.id, "enip connect");
        self.conn = Some(conn);
        Ok(())
    }

    async fn close(&mut self) {
        if let Some(conn) = self.conn.take() {
            conn.close().await;
            debug!(device = %self.device.id, "enip close");
        }
    }

    async fn read(&mut self, block: &dyn Block) -> ReadResult {
        let Some(block) = block.as_any().downcast_ref::<EnipBlock>() else {
            return Err(DriverError::Other("enip cannot read a non-EtherNet/IP block".into()));
        };
        if self.conn.is_none() {
            return Err(DriverError::ConnectionLost(format!("{}: not connected", self.where_())));
        }
        let what = block.work.describe();
        let ts = now_utc();
        let mut out = HashMap::with_capacity(block.tags.len());
        let reply = self.ask(block.work.object, &what).await?;
        // 0x06 is the device saying the data is more than one reply holds: what came is read, the rest is not there
        if reply.status != 0 && reply.status != 0x06 {
            let why = codec::status_description(&reply);
            for s in &block.work.slices {
                self.failed(&s.tag, quality_of_status(reply.status), &why, &mut out, ts);
            }
            return Ok(out);
        }
        for s in &block.work.slices {
            match value::decode(&reply.data, &s.dtype, s.at, s.bit, s.kind) {
                Ok(v) => {
                    out.insert(s.tag.clone(), TagValue::good(v, ts));
                }
                Err(r) => self.failed(&s.tag, r.quality, &r.reason, &mut out, ts),
            }
        }
        Ok(out)
    }

    /// The device's Identity object (class 0x01, instance 1) by Get_Attributes_All. Empty when not connected; never fails.
    async fn identity(&mut self) -> Map<String, Json> {
        let mut out = Map::new();
        if self.conn.is_none() {
            return out;
        }
        let object = address::ObjectKey { class: 1, instance: 1, attribute: 0, all: true };
        let Ok(reply) = self.ask(object, "identity").await else { return out };
        if reply.status != 0 {
            return out;
        }
        if let Ok(i) = codec::parse_identity(&reply.data) {
            out.insert("vendor_id".into(), Json::from(i.vendor_id));
            if let Some(v) = vendor_name(i.vendor_id) {
                out.insert("vendor".into(), Json::from(v));
            }
            if !i.product_name.is_empty() {
                out.insert("model".into(), Json::from(i.product_name.clone()));
            }
            out.insert("firmware".into(), Json::from(i.revision()));
            out.insert("device_type".into(), Json::from(i.device_type));
            out.insert("product_code".into(), Json::from(i.product_code));
            out.insert("serial".into(), Json::from(format!("{:08x}", i.serial)));
            out.insert("status".into(), Json::from(i.status));
            info!(device = %self.device.id, "enip.identity");
        }
        out
    }
}
