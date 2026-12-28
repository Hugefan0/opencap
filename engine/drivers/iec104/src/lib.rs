//! IEC 60870-5-104 controlling station (client) over TCP, a native Rust read subset (ADR-0017): STARTDT, general
//! interrogation, counter interrogation (FRZ = 0), spontaneous and periodic ASDUs, the monitor types with and without
//! CP24/CP56 time tags, the k and w windows and the timers t0 to t3, several common addresses on one connection.
//!
//! Read-only (ADR-0008): the codec's [`opentag_iec104::request::Request`] can frame the two interrogations and the
//! read command and nothing else. No command, no set point, no clock synchronisation, no reset, no parameter.
//! `tests/read_only.rs` fails if the source could.
//!
//! The station pushes: the driver keeps the latest report of every information object and answers a scan from it. A
//! scan sends nothing unless an interrogation is due (at connect, after an end of initialisation, every
//! `gi_interval_s`, and a counter interrogation every `counter_interval_s` when a tag reads a counter).
//!
//! Errors: TCP failures, a t1 that expires, a sequence error, STOPDT from the station and a closed connection ->
//! ConnectionLost; an interrogation nobody answers -> ConnectionLost at connect, Comm later; every common
//! address refused -> BlockConfig; one common address refused -> its tags are `bad_config`; an object the station
//! never reports after a complete interrogation -> `bad_config`; an object of another kind than the address says ->
//! `bad_decode`.

pub mod address;
pub mod browse;
pub mod conn;
pub mod params;
pub mod station;

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value as Json};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use opentag_core::config::{DType, Device, Tag};
use opentag_core::driver::{Block, BlockRef, BrowseRequest, BrowseResult, Driver, DriverError, Plan, ReadResult};
use opentag_core::sync::lock;
use opentag_iec104::asdu::{cot, Family};

pub use address::{parse_address, AddressError, Attribute, Flag, PointAddress, Reason};
pub use params::Iec104Params;
pub use station::{quality_of, Notice, Station};

use conn::{InterrogationError, Kind, Session, Settings};

#[derive(Debug, Clone, PartialEq)]
pub struct Iec104Tag {
    pub name: String,
    pub address: PointAddress,
    pub dtype: DType,
}

/// One scan of the tags of a rate group: their values from what the stations have reported.
#[derive(Debug)]
pub struct Iec104Block {
    pub points: Vec<Iec104Tag>,
    tags: Vec<String>,
}

impl Iec104Block {
    /// The common addresses the block's tags name.
    pub fn common_addresses(&self) -> BTreeSet<u16> {
        self.points.iter().map(|p| p.address.common_address).collect()
    }
}

impl Block for Iec104Block {
    fn tags(&self) -> &[String] {
        &self.tags
    }

    fn describe(&self) -> String {
        let n = self.points.len();
        let c = self.common_addresses().len();
        format!(
            "values pushed by the station, interrogation when due ({n} object tag{}, {c} common address{})",
            if n == 1 { "" } else { "s" },
            if c == 1 { "" } else { "es" }
        )
    }

    fn wire_requests(&self) -> usize {
        // one general interrogation per station at connect
        self.common_addresses().len().max(1)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Parse every address. The station sends everything it has, so one block serves all the tags of the device.
pub fn plan_tags<'a>(tags: impl IntoIterator<Item = &'a Tag>, default_ca: u16) -> Plan {
    let mut points = Vec::new();
    let mut invalid = BTreeMap::new();
    for tag in tags {
        if !tag.enabled {
            continue;
        }
        match parse_address(&tag.address, tag.dtype, default_ca) {
            Ok(address) => points.push(Iec104Tag { name: tag.name.clone(), address, dtype: tag.dtype }),
            Err(e) => {
                invalid.insert(tag.name.clone(), e.message);
            }
        }
    }
    let blocks = if points.is_empty() {
        Vec::new()
    } else {
        let mut tags: Vec<String> = points.iter().map(|p| p.name.clone()).collect();
        tags.sort();
        vec![Arc::new(Iec104Block { points, tags }) as BlockRef]
    };
    Plan { blocks, invalid }
}

fn cause_text(cause: u8) -> &'static str {
    match cause {
        cot::ACTIVATION_CON => "negative confirmation",
        cot::UNKNOWN_TYPE => "unknown type identification (COT 44)",
        cot::UNKNOWN_CAUSE => "unknown cause of transmission (COT 45)",
        cot::UNKNOWN_COMMON_ADDRESS => "unknown common address (COT 46)",
        cot::UNKNOWN_OBJECT_ADDRESS => "unknown information object address (COT 47)",
        _ => "refused",
    }
}

pub struct Iec104Driver {
    device: Device,
    pub params: Iec104Params,
    /// The default common address of an address without one.
    default_ca: u16,
    station: Arc<Mutex<Station>>,
    session: Option<Session>,
    last_general: Option<Instant>,
    last_counter: Option<Instant>,
}

impl Iec104Driver {
    /// Errors (bad params) are refused when the device is planned.
    pub fn new(device: &Device) -> Result<Self, String> {
        let params = Iec104Params::from_device(device)?;
        Ok(Self {
            default_ca: params.common_addresses[0],
            params,
            device: device.clone(),
            station: Arc::default(),
            session: None,
            last_general: None,
            last_counter: None,
        })
    }

    /// What the client knows about the stations (for tests and diagnostics).
    pub fn station(&self) -> Arc<Mutex<Station>> {
        self.station.clone()
    }

    fn where_(&self) -> String {
        format!("{} (iec104 {}:{})", self.device.id, self.device.host, self.device.port)
    }

    fn live(&self) -> Option<&Session> {
        self.session.as_ref().filter(|s| s.alive())
    }

    /// The common addresses to interrogate: the device's list and those its tags name.
    fn common_addresses(&self) -> Vec<u16> {
        let mut cas: BTreeSet<u16> = self.params.common_addresses.iter().copied().collect();
        for tag in self.device.tags.iter().filter(|t| t.enabled) {
            if let Ok(a) = parse_address(&tag.address, tag.dtype, self.default_ca) {
                cas.insert(a.common_address);
            }
        }
        cas.into_iter().collect()
    }

    /// Any enabled tag asks for integrated totals.
    fn reads_counters(&self) -> bool {
        self.device.tags.iter().filter(|t| t.enabled).any(|t| {
            parse_address(&t.address, t.dtype, self.default_ca)
                .is_ok_and(|a| a.family == Some(Family::IntegratedTotals))
        })
    }

    async fn interrogate(&mut self, kind: Kind, ca: u16) -> Result<(), DriverError> {
        let w = self.where_();
        let Some(session) = self.live() else {
            return Err(DriverError::ConnectionLost(format!("{w}: not connected")));
        };
        let what = if kind == Kind::General { "general interrogation" } else { "counter interrogation" };
        match session.interrogate(kind, ca, self.params.gi_timeout).await {
            Ok(()) => Ok(()),
            Err(InterrogationError::Refused { cause }) => {
                warn!(device = %self.device.id, reason = "bad_config", common_address = ca, cause,
                      error = %format!("the station refused the {what} of common address {ca}: {}", cause_text(cause)),
                      "iec104.interrogation_refused");
                Ok(())
            }
            Err(InterrogationError::Timeout) => Err(DriverError::Comm(format!(
                "{w}: {what} of common address {ca}: no answer within {} s (check the common address)",
                self.params.gi_timeout.as_secs_f64()
            ))),
            Err(InterrogationError::Lost(e)) => {
                self.session = None;
                Err(DriverError::ConnectionLost(format!("{w}: {what}: connection lost: {e}")))
            }
        }
    }

    async fn general_interrogation(&mut self) -> Result<(), DriverError> {
        let mut first_error = None;
        for ca in self.common_addresses() {
            if let Err(e) = self.interrogate(Kind::General, ca).await {
                if matches!(e, DriverError::ConnectionLost(_)) {
                    return Err(e);
                }
                first_error.get_or_insert(e);
            }
        }
        self.last_general = Some(Instant::now());
        lock(&self.station).need_interrogation = false;
        first_error.map_or(Ok(()), Err)
    }

    /// `force`: also when no tag reads a counter (browse lists the counters too).
    async fn counter_interrogation(&mut self, force: bool) -> Result<(), DriverError> {
        if !force && !self.reads_counters() {
            return Ok(());
        }
        let mut first_error = None;
        for ca in self.common_addresses() {
            if lock(&self.station).refused(ca).is_some() {
                continue;
            }
            if let Err(e) = self.interrogate(Kind::Counter, ca).await {
                if matches!(e, DriverError::ConnectionLost(_)) {
                    return Err(e);
                }
                first_error.get_or_insert(e);
            }
        }
        self.last_counter = Some(Instant::now());
        first_error.map_or(Ok(()), Err)
    }

    fn due(last: Option<Instant>, every_s: u32) -> bool {
        every_s > 0 && last.is_none_or(|t| t.elapsed() >= Duration::from_secs(u64::from(every_s)))
    }

    /// The interrogations that are due: after an end of initialisation, at the general period, at the counter period.
    async fn maintain(&mut self) -> Result<(), DriverError> {
        let need = lock(&self.station).need_interrogation;
        if need || Self::due(self.last_general, self.params.gi_interval_s) {
            self.general_interrogation().await?;
        }
        if Self::due(self.last_counter, self.params.counter_interval_s) {
            self.counter_interrogation(false).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl Driver for Iec104Driver {
    fn name(&self) -> &'static str {
        "iec104"
    }

    fn plan(&self, tags: &[&Tag]) -> Plan {
        plan_tags(tags.iter().copied(), self.default_ca)
    }

    fn connected(&self) -> bool {
        self.live().is_some()
    }

    fn reports_connection(&self) -> bool {
        true
    }

    /// The station's time tags say when a value changed, not when it was last read.
    fn stale_by_read_time(&self) -> bool {
        true
    }

    /// TCP (t0), STARTDT (t1), then a general interrogation of every common address and a counter interrogation.
    fn connect_timeout(&self) -> Option<Duration> {
        let n = u32::try_from(self.common_addresses().len()).unwrap_or(1) * 2;
        Some(self.params.t0 + self.params.t1 + self.params.gi_timeout * n + Duration::from_secs(1))
    }

    /// Connected means the station confirmed STARTDT and answered the interrogations: a wrong common address fails
    /// here, not at the first scan.
    async fn connect(&mut self) -> Result<(), DriverError> {
        self.close().await;
        lock(&self.station).reset();
        self.last_general = None;
        self.last_counter = None;
        let w = self.where_();
        let port = u16::try_from(self.device.port).unwrap_or(0);
        let p = &self.params;
        let settings = Settings {
            device: self.device.id.clone(),
            originator: p.originator,
            k: p.k,
            w: p.w,
            t0: p.t0,
            t1: p.t1,
            t2: p.t2,
            t3: p.t3,
            time: station::TimeSettings { zone: p.time_zone, use_device_time: p.use_device_time },
        };
        match Session::open(&self.device.host, port, settings, self.station.clone()).await {
            Ok(session) => self.session = Some(session),
            Err(e) => return Err(DriverError::ConnectionLost(format!("{w}: connect failed: {e}"))),
        }
        let result = async {
            self.general_interrogation().await?;
            self.counter_interrogation(false).await
        }
        .await;
        if let Err(e) = result {
            self.close().await;
            return Err(DriverError::ConnectionLost(format!("{w}: connect failed: {e}")));
        }
        info!(device = %self.device.id, objects = lock(&self.station).len(), "iec104.connected");
        Ok(())
    }

    async fn close(&mut self) {
        if let Some(session) = self.session.take() {
            if session.alive() {
                session.stop().await;
            }
            debug!(device = %self.device.id, "iec104.close");
        }
    }

    async fn read(&mut self, block: &dyn Block) -> ReadResult {
        let Some(block) = block.as_any().downcast_ref::<Iec104Block>() else {
            return Err(DriverError::Other("iec104 cannot read a non-IEC 104 block".into()));
        };
        if self.live().is_none() {
            return Err(DriverError::ConnectionLost(format!("{}: not connected", self.where_())));
        }
        self.maintain().await?;
        let station = lock(&self.station);
        let cas = block.common_addresses();
        if !cas.is_empty() && cas.iter().all(|c| station.refused(*c).is_some()) {
            let list: Vec<String> =
                cas.iter().map(|c| format!("{c}: {}", cause_text(station.refused(*c).unwrap_or(0)))).collect();
            return Err(DriverError::BlockConfig(format!(
                "{}: the station refused the interrogation of every common address ({})",
                self.where_(),
                list.join(", ")
            )));
        }
        let out: HashMap<_, _> =
            block.points.iter().map(|p| (p.name.clone(), station.read(&p.address, p.dtype))).collect();
        Ok(out)
    }

    /// The objects of the last general interrogation (made now if none is). Nothing but an interrogation is sent.
    async fn browse(&mut self, request: &BrowseRequest) -> Result<BrowseResult, DriverError> {
        if self.live().is_none() {
            return Err(DriverError::ConnectionLost(format!("{}: not connected", self.where_())));
        }
        if self.last_general.is_none() {
            self.general_interrogation().await?;
        }
        if self.last_counter.is_none() {
            self.counter_interrogation(true).await?;
        }
        let station = lock(&self.station);
        browse::browse(&station, request).map_err(|e| DriverError::Other(format!("{}: {e}", self.where_())))
    }

    /// What the client knows about the stations. Nothing is sent; empty when not connected.
    async fn identity(&mut self) -> Map<String, Json> {
        if self.live().is_none() {
            return Map::new();
        }
        let station = lock(&self.station);
        let c = station.counters;
        let mut out = Map::new();
        out.insert(
            "common_addresses".into(),
            Json::from(self.common_addresses().iter().map(|c| Json::from(*c)).collect::<Vec<_>>()),
        );
        out.insert("objects".into(), Json::from(station.len()));
        out.insert("asdus".into(), Json::from(c.asdus));
        out.insert("spontaneous".into(), Json::from(c.spontaneous));
        out.insert("periodic".into(), Json::from(c.periodic));
        out.insert("interrogations".into(), Json::from(c.interrogations));
        out.insert("counter_interrogations".into(), Json::from(c.counter_interrogations));
        out.insert("initialisations".into(), Json::from(c.initialisations));
        out.insert("unknown_types".into(), Json::from(c.unknown_types));
        out.insert("undecodable".into(), Json::from(c.undecodable));
        out.insert("device_time_rejected".into(), Json::from(c.device_time_rejected));
        out
    }
}
