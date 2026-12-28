//! DNP3 (IEEE 1815) master over TCP, a serial line or UDP (D-773), a native Rust read subset (ADR-0015): integrity polls (classes 1, 2, 3 and 0),
//! event polls of classes 1..3, unsolicited responses (accepted always, asked for only when the device setting
//! `unsolicited` is on), binary, double-bit, counter, frozen counter, analog and output-status points with their
//! flags and event times.
//!
//! Read-only (ADR-0008): the application layer can send READ, CONFIRM and ENABLE_UNSOLICITED only
//! (`opentag_dnp3::app::Request` has no other variant). No control, no WRITE, so no time synchronisation and no
//! clearing of the outstation's restart bit.
//!
//! A scan is one event poll; the driver keeps the latest report of every point and answers the tags from it. An
//! integrity poll is made at connect, every `integrity_interval_s`, and when the outstation reports a restart or an
//! event buffer overflow.
//!
//! With `update_mode: subscribe` (D-495) the device is on the engine's push path instead: every measurement the
//! connection receives, solicited or not, reaches the tag store at once as one update per tag, with the
//! outstation's event time, and several events of a point are several updates. The scan rate no longer matters to
//! the event data: `event_poll_ms` sets how often the driver reads the event classes between scans
//! ([`Driver::service`]), and the outstation's unsolicited responses (when `unsolicited` is on) come in as they are
//! sent. Everything on the wire is still READ, CONFIRM and ENABLE_UNSOLICITED.
//!
//! Errors: a port that does not open and a closed connection -> ConnectionLost; no response within `timeout_ms` or a response
//! that cannot be decoded -> Comm (the second request in a row without a reply also closes the connection, so
//! that a dead but open one is replaced); a tag whose point the outstation never reports -> `bad_config`.

pub mod address;
pub mod browse;
pub mod conn;
pub mod params;
pub mod station;
pub mod subscribe;
mod wire;

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value as Json};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use opentag_core::config::{DType, Device, Tag};
use opentag_core::driver::{
    Block, BlockRef, BrowseRequest, BrowseResult, Driver, DriverError, Plan, ReadResult, SubscribeRequest, Subscribed,
};
use opentag_core::push::PushSink;
use opentag_core::sync::lock;
use opentag_dnp3::app::{ReadItem, Request};
use opentag_dnp3::response::Iin;
use opentag_serial::{endpoint_for, Kind};

pub use address::{parse_address, parse_point, AddressError, Attribute, PointAddress, PointKind, Reason};
pub use params::{DeviceTime, DnpParams};
pub use station::{quality_of, Notice, Station};

use conn::{ExchangeError, Session, Settings};
use subscribe::Listener;
use wire::Target;

/// Requests in a row without a reply after which the connection is given up.
const SILENT_LIMIT: u32 = 2;

/// A subscribed device with `event_poll_ms: 0` (unsolicited reports only) is still asked for its events this
/// often, so that an outstation that went away without closing the connection is found.
const QUIET_CHECK: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq)]
pub struct DnpTag {
    pub name: String,
    pub address: PointAddress,
    pub dtype: DType,
}

/// One scan of the tags of a rate group: a poll of the outstation and their values from what it has reported.
#[derive(Debug)]
pub struct DnpBlock {
    pub points: Vec<DnpTag>,
    tags: Vec<String>,
    /// `update_mode: subscribe`: the tags are delivered by the push path.
    subscribed: bool,
}

impl Block for DnpBlock {
    fn tags(&self) -> &[String] {
        &self.tags
    }

    fn describe(&self) -> String {
        let n = self.points.len();
        let s = if n == 1 { "" } else { "s" };
        if self.subscribed {
            format!("events pushed as they arrive, event polls between scans ({n} point tag{s})")
        } else {
            format!("event poll, integrity poll when due ({n} point tag{s})")
        }
    }

    fn subscribed(&self) -> bool {
        self.subscribed
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// [`plan_tags`] for a device that is polled (`subscribed` false) or subscribes (D-495).
pub fn plan_tags_with<'a>(tags: impl IntoIterator<Item = &'a Tag>, subscribed: bool) -> Plan {
    let mut points = Vec::new();
    let mut invalid = BTreeMap::new();
    for tag in tags {
        if !tag.enabled {
            continue;
        }
        match parse_address(&tag.address, tag.dtype) {
            Ok(address) => points.push(DnpTag { name: tag.name.clone(), address, dtype: tag.dtype }),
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
        vec![Arc::new(DnpBlock { points, tags, subscribed }) as BlockRef]
    };
    Plan { blocks, invalid }
}

pub struct DnpDriver {
    device: Device,
    pub params: DnpParams,
    station: Arc<Mutex<Station>>,
    session: Option<Session>,
    /// When `connect()` ended, until the first read: that read needs no poll of its own if it comes at once.
    fresh: Option<Instant>,
    /// Requests in a row that got no reply.
    silent: u32,
    last_integrity: Option<Instant>,
    /// The outstation refused the extra static analog variation.
    variation_refused: bool,
    /// ENABLE_UNSOLICITED was answered without a refusal on this connection.
    unsolicited_enabled: bool,
    /// The subscription of this connection: its sink, when the next event poll is due, and the earliest time the
    /// next request may go after one that failed.
    push: Option<PushState>,
    event_polls: u64,
}

#[derive(Debug)]
struct PushState {
    sink: PushSink,
    next_event_poll: Instant,
    hold_until: Option<Instant>,
}

impl DnpDriver {
    /// Errors (bad params) are refused when the device is planned.
    pub fn new(device: &Device) -> Result<Self, String> {
        Ok(Self {
            params: DnpParams::from_device(device)?,
            device: device.clone(),
            station: Arc::default(),
            session: None,
            fresh: None,
            silent: 0,
            last_integrity: None,
            variation_refused: false,
            unsolicited_enabled: false,
            push: None,
            event_polls: 0,
        })
    }

    /// What the master knows about the outstation (for tests and diagnostics).
    pub fn station(&self) -> Arc<Mutex<Station>> {
        self.station.clone()
    }

    fn timeout(&self) -> Duration {
        Duration::from_millis(self.device.timeout_ms.max(1) as u64)
    }

    fn where_(&self) -> String {
        let at = match endpoint_for(&self.device) {
            Ok(e) if e.kind != Kind::Tcp => e.describe(),
            _ => format!("{}:{}", self.device.host, self.device.port),
        };
        format!("{} (dnp3 {at}, outstation {})", self.device.id, self.params.outstation_address)
    }

    /// Give the connection up; its port can be opened again when this returns.
    async fn hang_up(&mut self) -> bool {
        match self.session.take() {
            Some(session) => {
                session.close().await;
                true
            }
            None => false,
        }
    }

    fn live(&self) -> Option<&Session> {
        self.session.as_ref().filter(|s| s.alive())
    }

    async fn exchange(&mut self, request: Request, what: &str) -> Result<Iin, DriverError> {
        let w = self.where_();
        let ms = self.device.timeout_ms;
        let Some(session) = self.live() else {
            return Err(DriverError::ConnectionLost(format!("{w}: not connected")));
        };
        let answer = session.exchange(request).await;
        if !matches!(answer, Err(ExchangeError::Timeout)) {
            self.silent = 0;
        }
        match answer {
            Ok(reply) => Ok(reply.iin),
            Err(ExchangeError::Timeout) => {
                self.silent += 1;
                if self.silent >= SILENT_LIMIT {
                    self.hang_up().await;
                }
                Err(DriverError::Comm(format!(
                    "{w} {what}: no reply from the outstation within {ms} ms (check the master and outstation addresses)"
                )))
            }
            Err(ExchangeError::Decode(e)) => Err(DriverError::Comm(format!("{w} {what}: bad reply: {e}"))),
            Err(ExchangeError::Lost(e)) => {
                self.hang_up().await;
                Err(DriverError::ConnectionLost(format!("{w} {what}: connection lost: {e}")))
            }
        }
    }

    /// The static reads of an integrity or static-only poll besides the classes.
    fn extra_variation(&self) -> Option<ReadItem> {
        (self.params.analog_variation > 0 && !self.variation_refused)
            .then_some(ReadItem::All { group: 30, variation: self.params.analog_variation })
    }

    fn check_variation(&mut self, iin: Iin, asked: bool) {
        if asked && (iin.object_unknown() || iin.parameter_error()) {
            self.variation_refused = true;
            warn!(device = %self.device.id, reason = "protocol_error", variation = self.params.analog_variation,
                  error = %format!("the outstation refuses g30v{} (IIN {iin}): its default variation is used", self.params.analog_variation),
                  "dnp3.variation_refused");
        }
    }

    async fn integrity_poll(&mut self) -> Result<(), DriverError> {
        let mut items = vec![ReadItem::Class(1), ReadItem::Class(2), ReadItem::Class(3), ReadItem::Class(0)];
        let extra = self.extra_variation();
        items.extend(extra);
        // cleared first, so that a restart or overflow reported by this very poll calls for another
        let wanted = std::mem::take(&mut lock(&self.station).need_integrity);
        let started = Instant::now();
        let iin = match self.exchange(Request::Read(items), "integrity poll").await {
            Ok(iin) => iin,
            Err(e) => {
                lock(&self.station).need_integrity |= wanted;
                return Err(e);
            }
        };
        if iin.no_func_code() {
            return Err(DriverError::Comm(format!("{}: the outstation refuses READ (IIN {iin})", self.where_())));
        }
        self.check_variation(iin, extra.is_some());
        self.last_integrity = Some(started);
        lock(&self.station).integrity_done();
        Ok(())
    }

    fn integrity_due(&self) -> bool {
        let station = lock(&self.station);
        if !station.complete || station.need_integrity {
            return true;
        }
        let every = u64::from(self.params.integrity_interval_s);
        every > 0 && self.last_integrity.is_none_or(|t| t.elapsed() >= Duration::from_secs(every))
    }

    /// One poll: the integrity poll when it is due, else the event classes, else (no class selected) the static data.
    async fn poll(&mut self) -> Result<(), DriverError> {
        if self.integrity_due() {
            return self.integrity_poll().await;
        }
        self.event_poll().await
    }

    /// The event classes (or, with none selected, the static data) once.
    async fn event_poll(&mut self) -> Result<(), DriverError> {
        let classes = self.params.event_classes.numbers();
        if classes.is_empty() {
            let mut items = vec![ReadItem::Class(0)];
            let extra = self.extra_variation();
            items.extend(extra);
            let iin = self.exchange(Request::Read(items), "static poll").await?;
            self.check_variation(iin, extra.is_some());
        } else {
            let items = classes.into_iter().map(ReadItem::Class).collect();
            self.exchange(Request::Read(items), "event poll").await?;
        }
        Ok(())
    }

    /// ENABLE_UNSOLICITED for the event classes, when the device asks for it. An outstation that refuses is polled.
    /// `Err` only when the request got no usable answer.
    async fn enable_unsolicited(&mut self) -> Result<(), DriverError> {
        let classes = self.params.event_classes;
        if !self.params.unsolicited || !classes.any() {
            lock(&self.station).need_unsolicited = false;
            return Ok(());
        }
        let iin = self.exchange(Request::EnableUnsolicited(classes), "enable unsolicited").await?;
        lock(&self.station).need_unsolicited = false;
        if iin.no_func_code() || iin.object_unknown() || iin.parameter_error() {
            self.unsolicited_enabled = false;
            warn!(device = %self.device.id, reason = "protocol_error",
                  error = %format!("the outstation refuses unsolicited reporting (IIN {iin}); polling continues"),
                  "dnp3.unsolicited_refused");
        } else {
            self.unsolicited_enabled = true;
            info!(device = %self.device.id, "dnp3.unsolicited_enabled");
        }
        Ok(())
    }

    fn event_period(&self) -> Duration {
        match self.params.event_poll_ms {
            0 => QUIET_CHECK,
            ms => Duration::from_millis(u64::from(ms)),
        }
    }

    fn unsolicited_wanted(&self) -> bool {
        self.params.unsolicited && self.params.event_classes.any() && lock(&self.station).need_unsolicited
    }

    /// When the subscription next needs the wire: now for a flagged integrity poll or ENABLE_UNSOLICITED, else the
    /// earlier of the next event poll and the next scheduled integrity poll, and never before a failed request's
    /// pause is over.
    fn next_due(&self) -> Duration {
        let Some(push) = &self.push else { return QUIET_CHECK };
        let now = Instant::now();
        let mut at = push.next_event_poll;
        if self.integrity_due() || self.unsolicited_wanted() {
            at = now;
        } else if self.params.integrity_interval_s > 0 {
            if let Some(t) = self.last_integrity {
                at = at.min(t + Duration::from_secs(u64::from(self.params.integrity_interval_s)));
            }
        }
        if let Some(hold) = push.hold_until {
            at = at.max(hold);
        }
        at.saturating_duration_since(now)
    }
}

#[async_trait]
impl Driver for DnpDriver {
    fn name(&self) -> &'static str {
        "dnp3"
    }

    fn plan(&self, tags: &[&Tag]) -> Plan {
        plan_tags_with(tags.iter().copied(), self.params.subscribe)
    }

    fn connected(&self) -> bool {
        self.live().is_some()
    }

    fn reports_connection(&self) -> bool {
        true
    }

    /// Event times come from the outstation, so freshness is counted from when a value was read.
    fn stale_by_read_time(&self) -> bool {
        true
    }

    /// The port, then the integrity poll, then (when asked for) ENABLE_UNSOLICITED. On a serial line the poll takes as long as
    /// the bytes need, and each part of it has `timeout_ms` (`Settings::slow_line`).
    fn connect_timeout(&self) -> Option<Duration> {
        let serial = endpoint_for(&self.device).is_ok_and(|e| e.kind == Kind::Serial);
        Some(self.timeout() * if serial { 20 } else { 4 } + Duration::from_secs(1))
    }

    fn peer_address(&self) -> Option<std::net::SocketAddr> {
        self.live().and_then(|s| s.reached)
    }

    /// Connected means the outstation answered an integrity poll: a wrong address fails here, not at the first scan.
    async fn connect(&mut self) -> Result<(), DriverError> {
        self.close().await;
        lock(&self.station).reset();
        self.last_integrity = None;
        self.variation_refused = false;
        self.unsolicited_enabled = false;
        self.silent = 0;
        let w = self.where_();
        let endpoint = endpoint_for(&self.device).map_err(|e| DriverError::ConnectionLost(e.to_string()))?;
        let settings = Settings {
            device: self.device.id.clone(),
            master: self.params.master_address,
            outstation: self.params.outstation_address,
            device_time: self.params.device_time,
            timeout: self.timeout(),
            link_confirm: self.params.link_confirm,
            slow_line: endpoint.kind == Kind::Serial,
        };
        let target = Target { endpoint, local_port: self.params.local_port };
        match Session::open(&target, settings, self.station.clone()).await {
            Ok(session) => self.session = Some(session),
            Err(e) => return Err(DriverError::ConnectionLost(format!("{w}: connect failed: {e}"))),
        }
        if let Err(e) = self.integrity_poll().await {
            self.close().await;
            return Err(DriverError::ConnectionLost(format!("{w}: connect failed: {e}")));
        }
        if let Err(e) = self.enable_unsolicited().await {
            warn!(device = %self.device.id, reason = "protocol_error", error = %e, "dnp3.unsolicited_refused");
        }
        self.fresh = Some(Instant::now());
        debug!(device = %self.device.id, points = lock(&self.station).len(), "dnp3.connect");
        Ok(())
    }

    async fn close(&mut self) {
        if self.hang_up().await {
            debug!(device = %self.device.id, "dnp3.close");
        }
        self.fresh = None;
        self.push = None;
        lock(&self.station).listener = None;
    }

    async fn read(&mut self, block: &dyn Block) -> ReadResult {
        let Some(block) = block.as_any().downcast_ref::<DnpBlock>() else {
            return Err(DriverError::Other("dnp3 cannot read a non-DNP3 block".into()));
        };
        if self.live().is_none() {
            return Err(DriverError::ConnectionLost(format!("{}: not connected", self.where_())));
        }
        let connected_just_now = self.fresh.take().is_some_and(|t| t.elapsed() < self.timeout());
        if !connected_just_now {
            self.poll().await?;
        }
        let station = lock(&self.station);
        let out: HashMap<_, _> =
            block.points.iter().map(|p| (p.name.clone(), station.read(&p.address, p.dtype))).collect();
        Ok(out)
    }

    /// `update_mode: subscribe` (D-495): from now on every measurement the connection receives is delivered to
    /// `sink`, one update per tag of its point, in the order received and with the outstation's event time. The
    /// values the integrity poll of the connect brought are delivered first, so every tag starts from the
    /// outstation's current state; a point the outstation did not report is `bad_config`, as at a scan. Nothing is
    /// sent here: the connect already made the integrity poll, and the service calls make the event polls.
    async fn subscribe(&mut self, request: &SubscribeRequest, sink: PushSink) -> Result<Subscribed, DriverError> {
        if !self.params.subscribe {
            return Ok(Subscribed {
                refused: request
                    .tags()
                    .map(|t| (t.clone(), "the device is polled (update_mode poll)".into()))
                    .collect(),
                ..Subscribed::default()
            });
        }
        let Some(session) = self.live() else {
            return Err(DriverError::ConnectionLost(format!("{}: not connected", self.where_())));
        };
        session.report_end_to(sink.clone());
        let points: Vec<DnpTag> = request
            .groups
            .iter()
            .flat_map(|g| g.blocks.iter())
            .filter_map(|b| b.as_any().downcast_ref::<DnpBlock>())
            .flat_map(|b| b.points.iter().cloned())
            .collect();
        {
            // under the station's lock, so that a response that arrives meanwhile is delivered after the values
            // it is newer than
            let mut station = lock(&self.station);
            let listener = Listener::new(sink.clone(), &points);
            listener.initial(&station);
            station.listener = Some(listener);
        }
        self.push = Some(PushState { sink, next_event_poll: Instant::now() + self.event_period(), hold_until: None });
        // dead after two missed polls, the time a request may take and its repeat
        let keepalive = self.event_period() * 2 + self.timeout() * (SILENT_LIMIT + 1);
        Ok(Subscribed { refused: BTreeMap::new(), keepalive: Some(keepalive), service_in: Some(self.next_due()) })
    }

    /// The wire work of a subscription (D-495), at most two requests a call: the integrity poll when it is due
    /// (the interval, a restart, an event buffer overflow), ENABLE_UNSOLICITED again after a restart, and the
    /// event poll every `event_poll_ms`. A request that gets no answer is tried again one period later; the second
    /// in a row ends the connection (`SILENT_LIMIT`), which is an error here and so a reconnect.
    async fn service(&mut self) -> Result<Option<Duration>, DriverError> {
        if self.push.is_none() {
            return Ok(None);
        }
        if !self.params.unsolicited {
            lock(&self.station).need_unsolicited = false;
        }
        for _ in 0..2 {
            if self.live().is_none() {
                return Err(DriverError::ConnectionLost(format!("{}: not connected", self.where_())));
            }
            let held = self.push.as_ref().and_then(|p| p.hold_until).is_some_and(|h| h > Instant::now());
            if held {
                break;
            }
            let started = Instant::now();
            let done = if self.integrity_due() {
                self.integrity_poll().await
            } else if self.unsolicited_wanted() {
                self.enable_unsolicited().await
            } else if self.push.as_ref().is_some_and(|p| p.next_event_poll <= started) {
                let r = self.event_poll().await;
                if r.is_ok() {
                    self.event_polls += 1;
                }
                let period = self.event_period();
                if let Some(p) = self.push.as_mut() {
                    p.next_event_poll = started + period;
                }
                r
            } else {
                break;
            };
            match done {
                Ok(()) => {
                    if let Some(p) = &self.push {
                        p.sink.alive();
                    }
                }
                Err(e) => {
                    if self.live().is_none() {
                        return Err(e);
                    }
                    // one lost request is not a lost device: say so, wait a period, try again
                    warn!(device = %self.device.id, reason = "comm_error", error = %e, "dnp3.service_request_failed");
                    let pause = self.event_period().max(Duration::from_millis(100));
                    let pause = pause.min(Duration::from_secs(5));
                    if let Some(p) = self.push.as_mut() {
                        p.hold_until = Some(Instant::now() + pause);
                    }
                    break;
                }
            }
        }
        Ok(Some(self.next_due()))
    }

    /// The points of the last integrity poll (made now if one is due). READ only.
    async fn browse(&mut self, request: &BrowseRequest) -> Result<BrowseResult, DriverError> {
        if self.live().is_none() {
            return Err(DriverError::ConnectionLost(format!("{}: not connected", self.where_())));
        }
        if self.integrity_due() {
            self.integrity_poll().await?;
        }
        let station = lock(&self.station);
        browse::browse(&station, request).map_err(|e| DriverError::Other(format!("{}: {e}", self.where_())))
    }

    /// What the master has learnt about the outstation. Nothing is sent; empty when not connected.
    async fn identity(&mut self) -> Map<String, Json> {
        if self.live().is_none() {
            return Map::new();
        }
        let station = lock(&self.station);
        let c = station.counters;
        let mut out = Map::new();
        out.insert("master_address".into(), Json::from(self.params.master_address));
        out.insert("outstation_address".into(), Json::from(self.params.outstation_address));
        out.insert("points".into(), Json::from(station.len()));
        out.insert("iin".into(), Json::from(station.iin.unwrap_or_default().to_string()));
        out.insert("integrity_polls".into(), Json::from(c.integrity_polls));
        out.insert("events".into(), Json::from(c.events));
        out.insert("unsolicited_responses".into(), Json::from(c.unsolicited_responses));
        out.insert("event_buffer_overflows".into(), Json::from(c.event_buffer_overflows));
        out.insert("restarts".into(), Json::from(c.restarts));
        out.insert("device_time_rejected".into(), Json::from(c.device_time_rejected));
        out.insert("update_mode".into(), Json::from(if self.params.subscribe { "subscribe" } else { "poll" }));
        out.insert("unsolicited_enabled".into(), Json::from(self.unsolicited_enabled));
        // set by an overflow (IIN2.3) or a restart until the integrity poll that answers it is done
        out.insert("integrity_pending".into(), Json::from(station.need_integrity));
        out.insert("event_polls".into(), Json::from(self.event_polls));
        out
    }
}
