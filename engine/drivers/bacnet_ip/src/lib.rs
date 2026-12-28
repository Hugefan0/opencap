//! BACnet/IP client driver (ADR-0016), over the codec of `opentag-bacnet`. Addresses are KEPServerEX BACnet/IP
//! addresses and their short form (`AnalogValue.3.PresentValue`, `AV:3`).
//!
//! Read-only (ADR-0008): it can send ReadProperty, ReadPropertyMultiple and SubscribeCOV, Who-Is, and a
//! foreign device registration. There is no way to build a WriteProperty, and every datagram is checked before
//! it is sent.
//!
//! - Connecting finds the device: a unicast Who-Is (or a broadcast one with `discover`, through a BBMD with
//!   `bbmd`), and a ReadProperty of the device object when no I-Am comes back.
//! - Polled tags are read with ReadPropertyMultiple in requests that fit the device's APDU size; segmented
//!   replies are reassembled; a reply that still does not fit halves the request; a device without
//!   ReadPropertyMultiple is read one property at a time.
//! - A present value's quality comes from the object's StatusFlags and, in fault, its Reliability.
//! - `COV` tags are subscribed to on the engine's push path (D-493): a notification, confirmed (acknowledged at
//!   once) or not, reaches the tag store when it arrives, and a scan costs no request. The wire work of the
//!   subscriptions goes through `Driver::service` under the channel's wire lock: the subscription is renewed at
//!   half its lifetime, an object is read anyway after `cov_poll` seconds without news (a device that forgot the
//!   subscription, a change below the object's COV increment), and a device that refuses SubscribeCOV is polled.

pub mod address;
pub mod browse;
pub mod conn;
pub mod decode;
pub mod params;
pub mod plan;

use opentag_core::net;
use std::any::Any;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value as Json};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use opentag_bacnet::names::{self, property};
use opentag_bacnet::npdu::Address;
use opentag_bacnet::service::{self, segmentation, PropertyRef, PropertyValue, ReadResult as WireResult, ReadSpec};
use opentag_bacnet::value::{BacValue, MAX_INSTANCE};
use opentag_bacnet::ObjectId;
use opentag_core::config::{Device, Tag};
use opentag_core::decode::{tag_values, DecodeError};
use opentag_core::driver::{
    Block, BlockRef, BrowseRequest, BrowseResult, Driver, DriverError, Plan, PushSink, PushUpdate, ReadResult,
    SubscribeRequest, Subscribed,
};
use opentag_core::sync::lock;
use opentag_core::value::{now_utc, Quality, TagValue};

pub use address::{parse_bacnet_address, AddressError, BacnetAddress, Reason};
pub use params::{BacnetParams, ReadMethod};
pub use plan::{plan_requests, split, Item, ObjectRead, Request, TagRead};

use conn::{Found, Link, Peer, Reach, Reply, TxError};
use decode::Flags;

/// What a device told us, shared by the instance that plans and the one that reads.
#[derive(Debug)]
pub struct Shared {
    /// the largest APDU the device accepts; 0 until connected
    peer_apdu: AtomicU16,
    /// ReadPropertyMultiple was refused
    single: AtomicBool,
    /// an object was in fault: a read may cost one more request, for Reliability
    faults: AtomicBool,
    /// the subscriber process identifier, the same for every connection so a new subscription replaces the old
    process: u32,
}

static SHARED: LazyLock<Mutex<HashMap<String, Arc<Shared>>>> = LazyLock::new(Default::default);
static NEXT_PROCESS: AtomicU32 = AtomicU32::new(1);

fn shared_for(device_id: &str) -> Arc<Shared> {
    lock(&SHARED)
        .entry(device_id.to_string())
        .or_insert_with(|| {
            Arc::new(Shared {
                peer_apdu: AtomicU16::new(0),
                single: AtomicBool::new(false),
                faults: AtomicBool::new(false),
                process: NEXT_PROCESS.fetch_add(1, Ordering::Relaxed),
            })
        })
        .clone()
}

#[derive(Debug)]
pub struct BacnetBlock {
    pub request: Request,
    tags: Vec<String>,
    shared: Arc<Shared>,
    max_apdu: u16,
    max_per_request: usize,
    always_single: bool,
}

impl Block for BacnetBlock {
    fn tags(&self) -> &[String] {
        &self.tags
    }

    fn describe(&self) -> String {
        self.request.describe()
    }

    fn wire_requests(&self) -> usize {
        let Request::Read(objects) = &self.request else { return 1 };
        let specs: Vec<ReadSpec> = objects.iter().map(ObjectRead::spec).collect();
        let reads = if self.always_single || self.shared.single.load(Ordering::Relaxed) {
            specs.iter().map(|s| s.properties.len()).sum()
        } else {
            let peer = self.shared.peer_apdu.load(Ordering::Relaxed);
            let apdu = if peer == 0 { self.max_apdu } else { self.max_apdu.min(peer) };
            split(&specs, apdu, self.max_per_request).len()
        };
        reads + usize::from(self.shared.faults.load(Ordering::Relaxed))
    }

    /// A `COV` object is delivered by subscription (D-493).
    fn subscribed(&self) -> bool {
        matches!(self.request, Request::Cov(_))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn plan_tags<'a>(p: &BacnetParams, tags: impl IntoIterator<Item = &'a Tag>, shared: &Arc<Shared>) -> Plan {
    let mut parsed = Vec::new();
    let mut invalid = BTreeMap::new();
    for tag in tags {
        if !tag.enabled {
            continue;
        }
        let elements = match opentag_core::config::arrays::tag_dims("bacnet_ip", tag) {
            Ok(None) => None,
            Ok(Some(dims)) if dims.len() == 1 => Some(dims[0]),
            Ok(Some(dims)) => {
                invalid
                    .insert(tag.name.clone(), format!("array {dims:?}: a BACnet array is one-dimensional, give [n]"));
                continue;
            }
            Err(e) => {
                invalid.insert(tag.name.clone(), e);
                continue;
            }
        };
        match parse_bacnet_address(&tag.address, Some(tag.dtype)) {
            Ok(a) => match elements.map(|_| address::check_array_address(&a, tag.dtype)) {
                Some(Err(why)) => {
                    invalid.insert(tag.name.clone(), why);
                }
                _ => parsed.push((tag.name.clone(), a, tag.dtype, elements)),
            },
            Err(e) => {
                invalid.insert(tag.name.clone(), e.message);
            }
        }
    }
    let blocks = plan_requests(&parsed, p)
        .into_iter()
        .map(|request| {
            let mut tags: Vec<String> = request.objects().iter().flat_map(|o| o.tags().cloned()).collect();
            tags.sort();
            Arc::new(BacnetBlock {
                request,
                tags,
                shared: shared.clone(),
                max_apdu: p.max_apdu,
                max_per_request: p.max_per_request,
                always_single: p.read_method == ReadMethod::Single,
            }) as BlockRef
        })
        .collect();
    Plan { blocks, invalid }
}

/// What the device said about itself when it was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceInfo {
    pub instance: u32,
    pub max_apdu: u32,
    pub segmentation: u32,
    pub vendor: Option<u32>,
}

#[derive(Debug, Clone, Default)]
struct Subscription {
    /// when to subscribe again; `None` = not subscribed
    renew_at: Option<Instant>,
    refused: bool,
    /// when the object was last read to make sure
    confirmed_at: Option<Instant>,
    /// Reliability read for the notification of this number
    reliability: Option<(u64, Option<u32>)>,
    /// when the subscription was made (or made again); the push path reads the object when no notification
    /// followed
    subscribed_at: Option<Instant>,
    /// why the device refused, for the engine's report
    why: Option<String>,
}

/// COV notifications carry the present value and the status flags and nothing else.
fn notifiable(p: PropertyRef) -> bool {
    p.index.is_none() && matches!(p.property, property::PRESENT_VALUE | property::STATUS_FLAGS)
}

/// How many requests one `service` call sends at most: the rest waits for the next call, so a scan never waits
/// behind hundreds of renewals.
const SERVICE_BATCH: usize = 16;

/// What the push path delivers for the objects of a connection. Shared by the driver and the hub's receive task,
/// which calls [`CovPush::notified`] for every notification.
pub(crate) struct CovPush {
    sink: PushSink,
    device: String,
    /// subscribed objects, in plan order
    order: Vec<ObjectId>,
    objects: HashMap<ObjectId, ObjectRead>,
    /// objects that need a read: a notification that lacks a property a tag names, a fault whose Reliability the
    /// notification did not tell
    pending: Mutex<HashSet<ObjectId>>,
}

impl CovPush {
    fn lock_pending(&self) -> std::sync::MutexGuard<'_, HashSet<ObjectId>> {
        lock(&self.pending)
    }

    /// Hand the tag values of `results` to the engine.
    fn deliver(&self, read: &ObjectRead, results: &Results, at: DateTime<Utc>) {
        let mut out = HashMap::new();
        values_of_object(read, results, at, &self.device, &mut out);
        self.sink.push_all(out.into_iter().map(|(tag, value)| PushUpdate { tag, value }));
    }

    /// A notification arrived: its values are in the store before this returns. Runs in the receive task.
    fn notified(&self, object: ObjectId, values: &[(PropertyRef, Vec<BacValue>)]) {
        let Some(read) = self.objects.get(&object) else { return };
        let results: Results = values.iter().map(|(p, v)| ((object, *p), Outcome::Values(v.clone()))).collect();
        let complete = read.items.iter().all(|i| values.iter().any(|(p, _)| *p == i.property));
        if !complete {
            self.lock_pending().insert(object);
            self.sink.request_service();
            return;
        }
        self.deliver(read, &results, now_utc());
        // a fault: Reliability says what kind, and only a read can tell
        if flags_of(&results, object).is_some_and(|f| f.fault) {
            self.lock_pending().insert(object);
            self.sink.request_service();
        }
    }
}

pub(crate) struct Session {
    pub(crate) link: Link,
    /// Where the device's datagrams go (D-781).
    reached: Option<SocketAddr>,
    push: Option<Arc<CovPush>>,
    pub(crate) info: DeviceInfo,
    subscriptions: HashMap<ObjectId, Subscription>,
    pub(crate) object_list: Option<Vec<ObjectId>>,
}

/// What came back for one property.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Outcome {
    Values(Vec<BacValue>),
    Error {
        class: u32,
        code: u32,
    },
    /// the value does not fit any reply the device can send
    TooBig(String),
}

pub(crate) type Results = HashMap<(ObjectId, PropertyRef), Outcome>;

fn keep(results: &mut Results, r: WireResult) {
    let outcome = match r.value {
        PropertyValue::Values(v) => Outcome::Values(v),
        PropertyValue::Error { class, code } => Outcome::Error { class, code },
    };
    results.insert((r.object, r.property), outcome);
}

fn values_of(results: &Results, object: ObjectId, id: u32) -> Option<&[BacValue]> {
    match results.get(&(object, PropertyRef::new(id))) {
        Some(Outcome::Values(v)) => Some(v),
        _ => None,
    }
}

fn flags_of(results: &Results, object: ObjectId) -> Option<Flags> {
    values_of(results, object, property::STATUS_FLAGS).and_then(Flags::of)
}

fn reliability_of(results: &Results, object: ObjectId) -> Option<u32> {
    match values_of(results, object, property::RELIABILITY) {
        Some([BacValue::Enumerated(r)]) => Some(*r),
        _ => None,
    }
}

/// The tag values of an object from what was read of it.
fn values_of_object(
    object: &ObjectRead,
    results: &Results,
    at: DateTime<Utc>,
    device: &str,
    out: &mut HashMap<String, TagValue>,
) {
    for item in &object.items {
        let id = item.property.property;
        let read = match results.get(&(object.object, item.property)) {
            Some(Outcome::Values(v)) => Ok(v),
            Some(Outcome::Error { class, code }) => {
                Err(DecodeError::new(decode::error_quality(*class, *code), names::error_text(*class, *code)))
            }
            Some(Outcome::TooBig(why)) => Err(why.as_str().into()),
            None => Err("the device did not answer for this property".into()),
        };
        // a present value is as good as the object says it is
        let read = read.and_then(|v| {
            let judged = id == property::PRESENT_VALUE && names::is_point(object.object.object_type);
            let quality = decode::quality(flags_of(results, object.object), reliability_of(results, object.object));
            if judged && quality != Quality::Good {
                return Err(DecodeError::new(quality, "the object's status flags or reliability say so"));
            }
            Ok(v)
        });
        let decoded = item.tags.iter().map(|TagRead { name, dtype, elements }| {
            let value = read.clone().and_then(|v| Ok(decode::convert(v, *dtype, id, item.property.index, *elements)?));
            (name.clone(), value)
        });
        out.extend(tag_values(decoded, at, |tag, e| {
            let object = object.object.label();
            debug!(device, %tag, %object, reason = %e, quality = e.quality.as_str(), "bacnet_ip.read");
        }));
    }
}

pub struct BacnetDriver {
    pub(crate) device: Device,
    pub params: BacnetParams,
    shared: Arc<Shared>,
    pub(crate) session: Option<Session>,
}

async fn resolve(host: &str, port: u16) -> Result<SocketAddrV4, String> {
    let found = net::resolve(host, port, None).await.map_err(|e| format!("cannot resolve {host}: {e}"))?;
    found
        .into_iter()
        .find_map(|a| match a {
            SocketAddr::V4(v4) => Some(v4),
            SocketAddr::V6(_) => None,
        })
        .ok_or_else(|| format!("{host} has no IPv4 address (BACnet/IP is IPv4)"))
}

impl BacnetDriver {
    /// Errors (bad params) are refused when the device is planned.
    pub fn new(device: &Device) -> Result<Self, String> {
        Ok(Self {
            params: BacnetParams::from_device(device)?,
            shared: shared_for(&device.id),
            device: device.clone(),
            session: None,
        })
    }

    pub fn plan_tags<'a>(&self, tags: impl IntoIterator<Item = &'a Tag>) -> Plan {
        plan_tags(&self.params, tags, &self.shared)
    }

    /// What the device said when it was found; `None` while not connected.
    pub fn info(&self) -> Option<DeviceInfo> {
        self.session.as_ref().map(|s| s.info)
    }

    pub(crate) fn timeout(&self) -> Duration {
        Duration::from_millis(self.device.timeout_ms.max(1) as u64)
    }

    pub(crate) fn where_(&self) -> String {
        let instance = self.params.device_instance.map_or_else(String::new, |i| format!(" device {i}"));
        format!("{} (bacnet_ip {}:{}{instance})", self.device.id, self.device.host, self.device.port)
    }

    /// The largest request the device takes.
    fn request_apdu(&self) -> u16 {
        match self.shared.peer_apdu.load(Ordering::Relaxed) {
            0 => self.params.max_apdu,
            peer => self.params.max_apdu.min(peer),
        }
    }

    pub(crate) fn not_connected(&self) -> DriverError {
        DriverError::ConnectionLost(format!("{}: not connected", self.where_()))
    }

    async fn transact(&mut self, request: &service::Request) -> Result<Reply, TxError> {
        let (max_apdu, segments, timeout) = (self.params.max_apdu, self.params.segmentation, self.timeout());
        let session = self.session.as_mut().ok_or_else(|| TxError::Lost("not connected".into()))?;
        session.link.confirmed(request, max_apdu, segments, timeout).await
    }

    async fn read_one(&mut self, object: ObjectId, property: PropertyRef) -> Result<Outcome, TxError> {
        match self.transact(&service::Request::ReadProperty { object, property }).await {
            Ok(Reply::Data(data)) => {
                let r = service::parse_read_property_ack(&data).map_err(|e| TxError::Bad(e.0))?;
                if r.property != property {
                    return Err(TxError::Bad("the reply is for another property".into()));
                }
                match r.value {
                    PropertyValue::Values(v) => Ok(Outcome::Values(v)),
                    PropertyValue::Error { class, code } => Ok(Outcome::Error { class, code }),
                }
            }
            Ok(Reply::Simple) => Err(TxError::Bad("a SimpleACK to a read".into())),
            Err(TxError::Error { class, code }) => Ok(Outcome::Error { class, code }),
            Err(e) if e.too_big() => Ok(Outcome::TooBig(e.text(self.timeout()))),
            Err(TxError::Reject(r)) => {
                debug!(device = %self.device.id, object = %object.label(), reason = %names::reject_name(r), "bacnet_ip.read_rejected");
                Ok(Outcome::Error { class: names::error_class::SERVICES, code: names::error_code::OTHER })
            }
            Err(e) => Err(e),
        }
    }

    /// Every property of `specs`: with ReadPropertyMultiple in requests that fit, or one by one.
    pub(crate) async fn read_specs(&mut self, specs: &[ReadSpec]) -> Result<Results, TxError> {
        let mut results = Results::new();
        let mut queue = split(specs, self.request_apdu(), self.params.max_per_request);
        queue.reverse();
        while let Some(batch) = queue.pop() {
            let count: usize = batch.iter().map(|s| s.properties.len()).sum();
            let method = self.params.read_method;
            let single = method == ReadMethod::Single
                || (method == ReadMethod::Auto && (count == 1 || self.shared.single.load(Ordering::Relaxed)));
            if single {
                self.read_each(&batch, &mut results).await?;
                continue;
            }
            match self.transact(&service::Request::ReadPropertyMultiple(batch.clone())).await {
                Ok(Reply::Data(data)) => {
                    for r in service::parse_read_property_multiple_ack(&data).map_err(|e| TxError::Bad(e.0))? {
                        keep(&mut results, r);
                    }
                }
                Ok(Reply::Simple) => return Err(TxError::Bad("a SimpleACK to a read".into())),
                Err(e) if e.too_big() => {
                    if count == 1 {
                        let why = e.text(self.timeout());
                        for s in &batch {
                            for p in &s.properties {
                                results.insert((s.object, *p), Outcome::TooBig(why.clone()));
                            }
                        }
                    } else {
                        let (a, b) = halves(&batch, count / 2);
                        queue.push(b);
                        queue.push(a);
                    }
                }
                Err(TxError::Reject(names::reject::UNRECOGNIZED_SERVICE)) if method == ReadMethod::Auto => {
                    info!(device = %self.device.id, "bacnet_ip.no_read_property_multiple; reading one property at a time");
                    self.shared.single.store(true, Ordering::Relaxed);
                    queue.push(batch);
                }
                // some devices fail the whole request for one bad object: find it property by property
                Err(TxError::Error { .. } | TxError::Reject(_)) if method == ReadMethod::Auto => {
                    self.read_each(&batch, &mut results).await?;
                }
                Err(TxError::Error { class, code }) => {
                    for s in &batch {
                        for p in &s.properties {
                            results.insert((s.object, *p), Outcome::Error { class, code });
                        }
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(results)
    }

    async fn read_each(&mut self, batch: &[ReadSpec], results: &mut Results) -> Result<(), TxError> {
        for s in batch {
            for p in &s.properties {
                let outcome = self.read_one(s.object, *p).await?;
                results.insert((s.object, *p), outcome);
            }
        }
        Ok(())
    }

    /// Reliability of the objects whose present value is in fault and was not asked with it. Without an answer the
    /// FAULT flag alone decides.
    async fn add_reliability(&mut self, objects: &[ObjectRead], results: &mut Results) {
        let wanted: Vec<ReadSpec> = objects
            .iter()
            .filter(|o| flags_of(results, o.object).is_some_and(|f| f.fault))
            .filter(|o| o.items.iter().any(|i| i.property == PropertyRef::new(property::PRESENT_VALUE)))
            .filter(|o| !results.contains_key(&(o.object, PropertyRef::new(property::RELIABILITY))))
            .map(|o| ReadSpec { object: o.object, properties: vec![PropertyRef::new(property::RELIABILITY)] })
            .collect();
        if wanted.is_empty() {
            return;
        }
        self.shared.faults.store(true, Ordering::Relaxed);
        match self.read_specs(&wanted).await {
            Ok(more) => results.extend(more),
            Err(e) => {
                debug!(device = %self.device.id, error = %e.text(self.timeout()), "bacnet_ip.reliability_not_read")
            }
        }
    }

    async fn poll(&mut self, objects: &[ObjectRead]) -> Result<Results, TxError> {
        let specs: Vec<ReadSpec> = objects.iter().map(ObjectRead::spec).collect();
        let mut results = self.read_specs(&specs).await?;
        self.add_reliability(objects, &mut results).await;
        Ok(results)
    }

    /// Subscribe (or renew) when due. `Ok(false)`: the device refuses; the object is polled. `wait`: after a
    /// first subscription, wait a moment for the notification the device sends at once (a read saves a read);
    /// the push path does not wait, the listener hears of it.
    async fn cov_subscribe(&mut self, object: ObjectId, wait: bool) -> Result<bool, TxError> {
        let now = Instant::now();
        let lifetime = self.params.cov_lifetime;
        let (process, timeout) = (self.shared.process, self.timeout());
        let state = {
            let session = self.session.as_mut().ok_or_else(|| TxError::Lost("not connected".into()))?;
            session.subscriptions.entry(object).or_default().clone()
        };
        if state.refused {
            return Ok(false);
        }
        if state.renew_at.is_some_and(|at| now < at) {
            return Ok(true);
        }
        let request = service::Request::SubscribeCov { process, object, lifetime: Some(lifetime) };
        let answer = self.transact(&request).await;
        let session = self.session.as_mut().ok_or_else(|| TxError::Lost("not connected".into()))?;
        let entry = session.subscriptions.entry(object).or_default();
        match answer {
            Ok(_) => {
                let first = entry.renew_at.is_none();
                entry.renew_at = Some(now + Duration::from_secs(u64::from(lifetime)) / 2);
                if first {
                    entry.subscribed_at = Some(now);
                }
                if first && wait {
                    // the device sends the present value at once; it saves a read
                    session.link.wait_notice(object, (timeout / 2).min(Duration::from_secs(1))).await;
                    entry_mut(session, object).confirmed_at = Some(Instant::now());
                }
                Ok(true)
            }
            Err(e @ (TxError::Error { .. } | TxError::Reject(_) | TxError::Abort(_))) => {
                warn!(device = %self.device.id, object = %object.label(), error = %e.text(timeout), "bacnet_ip.cov_refused; polling");
                entry.refused = true;
                entry.why = Some(e.text(timeout));
                session.link.forget(object);
                Ok(false)
            }
            Err(e) => {
                entry.renew_at = None;
                session.link.forget(object);
                Err(e)
            }
        }
    }

    /// Read an object that has a subscription to make sure of it: what a notification may have missed (a change
    /// below the object's COV increment, a device that forgot the subscription). `due`: the check is because the
    /// object was quiet; flags or a state that differ from the last notice then mean the subscription is gone.
    async fn check_object(
        &mut self,
        object: &ObjectRead,
        notice: Option<&conn::Notice>,
        due: bool,
    ) -> Result<Results, TxError> {
        let id = object.object;
        let results = self.poll(std::slice::from_ref(object)).await?;
        let heard: Vec<(PropertyRef, Vec<BacValue>)> = [property::PRESENT_VALUE, property::STATUS_FLAGS]
            .into_iter()
            .filter_map(|p| values_of(&results, id, p).map(|v| (PropertyRef::new(p), v.to_vec())))
            .collect();
        let session = self.session.as_mut().ok_or_else(|| TxError::Lost("not connected".into()))?;
        // flags or a state the notifications never told us: the subscription is gone (a restarted device).
        // An analog value proves nothing: a device notifies only beyond the object's COV_Increment.
        let analog = names::is_analog(id.object_type);
        let missed = due
            && notice.is_some_and(|n| {
                heard
                    .iter()
                    .filter(|(p, _)| !(analog && p.property == property::PRESENT_VALUE))
                    .any(|(p, v)| n.values.iter().any(|(q, w)| q == p && w != v))
            });
        let state = entry_mut(session, id);
        state.confirmed_at = Some(Instant::now());
        if missed {
            info!(device = %self.device.id, object = %id.label(), "bacnet_ip.cov_missed; subscribing again");
            state.renew_at = None;
        }
        if !heard.is_empty() {
            session.link.keep(id, heard);
            let number = session.link.notice(id).map_or(0, |n| n.number);
            entry_mut(session, id).reliability = Some((number, reliability_of(&results, id)));
        }
        Ok(results)
    }

    /// A `COV` object: what its last notification said, or a read when there is none or it is too long ago.
    async fn read_subscribed(&mut self, object: &ObjectRead) -> Result<(Results, DateTime<Utc>), TxError> {
        let id = object.object;
        if !self.cov_subscribe(id, true).await? {
            return Ok((self.poll(std::slice::from_ref(object)).await?, now_utc()));
        }
        let quiet = Duration::from_secs(u64::from(self.params.cov_poll));
        let session = self.session.as_mut().ok_or_else(|| TxError::Lost("not connected".into()))?;
        let notice = session.link.notice(id);
        let confirmed_at = entry_mut(session, id).confirmed_at;
        let complete = notice
            .as_ref()
            .is_some_and(|n| object.items.iter().all(|i| n.values.iter().any(|(p, _)| *p == i.property)));
        let due = match &notice {
            None => true,
            Some(n) => !quiet.is_zero() && confirmed_at.map_or(n.heard, |c| c.max(n.heard)).elapsed() >= quiet,
        };
        if due || !complete {
            let results = self.check_object(object, notice.as_ref(), due).await?;
            return Ok((results, now_utc()));
        }
        let notice = notice.expect("complete");
        let mut results: Results = notice.values.iter().map(|(p, v)| ((id, *p), Outcome::Values(v.clone()))).collect();
        if flags_of(&results, id).is_some_and(|f| f.fault) {
            let session = self.session.as_mut().ok_or_else(|| TxError::Lost("not connected".into()))?;
            match entry_mut(session, id).reliability {
                Some((number, r)) if number == notice.number => {
                    if let Some(r) = r {
                        let key = (id, PropertyRef::new(property::RELIABILITY));
                        results.insert(key, Outcome::Values(vec![BacValue::Enumerated(r)]));
                    }
                }
                _ => {
                    self.add_reliability(std::slice::from_ref(object), &mut results).await;
                    let r = reliability_of(&results, id);
                    let session = self.session.as_mut().ok_or_else(|| TxError::Lost("not connected".into()))?;
                    entry_mut(session, id).reliability = Some((notice.number, r));
                }
            }
        }
        Ok((results, notice.at))
    }

    /// How long a subscribed object may stay without a first notification before it is read.
    fn settle(&self) -> Duration {
        self.timeout().min(Duration::from_secs(2))
    }

    /// When an object of the push path next needs the wire: a renewal (or a subscription that was dropped to be
    /// made again), a read of an object nobody has reported for `cov_poll` seconds or that never reported, a
    /// read a notification asked for. `None`: it does not (refused objects, which are polled).
    fn due_at(&self, session: &Session, push: &CovPush, object: ObjectId) -> Option<Instant> {
        let state = session.subscriptions.get(&object)?;
        if state.refused {
            return None;
        }
        let now = Instant::now();
        let Some(renew) = state.renew_at else { return Some(now) };
        if push.lock_pending().contains(&object) {
            return Some(now);
        }
        let quiet = Duration::from_secs(u64::from(self.params.cov_poll));
        let notice = session.link.notice(object);
        let since = [state.confirmed_at, notice.as_ref().map(|n| n.heard)].into_iter().flatten().max();
        let check = match (since, state.subscribed_at) {
            (Some(at), _) => (!quiet.is_zero()).then(|| at + quiet),
            (None, Some(at)) => Some(at + self.settle()),
            (None, None) => Some(now),
        };
        Some(check.map_or(renew, |c| c.min(renew)))
    }

    /// The time until the push path next needs the wire; `None` when it never will (nothing is subscribed).
    fn next_service(&self) -> Option<Duration> {
        let session = self.session.as_ref()?;
        let push = session.push.as_ref()?;
        let now = Instant::now();
        push.order
            .iter()
            .filter_map(|o| self.due_at(session, push, *o))
            .min()
            .map(|at| at.saturating_duration_since(now))
    }

    fn error(&mut self, e: TxError, what: &str) -> DriverError {
        let text = format!("{} {what}: {}", self.where_(), e.text(self.timeout()));
        match e {
            TxError::Lost(_) | TxError::Refused(_) => {
                self.session = None;
                DriverError::ConnectionLost(text)
            }
            _ => DriverError::Comm(text),
        }
    }

    /// Find the device and learn what it takes.
    async fn open(&mut self) -> Result<Session, String> {
        let p = self.params.clone();
        let timeout = self.timeout();
        let port = u16::try_from(self.device.port).ok().filter(|p| *p != 0).ok_or("the port must be 1..65535")?;
        let bbmd = match &p.bbmd {
            Some((host, port)) => Some(resolve(host, *port).await?),
            None => None,
        };
        // with a BBMD a discovery never talks to `host`
        let station = if p.discover && bbmd.is_some() { None } else { Some(resolve(&self.device.host, port).await?) };
        let local = (p.bind.unwrap_or(Ipv4Addr::UNSPECIFIED), p.bind_port(port));
        let mut link = Link::open(local, self.shared.process, bbmd).await?;
        link.register(p.bbmd_ttl, timeout).await.map_err(|e| e.text(timeout))?;
        let found = if p.discover {
            let reach = match (bbmd, station) {
                (Some(b), _) => Reach::Distribute(b),
                (None, Some(s)) => Reach::Broadcast(s),
                (None, None) => return Err("nowhere to send Who-Is".into()),
            };
            let remote = p.network.map(|network| Address { network, mac: p.mac.clone().unwrap_or_default() });
            let found =
                link.who_is(reach, remote.as_ref(), p.device_instance, timeout).await.map_err(|e| e.text(timeout))?;
            let Some(found) = found else {
                let why = if link.registration_refused() { " (the BBMD refused to broadcast it)" } else { "" };
                return Err(format!(
                    "no I-Am from device {} within {} ms{why}",
                    p.device_instance.unwrap_or_default(),
                    timeout.as_millis()
                ));
            };
            link.set_peer(Peer { addr: found.station, remote: found.source.clone() });
            Some(found)
        } else {
            let addr = station.ok_or("no device address")?;
            let remote = p.network.map(|network| Address { network, mac: p.mac.clone().unwrap_or_default() });
            let found: Option<Found> = {
                // behind a router without a MAC, the I-Am is the only way to learn it
                let needed = remote.as_ref().is_some_and(|r| r.mac.is_empty());
                let wait = if needed { timeout } else { timeout.min(Duration::from_secs(1)) };
                link.who_is(Reach::Unicast(addr), remote.as_ref(), p.device_instance, wait)
                    .await
                    .map_err(|e| e.text(timeout))?
            };
            let remote = match (remote, &found) {
                (Some(r), _) if !r.mac.is_empty() => Some(r),
                (Some(_), Some(f)) => f.source.clone(),
                (Some(r), None) => {
                    return Err(format!(
                        "no I-Am from device {} on network {} through the router; set params.mac",
                        p.device_instance.unwrap_or_default(),
                        r.network
                    ))
                }
                (None, _) => None,
            };
            link.set_peer(Peer { addr, remote });
            found
        };
        let info = match found {
            Some(f) => DeviceInfo {
                instance: f.i_am.device.instance,
                max_apdu: f.i_am.max_apdu,
                segmentation: f.i_am.segmentation,
                vendor: Some(f.i_am.vendor),
            },
            None => self.ask_device(&mut link).await?,
        };
        if let Some(want) = p.device_instance {
            if info.instance != want {
                return Err(format!("the device answering is instance {}, not {want}", info.instance));
            }
        }
        let reached = link.peer().map(|p| SocketAddr::V4(p.addr));
        Ok(Session { link, reached, push: None, info, subscriptions: HashMap::new(), object_list: None })
    }

    /// What I-Am would have said, read from the device object (a device that broadcasts its I-Am to another port,
    /// or does not answer a unicast Who-Is).
    async fn ask_device(&mut self, link: &mut Link) -> Result<DeviceInfo, String> {
        let timeout = self.timeout();
        let object = ObjectId::device(self.params.device_instance.unwrap_or(MAX_INSTANCE));
        let max_apdu = self.params.max_apdu;
        let ask = |property: u32| service::Request::ReadProperty { object, property: PropertyRef::new(property) };
        let request = ask(property::OBJECT_IDENTIFIER);
        let reply = link
            .confirmed(&request, max_apdu, false, timeout)
            .await
            .map_err(|e| format!("no I-Am, and reading the device object failed: {}", e.text(timeout)))?;
        let Reply::Data(data) = reply else { return Err("a SimpleACK to a read of the device object".into()) };
        let instance = match service::parse_read_property_ack(&data).map_err(|e| e.0)?.value {
            PropertyValue::Values(v) => match v.as_slice() {
                [BacValue::ObjectId(o)] if o.object_type == names::DEVICE => o.instance,
                _ => return Err("the device object has no device identifier".into()),
            },
            PropertyValue::Error { class, code } => return Err(names::error_text(class, code)),
        };
        // a device that does not say is taken to accept 480 bytes and not to segment
        let mut info = DeviceInfo { instance, max_apdu: 480, segmentation: segmentation::NONE, vendor: None };
        let object = ObjectId::device(instance);
        for id in [property::MAX_APDU_LENGTH_ACCEPTED, property::SEGMENTATION_SUPPORTED] {
            let request = service::Request::ReadProperty { object, property: PropertyRef::new(id) };
            let Ok(Reply::Data(data)) = link.confirmed(&request, max_apdu, false, timeout).await else { continue };
            let Ok(r) = service::parse_read_property_ack(&data) else { continue };
            let PropertyValue::Values(v) = r.value else { continue };
            let Some(n) = v.first().and_then(BacValue::as_unsigned).and_then(|n| u32::try_from(n).ok()) else {
                continue;
            };
            if id == property::MAX_APDU_LENGTH_ACCEPTED {
                info.max_apdu = n;
            } else {
                info.segmentation = n;
            }
        }
        Ok(info)
    }
}

fn entry_mut(session: &mut Session, object: ObjectId) -> &mut Subscription {
    session.subscriptions.entry(object).or_default()
}

/// The first `n` properties of a batch, and the rest.
fn halves(batch: &[ReadSpec], n: usize) -> (Vec<ReadSpec>, Vec<ReadSpec>) {
    let (mut first, mut rest) = (Vec::new(), Vec::new());
    let mut left = n;
    for s in batch {
        let take = left.min(s.properties.len());
        left -= take;
        if take > 0 {
            first.push(ReadSpec { object: s.object, properties: s.properties[..take].to_vec() });
        }
        if take < s.properties.len() {
            rest.push(ReadSpec { object: s.object, properties: s.properties[take..].to_vec() });
        }
    }
    (first, rest)
}

#[async_trait]
impl Driver for BacnetDriver {
    fn name(&self) -> &'static str {
        "bacnet_ip"
    }

    fn plan(&self, tags: &[&Tag]) -> Plan {
        self.plan_tags(tags.iter().copied())
    }

    fn connected(&self) -> bool {
        self.session.is_some()
    }

    fn reports_connection(&self) -> bool {
        true
    }

    /// A subscribed value keeps the arrival time of its last notification as `source_ts`, which says nothing about
    /// when it was last known to hold: staleness is counted from the read.
    fn stale_by_read_time(&self) -> bool {
        true
    }

    /// Registration, Who-Is and up to three reads of the device object.
    fn connect_timeout(&self) -> Option<Duration> {
        Some(self.timeout() * 5 + Duration::from_secs(1))
    }

    fn peer_address(&self) -> Option<SocketAddr> {
        self.session.as_ref().and_then(|s| s.reached)
    }

    async fn connect(&mut self) -> Result<(), DriverError> {
        self.close().await;
        match self.open().await {
            Ok(session) => {
                let i = session.info;
                debug!(device = %self.device.id, device_instance = i.instance, max_apdu = i.max_apdu, segmentation = i.segmentation, local_port = session.link.local_port(), "bacnet_ip.connect");
                let apdu = u16::try_from(i.max_apdu).unwrap_or(1476).clamp(50, 1476);
                self.shared.peer_apdu.store(apdu, Ordering::Relaxed);
                self.shared.single.store(false, Ordering::Relaxed);
                self.shared.faults.store(false, Ordering::Relaxed);
                self.session = Some(session);
                Ok(())
            }
            Err(reason) => {
                debug!(device = %self.device.id, reason = %reason, "bacnet_ip.connect_failed");
                Err(DriverError::ConnectionLost(format!("{}: connect failed: {reason}", self.where_())))
            }
        }
    }

    /// Cancels the subscriptions (without waiting; they would expire anyway) and drops the socket.
    async fn close(&mut self) {
        let (process, max_apdu) = (self.shared.process, self.params.max_apdu);
        let Some(mut session) = self.session.take() else { return };
        let subscribed: Vec<ObjectId> =
            session.subscriptions.iter().filter(|(_, s)| s.renew_at.is_some()).map(|(o, _)| *o).collect();
        for object in subscribed {
            session.link.tell(&service::Request::SubscribeCov { process, object, lifetime: None }, max_apdu).await;
        }
        debug!(device = %self.device.id, "bacnet_ip.close");
    }

    async fn read(&mut self, block: &dyn Block) -> ReadResult {
        let Some(block) = block.as_any().downcast_ref::<BacnetBlock>() else {
            return Err(DriverError::Other("bacnet_ip cannot read a block of another driver".into()));
        };
        if self.session.is_none() {
            return Err(self.not_connected());
        }
        let what = block.request.describe();
        let (results, at) = match &block.request {
            Request::Read(objects) => match self.poll(objects).await {
                Ok(r) => (r, now_utc()),
                Err(e) => return Err(self.error(e, &what)),
            },
            Request::Cov(object) => match self.read_subscribed(object).await {
                Ok(x) => x,
                Err(e) => return Err(self.error(e, &what)),
            },
        };
        let mut out = HashMap::with_capacity(block.tags.len());
        for object in block.request.objects() {
            values_of_object(object, &results, at, &self.device.id, &mut out);
        }
        Ok(out)
    }

    /// COV on the push path (D-493): one SubscribeCOV per object, the notifications reaching the sink from the
    /// hub's receive task. An object the device refuses, or that has a tag on a property a notification does not
    /// carry, is refused and polled.
    async fn subscribe(&mut self, request: &SubscribeRequest, sink: PushSink) -> Result<Subscribed, DriverError> {
        if self.session.is_none() {
            return Err(self.not_connected());
        }
        let mut order = Vec::new();
        let mut objects = HashMap::new();
        for block in request.groups.iter().flat_map(|g| &g.blocks) {
            let Some(BacnetBlock { request: Request::Cov(read), .. }) = block.as_any().downcast_ref::<BacnetBlock>()
            else {
                continue;
            };
            if objects.insert(read.object, read.clone()).is_none() {
                order.push(read.object);
            }
        }
        let push = Arc::new(CovPush {
            sink,
            device: self.device.id.clone(),
            order: order.clone(),
            objects,
            pending: Mutex::default(),
        });
        {
            let heard = push.clone();
            let Some(session) = self.session.as_mut() else { return Err(self.not_connected()) };
            session.link.set_listener(Some(Arc::new(move |object, values| heard.notified(object, values))));
            session.push = Some(push.clone());
        }
        let mut refused = BTreeMap::new();
        let mut live = 0usize;
        for object in order {
            let read = &push.objects[&object];
            let why = if read.items.iter().any(|i| !notifiable(i.property)) {
                if let Some(session) = self.session.as_mut() {
                    let state = entry_mut(session, object);
                    state.refused = true;
                    state.why = Some("a notification carries only the present value and the status flags".into());
                }
                Some("COV notifications carry only the present value and the status flags".to_string())
            } else {
                match self.cov_subscribe(object, false).await {
                    Ok(true) => None,
                    Ok(false) => {
                        let session = self.session.as_ref();
                        let why = session.and_then(|s| s.subscriptions.get(&object)).and_then(|s| s.why.clone());
                        Some(format!("the device refused SubscribeCOV: {}", why.unwrap_or_default()))
                    }
                    Err(e) => return Err(self.error(e, &format!("SubscribeCOV {}", object.label()))),
                }
            };
            match why {
                Some(why) => refused.extend(read.tags().map(|t| (t.clone(), why.clone()))),
                None => live += 1,
            }
        }
        let lifetime = Duration::from_secs(u64::from(self.params.cov_lifetime));
        Ok(Subscribed {
            refused,
            // renewed at half the lifetime, which is a sign of life: a quarter of it is the grace
            keepalive: (live > 0).then(|| lifetime * 3 / 4),
            service_in: if live > 0 { self.next_service() } else { None },
        })
    }

    /// Renewals, the read of a quiet object, and the read a notification asked for (D-493). At most
    /// `SERVICE_BATCH` requests a call.
    async fn service(&mut self) -> Result<Option<Duration>, DriverError> {
        let Some(push) = self.session.as_ref().and_then(|s| s.push.clone()) else { return Ok(None) };
        let mut requests = 0usize;
        let mut answered = false;
        for object in push.order.iter().copied() {
            let Some(read) = push.objects.get(&object) else { continue };
            let due = match self.session.as_ref() {
                Some(session) => self.due_at(session, &push, object).is_some_and(|at| at <= Instant::now()),
                None => return Err(self.not_connected()),
            };
            if !due {
                continue;
            }
            if requests >= SERVICE_BATCH {
                return Ok(Some(Duration::from_millis(10)));
            }
            let what = format!("{} {}", self.where_(), object.label());
            // 1. the subscription: renewed at half its lifetime, or made again after it was found lost
            let renew = match self.session.as_ref() {
                Some(session) => {
                    session.subscriptions.get(&object).and_then(|s| s.renew_at).is_none_or(|at| Instant::now() >= at)
                }
                None => return Err(self.not_connected()),
            };
            if renew {
                requests += 1;
                match self.cov_subscribe(object, false).await {
                    Ok(true) => answered = true,
                    Ok(false) => {
                        return Err(DriverError::Comm(format!("{what}: the device no longer takes SubscribeCOV")))
                    }
                    Err(e) => return Err(self.error(e, &format!("renewing the subscription of {}", object.label()))),
                }
            }
            // 2. a read: a notification asked for it, or the object has been quiet
            let asked = push.lock_pending().remove(&object);
            let quiet_due = match self.session.as_ref() {
                Some(session) => {
                    let state = session.subscriptions.get(&object).cloned().unwrap_or_default();
                    let notice = session.link.notice(object);
                    let quiet = Duration::from_secs(u64::from(self.params.cov_poll));
                    let since = [state.confirmed_at, notice.as_ref().map(|n| n.heard)].into_iter().flatten().max();
                    match (since, state.subscribed_at) {
                        (Some(at), _) => !quiet.is_zero() && at.elapsed() >= quiet,
                        (None, Some(at)) => at.elapsed() >= self.settle(),
                        (None, None) => true,
                    }
                }
                None => return Err(self.not_connected()),
            };
            if asked || quiet_due {
                requests += 1;
                let notice = self.session.as_ref().and_then(|s| s.link.notice(object));
                let results = match self.check_object(read, notice.as_ref(), quiet_due).await {
                    Ok(r) => r,
                    Err(e) => return Err(self.error(e, &format!("reading {}", object.label()))),
                };
                push.deliver(read, &results, now_utc());
                answered = true;
            }
        }
        if answered {
            push.sink.alive();
        }
        Ok(self.next_service())
    }

    /// The device object: vendor, model, firmware, name. Empty when not connected; never fails.
    async fn identity(&mut self) -> Map<String, Json> {
        let Some(info) = self.info() else { return Map::new() };
        let object = ObjectId::device(info.instance);
        let wanted = [
            ("vendor", property::VENDOR_NAME),
            ("model", property::MODEL_NAME),
            ("firmware", property::FIRMWARE_REVISION),
            ("object_name", property::OBJECT_NAME),
        ];
        let spec = ReadSpec { object, properties: wanted.iter().map(|w| PropertyRef::new(w.1)).collect() };
        let results = self.read_specs(&[spec]).await.unwrap_or_default();
        let mut out = Map::new();
        for (key, id) in wanted {
            if let Some([BacValue::Text(s)]) = values_of(&results, object, id) {
                out.insert(key.into(), json!(s));
            }
        }
        out.insert("device_instance".into(), json!(info.instance));
        if let Some(v) = info.vendor {
            out.insert("vendor_id".into(), json!(v));
        }
        out.insert("max_apdu".into(), json!(info.max_apdu));
        let names = ["both", "transmit", "receive", "none"];
        out.insert("segmentation".into(), json!(names.get(info.segmentation as usize).unwrap_or(&"unknown")));
        info!(device = %self.device.id, device_instance = info.instance, "bacnet_ip.identity");
        out
    }

    async fn browse(&mut self, request: &BrowseRequest) -> Result<BrowseResult, DriverError> {
        if self.session.is_none() {
            return Err(self.not_connected());
        }
        self.browse_objects(request).await
    }
}
