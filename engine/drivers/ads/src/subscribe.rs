//! `update_mode: subscribe` (D-497): the driver's side of the push path. `subscribe` resolves the notified tags to places,
//! adds one notification for each distinct place, reads the places once and hands the values and everything that arrived
//! meanwhile to the [`Listener`]; `service` is the subscription's own wire work (a state check that finds a dead
//! connection, a symbol version check, and a read of the notified places that finds a router that stopped reporting);
//! `end_subscription` deletes the notifications.
//!
//! What it sends, all of it read-side: AddDeviceNotification and DeleteDeviceNotification (they make and remove a
//! subscription on the router and change no variable), Read (the initial values and the checks) and ReadState (the
//! keep-alive). `tests/read_only.rs` pins the commands the codec can build; `tests/push.rs` counts what reached the PLC.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use opentag_core::config::DType;
use opentag_core::driver::{Driver, DriverError, SubscribeRequest, Subscribed};
use opentag_core::push::PushSink;

use crate::codec::{Answer, Refusal, Request};
use crate::conn::{ConnError, Receiver};
use crate::notify::{Entry, Listener, PlaceRead};
use crate::plan::{self, Work};
use crate::{AdsBlock, AdsDriver, Asked};

/// The shortest time between two service calls.
const MIN_SERVICE: Duration = Duration::from_millis(10);

/// What a subscription keeps between calls.
pub(crate) struct Sub {
    listener: Arc<Listener>,
    sink: PushSink,
    /// The ADS state when the subscription was made: a change means the PLC was stopped or restarted, and the router
    /// has forgotten the notifications of a runtime that went away.
    ads_state: Option<u16>,
    next_keepalive: Option<Instant>,
    next_version: Option<Instant>,
    next_check: Option<Instant>,
    /// When a place that a check found changed must have been reported by a notification, or the router has forgotten it.
    recheck_at: Option<Instant>,
}

/// What the subscription has done, for the device's identity.
pub(crate) struct SubCounts {
    pub handles: usize,
    pub samples: u64,
    pub unknown: u64,
    pub unreported: u64,
}

impl Sub {
    pub(crate) fn counts(&self) -> SubCounts {
        let c = self.listener.counts();
        SubCounts {
            handles: self.listener.handles().len(),
            samples: c.samples,
            unknown: c.unknown,
            unreported: c.unreported,
        }
    }

    fn next_due(&self) -> Option<Instant> {
        [self.next_keepalive, self.next_version, self.next_check, self.recheck_at].into_iter().flatten().min()
    }
}

/// What the device refuses with when it cannot take any more notifications, or none at all: asking again for the others
/// would be refused the same way.
fn refuses_all(code: u32) -> bool {
    matches!(code, 0x701 | 0x70A | 0x713 | 0x716)
}

impl AdsDriver {
    fn reply_seq(&self) -> u64 {
        self.conn.as_ref().map_or(0, |c| c.last_reply_seq())
    }

    /// The notified tags' places: one entry for each distinct index group, offset and length, and the tags that cannot
    /// be notified with the reason (they stay polled, and a Read gives them the quality it always did).
    async fn notification_entries(
        &mut self,
        request: &SubscribeRequest,
        refused: &mut BTreeMap<String, String>,
    ) -> Result<(Vec<Entry>, bool), DriverError> {
        let mut wants: Vec<plan::Want> = Vec::new();
        let mut bases: HashMap<String, u32> = HashMap::new();
        let mut symbols = false;
        for block in request.groups.iter().flat_map(|g| g.blocks.iter()) {
            let Some(b) = block.as_any().downcast_ref::<AdsBlock>() else { continue };
            match &b.work {
                Work::Spans(spans) => {
                    for span in spans {
                        for s in &span.slices {
                            let mut slice = s.clone();
                            slice.at = 0;
                            wants.push(plan::Want {
                                group: span.group,
                                offset: span.offset + s.at as u32,
                                len: s.len as u32,
                                slice,
                            });
                        }
                    }
                }
                Work::Symbols(syms) => {
                    symbols = true;
                    let r = self.resolve_symbols(syms).await?;
                    wants.extend(r.wants);
                    bases.extend(r.bases);
                    refused.extend(r.failed);
                }
            }
        }
        let max = self.params.notify_max_bytes;
        let mut index: HashMap<(u32, u32, u32), usize> = HashMap::new();
        let mut entries: Vec<Entry> = Vec::new();
        for w in wants {
            if w.len as usize > max {
                refused.insert(
                    w.slice.tag.clone(),
                    format!(
                        "{} bytes are more than a notification may carry (params.notify_max_bytes {max}): the tag is polled",
                        w.len
                    ),
                );
                continue;
            }
            let key = (w.group, w.offset, w.len);
            let i = *index.entry(key).or_insert_with(|| {
                entries.push(Entry { group: w.group, offset: w.offset, length: w.len, slices: Vec::new() });
                entries.len() - 1
            });
            let base = bases.get(&w.slice.tag).copied();
            entries[i].slices.push((w.slice, base));
        }
        Ok((entries, symbols))
    }

    /// Read these places (merged where they are close, as a scan does) and say, for each, the bytes or the device's
    /// refusal, and the number of the frame that carried the answer.
    pub(crate) async fn read_places(
        &mut self,
        places: &[(usize, (u32, u32, u32))],
    ) -> Result<Vec<PlaceRead>, DriverError> {
        let wants: Vec<plan::Want> = places
            .iter()
            .map(|(i, (group, offset, len))| plan::Want {
                group: *group,
                offset: *offset,
                len: *len,
                slice: plan::Slice {
                    tag: i.to_string(),
                    dtype: DType::Uint8, // the bytes are compared, nothing is decoded
                    at: 0,
                    len: *len as usize,
                    bit: None,
                    dims: None,
                },
            })
            .collect();
        let spans = plan::merge(wants, self.params.max_gap, self.params.max_read_bytes);
        let mut out = Vec::with_capacity(places.len());
        let what = "read notified places";
        for span in &spans {
            let index = |s: &plan::Slice| s.tag.parse::<usize>().expect("an entry number");
            match self.read_bytes(span.group, span.offset, span.length, what).await? {
                Asked::Data(d) => {
                    let seq = self.reply_seq();
                    for s in &span.slices {
                        let result = d.get(s.at..s.at + s.len).map(<[u8]>::to_vec).ok_or(0x705);
                        out.push(PlaceRead { entry: index(s), result, seq });
                    }
                }
                Asked::Code(_) if span.slices.len() > 1 => {
                    // one bad place must not take its neighbours with it
                    for s in &span.slices {
                        let len = s.len as u32;
                        let result = match self.read_bytes(span.group, span.offset + s.at as u32, len, what).await? {
                            Asked::Data(d) if d.len() >= s.len => Ok(d),
                            Asked::Data(_) => Err(0x705),
                            Asked::Code(c) => Err(c),
                        };
                        out.push(PlaceRead { entry: index(s), result, seq: self.reply_seq() });
                    }
                }
                Asked::Code(code) => {
                    let seq = self.reply_seq();
                    for s in &span.slices {
                        out.push(PlaceRead { entry: index(s), result: Err(code), seq });
                    }
                }
            }
        }
        Ok(out)
    }

    /// `Driver::subscribe`.
    pub(crate) async fn subscribe_to(
        &mut self,
        request: &SubscribeRequest,
        sink: PushSink,
    ) -> Result<Subscribed, DriverError> {
        if !self.params.subscribe {
            return Ok(Subscribed {
                refused: request
                    .tags()
                    .map(|t| (t.clone(), "the device is polled (update_mode poll)".to_string()))
                    .collect(),
                ..Subscribed::default()
            });
        }
        if !self.connected() {
            return Err(DriverError::ConnectionLost(format!("{}: not connected", self.where_())));
        }
        self.end_subscription().await;
        let mut refused: BTreeMap<String, String> = BTreeMap::new();
        let (entries, symbols) = self.notification_entries(request, &mut refused).await?;
        let tag_lists: Vec<Vec<String>> = entries.iter().map(|e| e.tags().cloned().collect()).collect();
        let places: Vec<(u32, u32, u32)> = entries.iter().map(Entry::key).collect();
        let listener = Listener::new(sink.clone(), self.params.zone, entries);
        // from here on the connection hands every notification to the listener, which holds them until the values are in
        let receiver: Arc<dyn Receiver> = listener.clone();
        if let Some(c) = self.conn.as_ref() {
            c.set_receiver(receiver);
        }
        let (cycle_ms, max_delay_ms) = (self.params.notify_cycle_ms, self.params.notify_max_delay_ms);
        let mut stop: Option<String> = None;
        let mut added = 0usize;
        for (i, (group, offset, length)) in places.iter().copied().enumerate() {
            let why = if let Some(why) = &stop {
                why.clone()
            } else {
                let add = Request::AddDeviceNotification { group, offset, length, max_delay_ms, cycle_ms };
                match self.ask(add, "add notification").await? {
                    Ok(Answer::Handle(handle)) => {
                        listener.set_handle(i, handle);
                        added += 1;
                        continue;
                    }
                    Ok(other) => {
                        return Err(DriverError::Comm(format!(
                            "{}: add notification: unexpected answer {other:?}",
                            self.where_()
                        )))
                    }
                    Err(code) => {
                        let why = format!(
                            "the PLC did not accept a notification for {group:#x}:{offset:#x} ({length} bytes): {}; the tag is polled",
                            crate::codec::error_text(code)
                        );
                        if refuses_all(code) {
                            stop = Some(format!(
                                "the PLC accepted {added} notifications and then refused: {}; the tag is polled",
                                crate::codec::error_text(code)
                            ));
                        }
                        why
                    }
                }
            };
            for tag in &tag_lists[i] {
                refused.insert(tag.clone(), why.clone());
            }
        }
        // the current value of every notified place, read after the notifications were added
        let notified = listener.notified();
        let reads = self.read_places(&notified).await?;
        listener.release(reads);
        sink.alive();
        let now = Instant::now();
        let p = &self.params;
        let ads_state = if p.keepalive_s > 0 && added > 0 {
            match self.ask(Request::ReadState, "subscribe").await? {
                Ok(Answer::State { ads, .. }) => Some(ads),
                _ => None,
            }
        } else {
            None
        };
        let p = &self.params;
        let some = |secs: u64, on: bool| (secs > 0 && on).then(|| now + Duration::from_secs(secs));
        let sub = Sub {
            listener,
            sink,
            ads_state,
            next_keepalive: some(p.keepalive_s, added > 0),
            next_version: some(p.symbol_check_s, added > 0 && symbols),
            next_check: some(p.notify_check_s, added > 0),
            recheck_at: None,
        };
        let service_in = sub.next_due().map(|t| t.saturating_duration_since(now).max(MIN_SERVICE));
        let keepalive = (p.keepalive_s > 0 && added > 0)
            .then(|| Duration::from_secs(p.keepalive_s) * 2 + self.timeout() * 3 + self.settle());
        info!(device = %self.device.id, notifications = added, refused = refused.len(), "ads.notifications");
        self.sub = Some(sub);
        Ok(Subscribed { refused, keepalive, service_in })
    }

    /// How long a change may take to be reported by a notification that works: the cycle, the delay and a request.
    fn settle(&self) -> Duration {
        Duration::from_millis(u64::from(self.params.notify_cycle_ms) + u64::from(self.params.notify_max_delay_ms) + 100)
            + self.timeout()
    }

    /// `Driver::service`: the keep-alive, the symbol version, the check read and the verdict on a place a check found
    /// changed, each when it is due. An `Err` makes the worker close the connection (which deletes the notifications)
    /// and connect and subscribe again, which adds them all again with the symbols looked up afresh.
    pub(crate) async fn service_subscription(&mut self) -> Result<Option<Duration>, DriverError> {
        let Some(sub) = self.sub.as_ref() else { return Ok(None) };
        if !self.connected() {
            return Err(DriverError::ConnectionLost(format!("{}: not connected", self.where_())));
        }
        let now = Instant::now();
        let due = |t: Option<Instant>| t.is_some_and(|t| t <= now);
        let (keepalive_due, version_due, check_due, recheck_due) =
            (due(sub.next_keepalive), due(sub.next_version), due(sub.next_check), due(sub.recheck_at));
        let (listener, sink, baseline) = (sub.listener.clone(), sub.sink.clone(), sub.ads_state);

        if keepalive_due {
            match self.ask(Request::ReadState, "keepalive").await? {
                Ok(Answer::State { ads, .. }) => {
                    if baseline.is_some_and(|b| b != ads) {
                        return Err(DriverError::ConnectionLost(format!(
                            "{}: the ADS state changed from {} to {}: the PLC may have restarted and its router forgot the notifications, they are added again",
                            self.where_(),
                            crate::codec::state_name(baseline.unwrap_or(0)),
                            crate::codec::state_name(ads)
                        )));
                    }
                    sink.alive();
                }
                Ok(other) => {
                    return Err(DriverError::Comm(format!("{}: keepalive: unexpected answer {other:?}", self.where_())))
                }
                Err(code) => {
                    return Err(DriverError::Comm(format!(
                        "{}: keepalive: ReadState refused: {}",
                        self.where_(),
                        crate::codec::error_text(code)
                    )))
                }
            }
            let every = Duration::from_secs(self.params.keepalive_s);
            if let Some(s) = self.sub.as_mut() {
                s.next_keepalive = Some(Instant::now() + every);
            }
        }
        if version_due {
            let changed = match (self.symbol_version().await, self.version) {
                (Some(now_v), Some(then)) => now_v != then,
                _ => false,
            };
            if changed {
                return Err(DriverError::ConnectionLost(format!(
                    "{}: the symbol table changed (an online change or a download): the notifications are added again",
                    self.where_()
                )));
            }
            let every = Duration::from_secs(self.params.symbol_check_s);
            if let Some(s) = self.sub.as_mut() {
                s.next_version = Some(Instant::now() + every);
            }
        }
        if recheck_due {
            if let Some(what) = listener.dead_suspect() {
                warn!(device = %self.device.id, place = %what, "ads.notification_missing");
                return Err(DriverError::ConnectionLost(format!(
                    "{}: the value of {what} changed and no notification followed: the router no longer reports it, the notifications are added again",
                    self.where_()
                )));
            }
            if let Some(s) = self.sub.as_mut() {
                s.recheck_at = None;
            }
        }
        if check_due {
            let reads = self.read_places(&listener.notified()).await?;
            let changed = listener.check(reads);
            sink.alive();
            let (every, settle) = (Duration::from_secs(self.params.notify_check_s), self.settle());
            if changed > 0 {
                debug!(device = %self.device.id, changed, "ads.check_found_unreported");
            }
            if let Some(s) = self.sub.as_mut() {
                s.next_check = Some(Instant::now() + every);
                if changed > 0 && s.recheck_at.is_none() {
                    s.recheck_at = Some(Instant::now() + settle);
                }
            }
        }
        let next = self.sub.as_ref().and_then(Sub::next_due);
        Ok(next.map(|t| t.saturating_duration_since(Instant::now()).max(MIN_SERVICE)))
    }

    /// Delete the notifications of this connection, best effort and within one request budget: a clean stop leaves
    /// nothing in the router, and a connection that is gone has taken them with it.
    pub(crate) async fn end_subscription(&mut self) {
        let Some(sub) = self.sub.take() else { return };
        let budget = self.timeout();
        let Some(conn) = self.conn.as_mut() else { return };
        let started = Instant::now();
        let mut deleted = 0;
        for handle in sub.listener.handles() {
            let Some(left) = budget.checked_sub(started.elapsed()) else { break };
            if !conn.is_open() {
                break;
            }
            match tokio::time::timeout(left, conn.request(&Request::DeleteDeviceNotification { handle })).await {
                Ok(Ok(_)) | Ok(Err(ConnError::Refused(Refusal::Ads(_)))) => deleted += 1,
                _ => break,
            }
        }
        debug!(device = %self.device.id, deleted, "ads.notifications_deleted");
    }
}
