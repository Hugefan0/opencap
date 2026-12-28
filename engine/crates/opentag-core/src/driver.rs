//! Driver interface.
//!
//! Every protocol lives behind [`Driver`]. The core only sees `plan()` and `read()`.
//! `plan()` is pure (no I/O) so `check` and unit tests can build block plans without a
//! socket. The trait has no method that writes a value to a device. A driver that can write
//! says so with `Driver::as_writer`, a separate capability that takes only frames the write
//! pipeline approved and exists only in a build with the `writes` feature (RFC 0002 section 10).
//!
//! Errors, and what the worker does with each (in brackets the name in `last_error`, see
//! [`DriverError::class_name`]):
//! - [`DriverError::Comm`] (`CommError`): one attempt failed (timeout, transient device
//!   error). The worker retries.
//! - [`DriverError::ConnectionLost`] (`ConnectionLost`): the connection is gone. The worker
//!   closes the driver and reconnects with backoff.
//! - [`DriverError::BlockConfig`] (`BlockConfigError`): the device permanently rejects
//!   the block. Tags -> `bad_config`, block skipped until reload.
//! - [`DriverError::NotImplemented`] (`NotImplementedError`): the driver I/O does not exist (device
//!   not polled).
//! - [`DriverError::Other`] (`Exception`): anything else (counted as `error`, retried).
//!
//! Values between scans (D-460): a driver may also deliver values when the device sends them, through
//! the [`PushSink`] it gets in [`Driver::subscribe`]. Subscribing is a read-side service; the sink only takes
//! values in, so this adds no way to send a value to a device either.

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Debug;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value as Json};

use crate::config::{DType, Device, Tag};
pub use crate::push::{PushSink, PushUpdate};
use crate::value::TagValue;

/// One wire request. Drivers implement this for their own block types.
pub trait Block: Debug + Send + Sync + 'static {
    /// Names of the tags this block serves, sorted.
    fn tags(&self) -> &[String];
    /// Short human-readable form for `check`, e.g. `FC03 44..75 (32 regs)`.
    fn describe(&self) -> String;
    /// Estimated request/reply round trips this block costs.
    fn wire_requests(&self) -> usize {
        1
    }
    /// True when the driver delivers this block's tags by subscription ([`Driver::subscribe`]) instead of
    /// being polled. Such a block must still be readable with [`Driver::read`]: the worker reads it when no
    /// subscription is running (`read_once` on a device that is not polled). Part of the pure plan, so
    /// `check` can say which tags will be subscribed without opening a socket.
    fn subscribed(&self) -> bool {
        false
    }
    fn as_any(&self) -> &dyn Any;
}

pub type BlockRef = Arc<dyn Block>;

/// Result of `Driver::plan()`: blocks to read, plus tags that cannot be read
/// (`invalid`: tag name -> reason; they get `bad_config` and never go on the wire).
#[derive(Debug, Default, Clone)]
pub struct Plan {
    pub blocks: Vec<BlockRef>,
    pub invalid: BTreeMap<String, String>,
}

impl Plan {
    pub fn wire_requests(&self) -> usize {
        self.blocks.iter().map(|b| b.wire_requests()).sum()
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum DriverError {
    #[error("{0}")]
    Comm(String),
    #[error("{0}")]
    ConnectionLost(String),
    #[error("{0}")]
    BlockConfig(String),
    #[error("{0}")]
    NotImplemented(String),
    #[error("{0}")]
    Other(String),
}

impl DriverError {
    /// The name of the error's class in front of its text in `last_error` (`CommError: timed out`). The reason code of
    /// a device is found in that text ([`crate::reasons::of_last_error`]), which looks for `BlockConfigError` and
    /// `NotImplementedError`: renaming one of those two changes the codes that alerts look for.
    pub fn class_name(&self) -> &'static str {
        match self {
            DriverError::Comm(_) => "CommError",
            DriverError::ConnectionLost(_) => "ConnectionLost",
            DriverError::BlockConfig(_) => "BlockConfigError",
            DriverError::NotImplemented(_) => "NotImplementedError",
            DriverError::Other(_) => "Exception",
        }
    }

    pub fn describe(&self) -> String {
        let text = self.to_string();
        if text.is_empty() {
            self.class_name().to_string()
        } else {
            format!("{}: {}", self.class_name(), text)
        }
    }
}

/// The text of a socket error in an error of a driver: its kind by a name that is the same on every system, then the
/// system's own words.
pub fn io_error_text(e: &std::io::Error) -> String {
    use std::io::ErrorKind as K;
    let class = match e.kind() {
        K::ConnectionRefused => "ConnectionRefusedError",
        K::ConnectionReset => "ConnectionResetError",
        K::ConnectionAborted => "ConnectionAbortedError",
        K::BrokenPipe => "BrokenPipeError",
        K::TimedOut => "TimeoutError",
        _ => "OSError",
    };
    format!("{class}: {e}")
}

/// What a node of a device's address space is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowseKind {
    /// Has children (a program, a structure, an array, an OPC UA object).
    Folder,
    /// Can become a tag (it has an `address`; `dtype` says whether opentag can read it).
    Tag,
}

/// One node of the address space a driver reports (`Driver::browse`). `id` is opaque to the caller: it is
/// what a later request names as `parent` to list the node's children.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct BrowseNode {
    pub id: String,
    pub parent: Option<String>,
    pub name: String,
    pub kind: BrowseKind,
    /// The tag address that reads this node (a tag, and a folder that is itself readable).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// The opentag dtype the node reads as; `None` = a tag opentag cannot read (see `note`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dtype: Option<DType>,
    /// The node has children to list.
    pub has_children: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Why a node is not selectable, or something to know about it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl BrowseNode {
    pub fn folder(id: impl Into<String>, parent: Option<String>, name: impl Into<String>, has_children: bool) -> Self {
        Self {
            id: id.into(),
            parent,
            name: name.into(),
            kind: BrowseKind::Folder,
            address: None,
            dtype: None,
            has_children,
            description: None,
            note: None,
        }
    }

    pub fn tag(
        id: impl Into<String>,
        parent: Option<String>,
        name: impl Into<String>,
        address: impl Into<String>,
        dtype: Option<DType>,
    ) -> Self {
        Self {
            id: id.into(),
            parent,
            name: name.into(),
            kind: BrowseKind::Tag,
            address: Some(address.into()),
            dtype,
            has_children: false,
            description: None,
            note: None,
        }
    }

    /// Can this node become a tag now (an address and a dtype opentag reads)?
    pub fn selectable(&self) -> bool {
        self.kind == BrowseKind::Tag && self.address.is_some() && self.dtype.is_some()
    }
}

/// A browse request: the children of `parent` (`None` = the root of the address space), `depth` levels down.
#[derive(Debug, Clone, PartialEq)]
pub struct BrowseRequest {
    pub parent: Option<String>,
    /// Levels to list (1 = the children only).
    pub depth: u32,
    /// Stop after this many nodes (the answer says it did).
    pub limit: usize,
}

impl Default for BrowseRequest {
    fn default() -> Self {
        Self { parent: None, depth: 1, limit: BROWSE_LIMIT }
    }
}

/// The most nodes one browse answers with unless the caller asks for fewer.
pub const BROWSE_LIMIT: usize = 5000;
/// The deepest tree one browse lists.
pub const BROWSE_MAX_DEPTH: u32 = 8;

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct BrowseResult {
    pub nodes: Vec<BrowseNode>,
    /// More nodes exist than `limit` allowed.
    pub truncated: bool,
    /// Things worth telling the operator (nodes left out and why).
    pub notes: Vec<String>,
}

/// Keeps a browse inside its `limit`.
#[derive(Debug)]
pub struct BrowseSink {
    limit: usize,
    pub result: BrowseResult,
}

impl BrowseSink {
    pub fn new(limit: usize) -> Self {
        Self { limit: limit.max(1), result: BrowseResult::default() }
    }

    /// `false` once the limit is reached (the node is not added and the result is marked truncated).
    pub fn push(&mut self, node: BrowseNode) -> bool {
        if self.result.nodes.len() >= self.limit {
            self.result.truncated = true;
            return false;
        }
        self.result.nodes.push(node);
        true
    }

    pub fn full(&self) -> bool {
        self.result.nodes.len() >= self.limit
    }

    pub fn note(&mut self, text: impl Into<String>) {
        let text = text.into();
        if !self.result.notes.contains(&text) {
            self.result.notes.push(text);
        }
    }
}

pub type ReadResult = Result<HashMap<String, TagValue>, DriverError>;

/// The subscribed blocks of one rate group ([`Block::subscribed`]).
#[derive(Debug, Clone)]
pub struct SubscribeGroup {
    /// The group's scan rate: how often the tags would be read if they were polled (a driver uses it as the
    /// sampling interval).
    pub rate_ms: i64,
    pub blocks: Vec<BlockRef>,
}

/// What the worker asks a driver to subscribe to after a connect: every block of the device's plan that says
/// [`Block::subscribed`], by rate group. Empty for a driver that only [`Driver::pushes`].
#[derive(Debug, Clone, Default)]
pub struct SubscribeRequest {
    pub groups: Vec<SubscribeGroup>,
}

impl SubscribeRequest {
    pub fn tags(&self) -> impl Iterator<Item = &String> {
        self.groups.iter().flat_map(|g| g.blocks.iter().flat_map(|b| b.tags().iter()))
    }
}

/// What a driver answers to [`Driver::subscribe`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Subscribed {
    /// Tags of the request the device will not report by subscription, with the reason (the server refused
    /// the monitored item, the object has no COV support). The worker polls them at their scan rate instead
    /// and reports them. Every other tag of the request is delivered through the sink from now on.
    pub refused: BTreeMap<String, String>,
    /// The longest silence of a live subscription: the driver calls [`PushSink::alive`] (or pushes) at
    /// least this often while the subscription works. After a longer silence the worker treats the
    /// subscription as dead and connects again. `None` = the driver has no keep-alive; the worker then
    /// relies on [`Driver::connected`] and [`PushSink::lost`].
    pub keepalive: Option<Duration>,
    /// When the subscription next needs the wire for work of its own (renewing a lifetime, a check poll): the
    /// worker then calls [`Driver::service`] under the channel's wire lock, between scans and never overlapping
    /// one (D-492). `None` = this subscription needs none, and `service` is never called; a driver that does not
    /// say pays nothing.
    pub service_in: Option<Duration>,
}

#[async_trait]
pub trait Driver: Send {
    fn name(&self) -> &'static str;

    /// Pure: parse addresses and merge tags into wire blocks.
    fn plan(&self, tags: &[&Tag]) -> Plan;

    /// True while the driver believes its connection is usable.
    fn connected(&self) -> bool {
        false
    }

    /// True if `connected()` is meaningful: a driver that overrides `connected()` overrides this too. The
    /// worker then reopens a closed connection before the first attempt of a block.
    fn reports_connection(&self) -> bool {
        false
    }

    /// True when a tag's `source_ts` may be the device's own time of change (DNP3 events, an OPC UA server's
    /// SourceTimestamp), which says nothing about when the value was last read: the worker then counts "no good read
    /// within 3 x the rate" (ADR-0006) from the time of the read instead of from `source_ts`.
    fn stale_by_read_time(&self) -> bool {
        false
    }

    /// Outer time budget for `connect()`, or None for the core's per-call safety net.
    fn connect_timeout(&self) -> Option<Duration> {
        None
    }

    /// The network address the live connection goes to, for the log (D-781). `None` when there is no connection or it is
    /// not over a network.
    fn peer_address(&self) -> Option<std::net::SocketAddr> {
        None
    }

    /// One connect attempt. `ConnectionLost` on failure.
    async fn connect(&mut self) -> Result<(), DriverError> {
        Err(DriverError::NotImplemented(format!("{}: connect() not implemented yet", self.name())))
    }

    /// Idempotent, never fails.
    async fn close(&mut self) {}

    /// One attempt to read one block: a `TagValue` for every name in `block.tags()`.
    async fn read(&mut self, block: &dyn Block) -> ReadResult;

    /// True when [`Driver::read_many`] packs several blocks into fewer wire requests than
    /// one `read` per block (S7 multi-item read var). The worker then reads a cycle's blocks
    /// with one `read_many` call first, and re-reads only the blocks that did not come back
    /// good through the single-block path, which keeps the retry, reconnect and
    /// error-classification rules in one place.
    fn supports_batch(&self) -> bool {
        false
    }

    /// Read several blocks of this device, one result per block, in order. The default is one
    /// `read` per block. Read-only like `read`: the trait has no write method (ADR-0008; RFC 0002 §10 puts
    /// writes in a separate `Writer` capability behind the `writes` feature, never in this trait).
    async fn read_many(&mut self, blocks: &[&dyn Block]) -> Vec<ReadResult> {
        let mut out = Vec::with_capacity(blocks.len());
        for b in blocks {
            out.push(self.read(*b).await);
        }
        out
    }

    /// True when this driver delivers values between scans without a subscribed block (unsolicited data:
    /// SNMP traps, DNP3 unsolicited responses, several events of a point in one reply). Its tags are still
    /// polled; the worker calls [`Driver::subscribe`] with an empty request so the driver gets its sink.
    fn pushes(&self) -> bool {
        false
    }

    /// Start delivering values between scans. Called by the worker after every successful `connect()` of a
    /// device it polls, when the plan has blocks that say [`Block::subscribed`] or the driver says
    /// [`Driver::pushes`]; never for any other driver. It runs under the channel's wire lock like every
    /// request the engine sends, within the connect budget plus one request budget per subscribed block.
    ///
    /// The driver subscribes to the tags of `request` (a read-side service only: OPC UA monitored items,
    /// BACnet SubscribeCOV, ADS AddDeviceNotification) and keeps `sink`. From then on it hands every value the
    /// device reports to [`PushSink::push`], from whatever task receives it, without waiting for a scan. It
    /// must deliver the current value of every tag it accepted soon after this call: protocols send an
    /// initial notification, and a driver whose protocol does not reads once and pushes. `close()` ends the
    /// subscription and every task that feeds the sink.
    ///
    /// `Ok`: see [`Subscribed`]. `Err(ConnectionLost | Comm | Other)`: the connection is not usable, the
    /// worker closes it and connects again with backoff. `Err(NotImplemented)`: every tag is polled.
    /// The default is "no push": nothing is subscribed and the sink is dropped.
    async fn subscribe(&mut self, request: &SubscribeRequest, sink: PushSink) -> Result<Subscribed, DriverError> {
        let _ = sink;
        Ok(Subscribed {
            refused: request.tags().map(|t| (t.clone(), "the driver has no subscriptions".to_string())).collect(),
            keepalive: None,
            service_in: None,
        })
    }

    /// Wire work a live subscription needs between scans: BACnet COV renewals and the check read of an object
    /// that has been quiet, a DNP3 integrity or event poll, an ADS notification that has to be added again.
    /// Called by the worker when the time the driver asked for ([`Subscribed::service_in`], then the answer of
    /// the last call) has come, never before a `subscribe` of this connection and never after it ended. It runs
    /// in the device's poll task, so it never overlaps a scan of the device, and under the channel's wire lock,
    /// so it never overlaps a request of another device of the channel (D-015); the worker alternates it with
    /// due scans, so neither starves the other. Bounded by the same budget as `subscribe`; do a bounded amount
    /// of work per call and ask to be called again at once for the rest.
    ///
    /// It is a read-side call like `read`: it has the means the driver has, and the trait has no write. Values
    /// found go to the sink ([`PushSink::push`]), and a successful call is a sign of life ([`PushSink::alive`]).
    ///
    /// `Ok(Some(d))`: call again in `d` (at least 10 ms). `Ok(None)`: nothing more is due until the next
    /// `subscribe`. `Err`: the subscription is not usable: the worker closes the connection and connects and
    /// subscribes again, with the usual backoff, as after a lost connection on a read.
    async fn service(&mut self) -> Result<Option<Duration>, DriverError> {
        Ok(None)
    }

    /// The write capability of this driver (RFC 0002 §10), only in a build with the `writes` feature. `None` = the
    /// driver cannot write. Nothing here can send a frame: a write needs a `Writer` and a `WriteFrame`, and a frame
    /// is built only by the pipeline.
    #[cfg(feature = "writes")]
    fn as_writer(&mut self) -> Option<&mut dyn crate::writes::Writer> {
        None
    }

    /// List the device's address space (a PLC's tag list, an OPC UA server's nodes) so tags can be generated
    /// from it. Read and list services only (ADR-0008); it needs a connected driver and sends nothing that
    /// changes the device. The default says the protocol has no browse service: a driver that has one
    /// overrides this, and one that does not overrides it with the reason.
    async fn browse(&mut self, _request: &BrowseRequest) -> Result<BrowseResult, DriverError> {
        Err(DriverError::NotImplemented(format!("{}: this driver has no browse service", self.name())))
    }

    /// Vendor/model/firmware if the device reports it; empty otherwise. Never fails.
    async fn identity(&mut self) -> Map<String, Json> {
        Map::new()
    }
}

/// Builds the driver for a device (no I/O). `Err` = the device cannot be planned or read
/// (unknown driver, driver not implemented, bad params).
pub type DriverFactory = Arc<dyn Fn(&Device) -> Result<Box<dyn Driver>, String> + Send + Sync>;
