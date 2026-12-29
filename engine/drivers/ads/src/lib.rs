//! Beckhoff TwinCAT ADS driver (ADS over TCP, AMS port 48898), a native Rust codec (ADR-0020, D-380).
//! A tag is a PLC variable by name (`MAIN.nCounter`, `GVL.Pumps[2].rSpeed`), a place in memory by index group and
//! offset (`0x4020:16`), or a PLC absolute address (`%MW10`).
//!
//! Read-only (ADR-0008): the codec can encode five requests: ReadDeviceInfo, Read, ReadState and, since D-497, the two that
//! make and remove a device notification on the router (AddDeviceNotification, DeleteDeviceNotification), which change no
//! PLC variable. There is no Write, no WriteControl and no ReadWrite in it, so the driver cannot send one;
//! `tests/read_only.rs` checks exactly that boundary, and the simulator and the engine tests count what reaches the device.
//!
//! With `update_mode: subscribe` (D-497) the device is on the engine's push path: one notification per notified place
//! (on change, with a cycle time and a maximum delay), the PLC's samples decoded by the function a Read uses and
//! delivered with the PLC's own time; a tag the PLC refuses or that is too large stays polled. `notify.rs`.
//!
//! - Names are resolved from the symbol table the PLC uploads (index groups 0xF00B and 0xF00E, plain Reads); no symbol
//!   handle (a ReadWrite) is made. The table is uploaded when the first symbol is read, again when the PLC's symbol
//!   version changes (checked every `symbol_check_s`) and when a Read says the place no longer exists.
//! - Variables of one index group close to each other are read with one Read (`max_gap`, `max_read_bytes`).
//! - A request without an answer closes the connection; the worker reconnects.
//! - The PLC must have a route for this client's AMS NetId (`params.source_net_id`); there is no password.

pub mod address;
pub mod browse;
pub mod codec;
pub mod conn;
pub mod notify;
pub mod params;
pub mod plan;
mod subscribe;
pub mod symbols;
pub mod value;

use opentag_core::net;

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Map, Value as Json};
use tracing::{debug, info};

use opentag_core::config::arrays::{element_count, tag_dims};
use opentag_core::config::{DType, Device, Tag};
use opentag_core::decode::{tag_values, DecodeError};
use opentag_core::device_time::DeviceZone;
use opentag_core::driver::{
    Block, BlockRef, BrowseRequest, BrowseResult, Driver, DriverError, Plan, PushSink, ReadResult, SubscribeRequest,
    Subscribed,
};
use opentag_core::value::{now_utc, Quality, Value};

pub use address::{parse_ads_address, AddressError, AdsAddress, Reason};
pub use params::AdsParams;
pub use plan::{plan_work, Work};

use codec::{AmsAddr, Answer, Refusal, Request};
use conn::{Conn, ConnError};
use plan::{Span, SymbolTag};
use symbols::{Kind, Place, ResolveError, SymbolTable};

/// The ADS router's TCP port.
pub const DEFAULT_PORT: u16 = 48898;

#[derive(Debug)]
pub struct AdsBlock {
    pub work: Work,
    tags: Vec<String>,
    /// `update_mode: subscribe`: the tags are delivered by device notifications (D-497).
    subscribed: bool,
}

impl Block for AdsBlock {
    fn tags(&self) -> &[String] {
        &self.tags
    }

    fn describe(&self) -> String {
        if self.subscribed {
            format!("device notifications on change ({} tags); {}", self.tags.len(), self.work.describe())
        } else {
            self.work.describe()
        }
    }

    /// A subscribed block sends nothing per scan.
    fn wire_requests(&self) -> usize {
        if self.subscribed {
            0
        } else {
            self.work.wire_requests()
        }
    }

    fn subscribed(&self) -> bool {
        self.subscribed
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Why an array tag (D-472) cannot be read at this address with this dtype, when it cannot. An array is a whole
/// array variable, found by its symbol name: only the symbol table says how many elements it has and how wide.
fn array_refusal(address: &AdsAddress, dtype: DType, dims: &[u32]) -> Option<String> {
    if !matches!(address.target, address::Target::Symbol { .. }) {
        return Some(format!(
            "array {dims:?}: an array is read from an array variable by its symbol name, not from an index group \
             or an absolute address"
        ));
    }
    if address.bit.is_some() {
        return Some(format!("array {dims:?}: a bit is a single value"));
    }
    (dtype == DType::Date).then(|| format!("array {dims:?}: an array of dates is not read; address one element"))
}

pub fn plan_tags<'a>(p: &AdsParams, tags: impl IntoIterator<Item = &'a Tag>) -> Plan {
    let mut parsed = Vec::new();
    let mut invalid = BTreeMap::new();
    let mut shapes: HashMap<String, Vec<u32>> = HashMap::new();
    for tag in tags {
        if !tag.enabled {
            continue;
        }
        let dims = match tag_dims("ads", tag) {
            Ok(d) => d,
            Err(e) => {
                invalid.insert(tag.name.clone(), e);
                continue;
            }
        };
        match parse_ads_address(&tag.address) {
            Ok(a) => {
                if let Some(dims) = dims {
                    if let Some(why) = array_refusal(&a, tag.dtype, &dims) {
                        invalid.insert(tag.name.clone(), format!("{}: {why}", a.text()));
                        continue;
                    }
                    shapes.insert(tag.name.clone(), dims);
                }
                parsed.push((tag.name.clone(), a, tag.dtype));
            }
            Err(e) => {
                invalid.insert(tag.name.clone(), e.message);
            }
        }
    }
    let (mut work, bad) = plan_work(&parsed, p);
    invalid.extend(bad);
    for w in &mut work {
        if let Work::Symbols(symbols) = w {
            for s in symbols {
                s.dims = shapes.get(&s.tag).cloned();
            }
        }
    }
    let blocks = work
        .into_iter()
        .map(|work| {
            let tags = work.tag_names();
            std::sync::Arc::new(AdsBlock { work, tags, subscribed: p.subscribe }) as BlockRef
        })
        .collect();
    Plan { blocks, invalid }
}

/// The Read of a whole array variable for an array tag and the ADS data type of its elements, or why the variable
/// is not what the tag says. The tag declares the variable's own shape: the element count of each dimension.
fn array_want(table: &SymbolTable, s: &SymbolTag, place: &Place, max_read: usize) -> Result<(plan::Want, u32), String> {
    let dims = s.dims.as_deref().unwrap_or(&[]);
    if !matches!(table.kind(place), Kind::Array) {
        return Err(format!("{} ({}) is not an array: the tag says array {dims:?}", s.text, place.type_name));
    }
    let own: Vec<u32> = place.dims.iter().map(|d| d.count).collect();
    if own != dims {
        return Err(format!(
            "{} is {}, an array {own:?}: the tag says array {dims:?} (declare the variable's own shape, or address \
             one element)",
            s.text, place.type_name
        ));
    }
    let first: Vec<i64> = place.dims.iter().map(|d| i64::from(d.lower)).collect();
    let element = table.element(place, &first).map_err(|e| match e {
        ResolveError::Invalid(m) | ResolveError::NotFound(m) => m,
        ResolveError::NeedTypes => "the device has no data type table".to_string(),
    })?;
    let Kind::Value(base) = table.kind(&element) else {
        return Err(format!(
            "{}: its elements ({}) are not plain values: address a member of one element",
            s.text, element.type_name
        ));
    };
    if element.size == 0 || u64::from(element.size) * element_count(dims) != u64::from(place.size) {
        return Err(format!("{}: {} bytes do not hold {} elements", s.text, place.size, element_count(dims)));
    }
    if place.size as usize > max_read {
        return Err(format!("{}: {} bytes are more than params.max_read_bytes ({max_read})", s.text, place.size));
    }
    Ok((s.want(place), base))
}

/// How a failed Read of the PLC turns into a tag's quality: an address the device does not have is a configuration
/// problem, anything else a communication problem.
pub fn quality_of_code(code: u32) -> Quality {
    match code {
        0x702 | 0x703 | 0x704 | 0x705 | 0x706 | 0x70B | 0x70C | 0x710 | 0x711 | 0x721 | 0x722 | 0x723 => {
            Quality::BadConfig
        }
        _ => Quality::BadComm,
    }
}

fn refused(code: u32) -> DecodeError {
    DecodeError::new(quality_of_code(code), codec::error_text(code))
}

/// Codes that say the symbol table the driver holds may be out of date.
fn stale_table(code: u32) -> bool {
    matches!(code, 0x702 | 0x703 | 0x705 | 0x710 | 0x711 | 0x722)
}

/// What looking symbols up in the table gives: the places, the ADS base type of each tag, and the tags that cannot be
/// read with the reason (all of them for the configuration to put right).
#[derive(Default)]
pub(crate) struct Resolved {
    pub wants: Vec<plan::Want>,
    pub bases: HashMap<String, u32>,
    pub failed: Vec<(String, String)>,
}

/// The tags of a read, each with its value or why it has none.
type Values = Vec<(String, Result<Value, DecodeError>)>;

/// A Read that failed in a way that is the device's answer, not the connection's.
enum Asked {
    Data(Vec<u8>),
    Code(u32),
}

/// What a tag reads from the bytes of its place: the one decoder of a polled Read and of a notification's sample
/// (D-497), so a value has the same type, scaling input and quality whichever way it arrived.
pub(crate) fn slice_value(
    zone: &DeviceZone,
    s: &plan::Slice,
    bytes: &[u8],
    base: Option<u32>,
) -> Result<Value, DecodeError> {
    let bytes = bytes.get(s.at..s.at + s.len).ok_or("the device sent fewer bytes")?;
    if let Some(dims) = &s.dims {
        // an array variable found in the symbol table: its elements are of the table's data type
        let base = base.ok_or_else(|| DecodeError::new(Quality::BadConfig, "an array is read by symbol name"))?;
        return value::array_of(bytes, base, s.dtype, dims);
    }
    if s.dtype == DType::Date {
        // only DT, DATE, LDT and LDATE symbols get here (D-470)
        return value::date_of(bytes, zone);
    }
    let raw = match base {
        Some(base) => value::raw_of_base(base, bytes),
        // a bit of the byte at an index group address: the byte is a number
        None if s.dtype == DType::Bool && s.bit.is_some() => value::raw_of_dtype(DType::Uint8, bytes),
        None => value::raw_of_dtype(s.dtype, bytes),
    }?;
    value::decode(&raw, s.dtype, s.bit)
}

pub struct AdsDriver {
    pub(crate) device: Device,
    pub params: AdsParams,
    pub(crate) conn: Option<Conn>,
    pub(crate) table: Option<SymbolTable>,
    /// The symbol version when the table was read, and when it was last looked at.
    version: Option<u8>,
    checked: Option<Instant>,
    /// The device notifications of `update_mode: subscribe` (D-497).
    sub: Option<subscribe::Sub>,
}

impl AdsDriver {
    /// Refuses bad params, so the device is refused when it is planned.
    pub fn new(device: &Device) -> Result<Self, String> {
        Ok(Self {
            params: AdsParams::from_device(device)?,
            device: device.clone(),
            conn: None,
            table: None,
            version: None,
            checked: None,
            sub: None,
        })
    }

    pub fn plan_tags<'a>(&self, tags: impl IntoIterator<Item = &'a Tag>) -> Plan {
        plan_tags(&self.params, tags)
    }

    pub(crate) fn timeout(&self) -> Duration {
        Duration::from_millis(self.device.timeout_ms.max(1) as u64)
    }

    pub(crate) fn where_(&self) -> String {
        format!("{} (ads {}:{})", self.device.id, self.device.host, self.device.port)
    }

    fn lost(&mut self, what: &str, why: String) -> DriverError {
        self.conn = None;
        self.table = None;
        self.sub = None;
        DriverError::ConnectionLost(format!("{} {what}: {why}", self.where_()))
    }

    /// One request. A refusal by the device comes back as `Ok(Err(code))` for the caller to judge; a failure of the
    /// connection is the error.
    async fn ask(&mut self, request: Request, what: &str) -> Result<Result<Answer, u32>, DriverError> {
        let Some(conn) = self.conn.as_mut() else {
            return Err(DriverError::ConnectionLost(format!("{}: not connected", self.where_())));
        };
        match conn.request(&request).await {
            Ok(a) => Ok(Ok(a)),
            Err(ConnError::Refused(Refusal::Ads(code))) => Ok(Err(code)),
            Err(ConnError::Refused(Refusal::Ams(code))) => Err(DriverError::Comm(format!(
                "{} {what}: the router refused: {}",
                self.where_(),
                codec::error_text(code)
            ))),
            Err(ConnError::Refused(Refusal::Malformed(m)) | ConnError::Bad(m)) => {
                Err(DriverError::Comm(format!("{} {what}: bad answer: {m}", self.where_())))
            }
            Err(ConnError::Timeout) => {
                let ms = self.device.timeout_ms;
                Err(self.lost(what, format!("no answer within {ms} ms; the connection is closed")))
            }
            Err(ConnError::Lost(e)) => Err(self.lost(what, e)),
        }
    }

    pub(crate) async fn read_bytes(
        &mut self,
        group: u32,
        offset: u32,
        length: u32,
        what: &str,
    ) -> Result<Asked, DriverError> {
        match self.ask(Request::Read { group, offset, length }, what).await? {
            Ok(Answer::Read(d)) => Ok(Asked::Data(d)),
            Ok(other) => Err(DriverError::Comm(format!("{}: {what}: unexpected answer {other:?}", self.where_()))),
            Err(code) => Ok(Asked::Code(code)),
        }
    }

    /// The whole table `group` serves, `length` bytes from offset 0, as one Read.
    async fn upload(&mut self, group: u32, length: u32, what: &str) -> Result<Vec<u8>, DriverError> {
        if length as usize > self.params.max_upload_bytes {
            return Err(DriverError::BlockConfig(format!(
                "{}: the {what} has {length} bytes, more than params.max_upload_bytes ({})",
                self.where_(),
                self.params.max_upload_bytes
            )));
        }
        if length == 0 {
            return Ok(Vec::new());
        }
        match self.read_bytes(group, 0, length, what).await? {
            Asked::Data(d) if d.len() == length as usize => Ok(d),
            Asked::Data(d) => Err(DriverError::Comm(format!(
                "{}: {what}: the device sent {} of {length} bytes",
                self.where_(),
                d.len()
            ))),
            Asked::Code(code) => {
                Err(DriverError::BlockConfig(format!("{}: {what}: {}", self.where_(), codec::error_text(code))))
            }
        }
    }

    /// The sizes of the two tables.
    async fn upload_info(&mut self) -> Result<(u32, u32, u32, u32), DriverError> {
        match self.read_bytes(codec::index::SYMBOL_UPLOAD_INFO2, 0, 24, "symbol upload info").await? {
            Asked::Data(d) => symbols::parse_upload_info(&d)
                .map_err(|e| DriverError::Comm(format!("{}: symbol upload info: {e}", self.where_()))),
            Asked::Code(code) => Err(DriverError::BlockConfig(format!(
                "{}: the device has no symbol table to upload ({}): address the tags by index group and offset",
                self.where_(),
                codec::error_text(code)
            ))),
        }
    }

    /// Load the symbol table (and the data types when `types`), when it is not there.
    pub(crate) async fn load_table(&mut self, types: bool) -> Result<(), DriverError> {
        if self.table.is_none() {
            let (count, sym_bytes, _, _) = self.upload_info().await?;
            let data = self.upload(codec::index::SYMBOL_UPLOAD, sym_bytes, "symbol table").await?;
            let max = (count as usize).max(sym_bytes as usize / 30 + 1);
            let list = symbols::parse_symbols(&data, max)
                .map_err(|e| DriverError::Comm(format!("{}: symbol table: {e}", self.where_())))?;
            info!(device = %self.device.id, symbols = list.len(), "ads.symbols");
            self.table = Some(SymbolTable::new(list));
            self.version = self.symbol_version().await;
            self.checked = Some(Instant::now());
        }
        if types && !self.table.as_ref().is_some_and(SymbolTable::has_types) {
            let (_, _, count, type_bytes) = self.upload_info().await?;
            let data = self.upload(codec::index::DATATYPE_UPLOAD, type_bytes, "data type table").await?;
            let max = (count as usize).max(type_bytes as usize / 42 + 1);
            let list = symbols::parse_types(&data, max)
                .map_err(|e| DriverError::Comm(format!("{}: data type table: {e}", self.where_())))?;
            info!(device = %self.device.id, types = list.len(), "ads.types");
            if let Some(t) = self.table.as_mut() {
                t.set_types(list);
            }
        }
        Ok(())
    }

    /// The PLC's symbol version byte; `None` when it does not say.
    async fn symbol_version(&mut self) -> Option<u8> {
        match self.read_bytes(codec::index::SYMBOL_VERSION, 0, 1, "symbol version").await {
            Ok(Asked::Data(d)) => d.first().copied(),
            _ => None,
        }
    }

    /// Drop the table when the PLC says its symbols changed.
    async fn check_version(&mut self) {
        let every = self.params.symbol_check_s;
        if every == 0 || self.table.is_none() {
            return;
        }
        if self.checked.is_some_and(|t| t.elapsed() < Duration::from_secs(every)) {
            return;
        }
        self.checked = Some(Instant::now());
        if let (Some(now), Some(then)) = (self.symbol_version().await, self.version) {
            if now != then {
                info!(device = %self.device.id, "ads.symbols_changed; the symbol table is read again");
                self.table = None;
            }
        }
    }

    /// Read the spans; when a merged Read is refused, ask for its parts one by one so one bad address does not take its
    /// neighbours with it. True when an answer says that the symbol table may be out of date.
    async fn read_spans(
        &mut self,
        spans: &[Span],
        bases: &HashMap<String, u32>,
        what: &str,
        out: &mut Values,
    ) -> Result<bool, DriverError> {
        let base = |s: &plan::Slice| bases.get(&s.tag).copied();
        let mut stale = false;
        for span in spans {
            match self.read_bytes(span.group, span.offset, span.length, what).await? {
                Asked::Data(d) => {
                    let value = |s: &plan::Slice| slice_value(&self.params.zone, s, &d, base(s));
                    out.extend(span.slices.iter().map(|s| (s.tag.clone(), value(s))));
                }
                Asked::Code(code) if span.slices.len() > 1 => {
                    debug!(code, "ads.read_refused");
                    for s in &span.slices {
                        let alone = plan::Slice { at: 0, ..s.clone() };
                        let value =
                            match self.read_bytes(span.group, span.offset + s.at as u32, s.len as u32, what).await? {
                                Asked::Data(d) => slice_value(&self.params.zone, &alone, &d, base(s)),
                                Asked::Code(c) => {
                                    stale |= stale_table(c);
                                    Err(refused(c))
                                }
                            };
                        out.push((alone.tag, value));
                    }
                }
                Asked::Code(code) => {
                    stale |= stale_table(code);
                    out.extend(span.slices.iter().map(|s| (s.tag.clone(), Err(refused(code)))));
                }
            }
        }
        Ok(stale)
    }

    /// Look the symbols up in the table (loading it, and the data types when a tag needs them): the places to read, the
    /// ADS base type of each, and the tags that cannot be read with the reason.
    /// Shared by the polled Read and by the notifications (D-497), so a symbol is resolved one way.
    async fn resolve_symbols(&mut self, syms: &[SymbolTag]) -> Result<Resolved, DriverError> {
        let mut res = Resolved::default();
        match self.load_table(false).await {
            Ok(()) => {}
            Err(DriverError::BlockConfig(m)) => {
                res.failed.extend(syms.iter().map(|s| (s.tag.clone(), m.clone())));
                return Ok(res);
            }
            Err(e) => return Err(e),
        }
        // an array's shape and element type are in the data type table
        if self.table.as_ref().is_some_and(|t| syms.iter().any(|s| s.dims.is_some() || t.needs_types(&s.parts))) {
            match self.load_table(true).await {
                Ok(()) => {}
                Err(DriverError::BlockConfig(m)) => {
                    // a device that has symbols and no data types: plain variables still read
                    debug!(reason = %m, "ads.no_data_types");
                    if let Some(t) = self.table.as_mut() {
                        t.set_types(Vec::new());
                    }
                }
                Err(e) => return Err(e),
            }
        }
        let table = self.table.as_ref().expect("loaded above");
        let max_read = self.params.max_read_bytes;
        for s in syms {
            let mut fail = |why: String| res.failed.push((s.tag.clone(), why));
            match table.resolve(&s.parts) {
                Err(ResolveError::NotFound(n)) => fail(format!("symbol {n} not found")),
                Err(ResolveError::Invalid(m)) => fail(m),
                Err(ResolveError::NeedTypes) => fail("the device has no data type table".to_string()),
                Ok(place) if s.dims.is_some() => match array_want(table, s, &place, max_read) {
                    Ok((want, base)) => {
                        res.bases.insert(s.tag.clone(), base);
                        res.wants.push(want);
                    }
                    Err(why) => fail(why),
                },
                Ok(place) if s.dtype == DType::Date => {
                    // a DT is a 4-byte count whatever base type the device reports for it
                    if value::date_units(&place.type_name).is_some()
                        && place.dims.is_empty()
                        && matches!(place.size, 4 | 8)
                    {
                        res.wants.push(s.want(&place));
                    } else {
                        fail(format!(
                            "{} is a {}, not a DT, DATE, LDT or LDATE: dtype date reads only those",
                            s.text, place.type_name
                        ));
                    }
                }
                Ok(place) => match table.kind(&place) {
                    Kind::Value(base) => {
                        res.bases.insert(s.tag.clone(), base);
                        res.wants.push(s.want(&place));
                    }
                    Kind::Structure => {
                        fail(format!("{} is a structure ({}): address one of its members", s.text, place.type_name))
                    }
                    Kind::Array => fail(format!(
                        "{} is an array ({}): address one element, or make the tag an array of {:?}",
                        s.text,
                        place.type_name,
                        place.dims.iter().map(|d| d.count).collect::<Vec<_>>()
                    )),
                    Kind::Unreadable => {
                        fail(format!("{} ({}) is not a plain value this driver reads", s.text, place.type_name))
                    }
                },
            }
        }
        Ok(res)
    }

    async fn read_symbols(&mut self, syms: &[SymbolTag], out: &mut Values) -> Result<(), DriverError> {
        self.check_version().await;
        let Resolved { wants, bases, failed } = self.resolve_symbols(syms).await?;
        out.extend(failed.into_iter().map(|(tag, why)| (tag, Err(DecodeError::new(Quality::BadConfig, why)))));
        let spans = plan::merge(wants, self.params.max_gap, self.params.max_read_bytes);
        let stale = self.read_spans(&spans, &bases, "read symbols", out).await?;
        if stale {
            info!(device = %self.device.id, "ads: a Read found the symbol table out of date; it is read again");
            self.table = None;
        }
        Ok(())
    }
}

#[async_trait]
impl Driver for AdsDriver {
    fn name(&self) -> &'static str {
        "ads"
    }

    fn plan(&self, tags: &[&Tag]) -> Plan {
        self.plan_tags(tags.iter().copied())
    }

    fn connected(&self) -> bool {
        self.conn.as_ref().is_some_and(Conn::is_open)
    }

    /// A notification's time is the PLC's own, which says nothing about when the value was last read (D-460).
    fn stale_by_read_time(&self) -> bool {
        self.params.subscribe
    }

    fn reports_connection(&self) -> bool {
        true
    }

    /// The socket and the probe.
    fn connect_timeout(&self) -> Option<Duration> {
        Some(self.timeout() * 3 + Duration::from_secs(1))
    }

    fn peer_address(&self) -> Option<std::net::SocketAddr> {
        self.conn.as_ref().map(|c| c.peer)
    }

    async fn connect(&mut self) -> Result<(), DriverError> {
        self.close().await;
        let w = self.where_();
        let target_net = self
            .params
            .target_net_id(&self.device.host)
            .map_err(|e| DriverError::ConnectionLost(format!("{w}: {e}")))?;
        let target = AmsAddr { net_id: target_net, port: self.params.ams_port };
        let port = u16::try_from(self.device.port).unwrap_or(DEFAULT_PORT);
        let frame_limit = self.params.max_upload_bytes + 4096;
        let bind = net::bind_address(&self.device.params)
            .map_err(|e| DriverError::ConnectionLost(format!("{}: {e}", self.where_())))?;
        let conn = Conn::open(
            &self.device.host,
            port,
            bind,
            target,
            self.params.source_net_id,
            self.params.source_port,
            self.timeout(),
            frame_limit,
        )
        .await
        .map_err(|e| {
            DriverError::ConnectionLost(match e {
                ConnError::Timeout => format!("{w} connect: no answer within {} ms", self.device.timeout_ms),
                ConnError::Lost(e) | ConnError::Bad(e) => format!("{w} connect: {e}"),
                ConnError::Refused(r) => format!("{w} connect: {r:?}"),
            })
        })?;
        self.conn = Some(conn);
        // TCP connects to a router; ask the device for its info to learn that the route and the port are right
        match self.ask(Request::ReadDeviceInfo, "connect").await {
            Ok(Ok(_)) => {
                debug!(device = %self.device.id, target = %target.net_id, port = target.port, "ads.connect");
                Ok(())
            }
            Ok(Err(code)) => {
                self.conn = None;
                Err(DriverError::ConnectionLost(format!("{w} connect: {}", codec::error_text(code))))
            }
            Err(e) => {
                self.conn = None;
                let hint = match &e {
                    DriverError::Comm(m) if m.contains("target machine not found") => {
                        let src =
                            self.params.source_net_id.map_or("the client's AMS NetId".to_string(), |n| n.to_string());
                        format!(" (add a route for {src} to the PLC's route table, or set params.source_net_id to one it has)")
                    }
                    _ => String::new(),
                };
                Err(DriverError::ConnectionLost(format!("{}{hint}", e)))
            }
        }
    }

    async fn close(&mut self) {
        self.end_subscription().await;
        self.table = None;
        self.version = None;
        self.checked = None;
        if self.conn.take().is_some() {
            debug!(device = %self.device.id, "ads.close");
        }
    }

    async fn read(&mut self, block: &dyn Block) -> ReadResult {
        let Some(block) = block.as_any().downcast_ref::<AdsBlock>() else {
            return Err(DriverError::Other("ads cannot read a non-ADS block".into()));
        };
        if self.conn.is_none() {
            return Err(DriverError::ConnectionLost(format!("{}: not connected", self.where_())));
        }
        let what = block.work.describe();
        let mut out = Vec::with_capacity(block.tags.len());
        let ts = now_utc();
        match &block.work {
            Work::Spans(spans) => {
                self.read_spans(spans, &HashMap::new(), &what, &mut out).await?;
            }
            Work::Symbols(syms) => self.read_symbols(syms, &mut out).await?,
        }
        Ok(tag_values(out, ts, |tag, e| {
            debug!(device = %self.device.id, %tag, reason = %e, quality = e.quality.as_str(), "ads.read");
        }))
    }

    /// `update_mode: subscribe` (D-497): one notification for each notified place, the current values, then every change
    /// as the PLC reports it. `subscribe.rs`.
    async fn subscribe(&mut self, request: &SubscribeRequest, sink: PushSink) -> Result<Subscribed, DriverError> {
        self.subscribe_to(request, sink).await
    }

    /// The subscription's wire work (D-497): keep-alive, symbol version, check read. `subscribe.rs`.
    async fn service(&mut self) -> Result<Option<Duration>, DriverError> {
        self.service_subscription().await
    }

    /// List the PLC's variables from its symbol table (browse.rs).
    async fn browse(&mut self, request: &BrowseRequest) -> Result<BrowseResult, DriverError> {
        self.browse_tree(request).await
    }

    /// The device's name and version, its ADS state. Empty when not connected; never fails.
    async fn identity(&mut self) -> Map<String, Json> {
        let mut out = Map::new();
        if self.conn.is_none() {
            return out;
        }
        if let Ok(Ok(Answer::DeviceInfo(i))) = self.ask(Request::ReadDeviceInfo, "identity").await {
            out.insert("vendor".into(), Json::from("Beckhoff"));
            if !i.name.is_empty() {
                out.insert("model".into(), Json::from(i.name.clone()));
            }
            out.insert("firmware".into(), Json::from(i.version()));
        }
        if let Ok(Ok(Answer::State { ads, device })) = self.ask(Request::ReadState, "identity").await {
            out.insert("ads_state".into(), Json::from(codec::state_name(ads)));
            out.insert("device_state".into(), Json::from(device));
        }
        if !out.is_empty() {
            out.insert("update_mode".into(), Json::from(if self.params.subscribe { "subscribe" } else { "poll" }));
            if let Some(sub) = &self.sub {
                let c = sub.counts();
                out.insert("notifications".into(), Json::from(c.handles));
                out.insert("notification_samples".into(), Json::from(c.samples));
                out.insert("notifications_unknown_handle".into(), Json::from(c.unknown));
                out.insert("notifications_unreported_changes".into(), Json::from(c.unreported));
            }
            if let Ok(n) = self.params.target_net_id(&self.device.host) {
                out.insert("ams_net_id".into(), Json::from(n.to_string()));
            }
            out.insert("ams_port".into(), Json::from(self.params.ams_port));
            info!(device = %self.device.id, "ads.identity");
        }
        out
    }
}
