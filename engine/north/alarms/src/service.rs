//! The running alarms of one node: the definitions at work, their records, and the file they survive in. One lock; the
//! engine task feeds it readings and time, the API reads it and acknowledges. Nothing here can reach a device.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use opentag_core::time::Timestamp;
use serde_json::Value as Json;
use tokio::sync::{broadcast, Notify};
use tracing::{error, info, warn};

use opentag_core::config::alarms::{AlarmSpec, AlarmsNodeCfg, ConditionKind};
use opentag_core::config::{Channel, Stations};
use opentag_core::sync::lock;
use opentag_core::value::{iso_utc, mono, now_utc, TagValue};

use crate::machine::{AckError, AlarmState, Event};
use crate::monitor::{Monitor, Transition};
use crate::record::{HistoryRow, Record};
use crate::store::{HistoryQuery, Store, StoreError, Write};

/// The two clocks a change needs: a monotonic one for delays, the wall clock for records.
#[derive(Debug, Clone, Copy)]
pub struct Now {
    pub ms: i64,
    pub utc: Timestamp,
}

impl Now {
    pub fn real() -> Now {
        Now { ms: (mono() * 1000.0) as i64, utc: now_utc() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sort {
    #[default]
    Severity,
    Since,
    Tag,
    State,
}

/// Filters shared by the active list and ack-all.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    /// Empty: every state but `cleared`.
    pub states: Vec<AlarmState>,
    pub min_severity: Option<i64>,
    pub alarm: Option<String>,
    /// Substring of the tag path, case ignored.
    pub tag: Option<String>,
    /// Only the alarms of tags of these stations; `None`: all there are.
    pub only: Option<&'static Stations>,
}

impl Filter {
    fn matches(&self, r: &Record) -> bool {
        self.only.is_none_or(|only| only.show(&r.tag))
            && r.state != AlarmState::Cleared
            && (self.states.is_empty() || self.states.contains(&r.state))
            && self.min_severity.is_none_or(|s| r.severity >= s)
            && self.alarm.as_ref().is_none_or(|a| *a == r.alarm)
            && self.tag.as_ref().is_none_or(|t| r.tag.to_lowercase().contains(&t.to_lowercase()))
    }
}

#[derive(Debug, Clone, Default)]
pub struct ActiveQuery {
    pub filter: Filter,
    pub sort: Sort,
    /// `None`: the sort's natural order (highest severity first, newest first, A to Z).
    pub descending: Option<bool>,
    pub limit: Option<usize>,
    pub offset: usize,
}

/// Counts over every condition that is not cleared and may be seen, whatever the other filters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    pub active: usize,
    pub acknowledged: usize,
    pub unacked_cleared: usize,
    pub highest_severity: Option<i64>,
}

impl Summary {
    pub fn unacknowledged(&self) -> usize {
        self.active + self.unacked_cleared
    }
}

#[derive(Debug)]
pub struct ActivePage {
    pub items: Vec<Record>,
    /// How many match the filters.
    pub total: usize,
    pub summary: Summary,
}

#[derive(Debug, thiserror::Error)]
pub enum AckFailure {
    #[error("there is no alarm condition {0:?}")]
    NotFound(String),
    #[error("{0}")]
    Refused(AckError),
    /// The audit line could not be written: nothing was acknowledged.
    #[error("the audit log cannot be written, so nothing was acknowledged: {0}")]
    Audit(String),
    #[error("the alarm file cannot be written: {0}")]
    Store(#[from] StoreError),
}

struct Slot {
    monitor: Monitor,
}

struct Core {
    store: Store,
    /// Events wait to be published (the node's `alarms.mqtt`).
    publish: bool,
    /// The enabled definitions, by id.
    slots: BTreeMap<String, Slot>,
    /// device id -> tag name -> ids of the definitions that watch it.
    watched: HashMap<String, HashMap<String, Vec<String>>>,
    records: BTreeMap<String, Record>,
    /// Every history row, as it is committed (see [`Service::subscribe`]).
    rows: broadcast::Sender<HistoryRow>,
}

/// Rows a subscriber may be behind by before it loses some (and is told so).
const ROW_BACKLOG: usize = 1024;

pub struct Service {
    core: Mutex<Core>,
    changed: Notify,
}

fn log(row: &HistoryRow) {
    let r = &row.record;
    macro_rules! line {
        ($level:ident, $name:literal) => {
            $level!(
                alarm = %r.key,
                device = r.device(),
                tag = %r.tag,
                state = r.state.as_str(),
                alarm_severity = r.severity,
                occurrence = r.occurrence,
                who = row.who.as_deref(),
                $name
            )
        };
    }
    match row.event {
        Event::Activated => line!(warn, "alarm.activated"),
        Event::Cleared => line!(info, "alarm.cleared"),
        Event::Acknowledged => line!(info, "alarm.acknowledged"),
        Event::Removed => line!(info, "alarm.removed"),
        Event::Disabled => line!(info, "alarm.disabled"),
    }
}

fn blank(spec: &AlarmSpec, condition: ConditionKind) -> Record {
    Record {
        key: spec.key(condition),
        alarm: spec.id.clone(),
        condition,
        tag: spec.tag.clone(),
        state: AlarmState::Cleared,
        severity: spec.severity_of(condition),
        message: spec.message_of(condition),
        value: Json::Null,
        quality: "stale".into(),
        occurrence: 0,
        active_since: None,
        cleared_at: None,
        ack_by: None,
        ack_at: None,
        comment: None,
        last_change: String::new(),
    }
}

/// How often the tag is polled, for a rate of change alarm.
fn scan_ms(channels: &[Channel], spec: &AlarmSpec) -> i64 {
    let device = channels.iter().flat_map(|c| c.devices.iter()).find(|d| d.id == spec.device_id());
    device.map_or(0, |d| {
        let tag = d.tags.iter().find(|t| t.name == spec.tag_name()).and_then(|t| t.scan_ms).filter(|ms| *ms > 0);
        tag.unwrap_or(d.scan_ms).max(d.min_scan_ms)
    })
}

impl Core {
    /// Hand the committed rows to whoever follows the service (nobody is not an error).
    fn announce(&self, rows: &[HistoryRow]) {
        for row in rows {
            let _ = self.rows.send(row.clone());
        }
    }

    /// Persist, log and return the history rows. A failed write keeps the changes in memory and says so.
    fn commit(&mut self, writes: Vec<Write>) -> Vec<HistoryRow> {
        match self.store.apply(&writes, self.publish) {
            Ok(rows) => {
                rows.iter().for_each(log);
                self.announce(&rows);
                rows
            }
            Err(e) => {
                error!(error = %e, changes = writes.len(), "alarm.persist_failed");
                Vec::new()
            }
        }
    }

    /// The records follow the transitions of one definition.
    fn follow(&mut self, id: &str, transitions: &[Transition], now: Now, writes: &mut Vec<Write>) {
        let Some(slot) = self.slots.get(id) else { return };
        let spec = slot.monitor.spec();
        let at = iso_utc(now.utc);
        for t in transitions {
            let key = spec.key(t.condition);
            let mut r = self.records.get(&key).cloned().unwrap_or_else(|| blank(spec, t.condition));
            r.tag = spec.tag.clone();
            r.severity = spec.severity_of(t.condition);
            r.message = spec.message_of(t.condition);
            r.state = t.state;
            r.occurrence = t.occurrence;
            r.last_change = at.clone();
            if let Some(last) = slot.monitor.last() {
                r.value = last.value.as_ref().map_or(Json::Null, |v| v.to_json());
                r.quality = last.quality.as_str().into();
            }
            match t.event {
                Event::Activated => {
                    r.active_since = Some(at.clone());
                    r.cleared_at = None;
                    r.ack_by = None;
                    r.ack_at = None;
                    r.comment = None;
                }
                Event::Cleared => r.cleared_at = Some(at.clone()),
                Event::Acknowledged | Event::Removed | Event::Disabled => {}
            }
            self.records.insert(key, r.clone());
            writes.push(Write { record: r, event: Some(t.event), who: None, delete: false });
        }
    }

    /// The record after an acknowledgement.
    fn acknowledged(r: &Record, who: &str, comment: Option<&str>, now: Now) -> Record {
        let at = iso_utc(now.utc);
        Record {
            state: if r.state == AlarmState::Active { AlarmState::Acknowledged } else { AlarmState::Cleared },
            ack_by: Some(who.into()),
            ack_at: Some(at.clone()),
            comment: comment.filter(|c| !c.is_empty()).map(str::to_string),
            last_change: at,
            ..r.clone()
        }
    }

    /// Write the acknowledgements, then let the machines know.
    fn acknowledge(&mut self, records: &[Record], who: &str) -> Result<Vec<HistoryRow>, StoreError> {
        let writes: Vec<Write> = records
            .iter()
            .map(|r| Write {
                record: r.clone(),
                event: Some(Event::Acknowledged),
                who: Some(who.into()),
                delete: false,
            })
            .collect();
        let rows = self.store.apply(&writes, self.publish)?;
        rows.iter().for_each(log);
        self.announce(&rows);
        for r in records {
            if let Some(slot) = self.slots.get_mut(&r.alarm) {
                // checked by the caller under the same lock
                let _ = slot.monitor.ack(r.condition, Some(r.occurrence));
            }
            self.records.insert(r.key.clone(), r.clone());
        }
        Ok(rows)
    }
}

impl Service {
    /// Open the alarm file and what it remembers. Nothing is evaluated until [`Service::configure`].
    pub fn open(path: &Path, cfg: &AlarmsNodeCfg) -> Result<Arc<Service>, StoreError> {
        let store = Store::open(path, cfg.history_max_rows)?;
        let records: BTreeMap<String, Record> = store.states()?.into_iter().map(|r| (r.key.clone(), r)).collect();
        let standing = records.values().filter(|r| r.state != AlarmState::Cleared).count();
        info!(path = %path.display(), standing, "alarm.store_opened");
        let (rows, _) = broadcast::channel(ROW_BACKLOG);
        let core = Core { store, publish: cfg.mqtt, slots: BTreeMap::new(), watched: HashMap::new(), records, rows };
        Ok(Arc::new(Service { core: Mutex::new(core), changed: Notify::new() }))
    }

    fn core(&self) -> MutexGuard<'_, Core> {
        lock(&self.core)
    }

    /// Follow the conditions: every history row committed from now on (a condition that became active, was cleared or
    /// acknowledged, or was removed), in order, as it is written. A follower that falls more than 1,024 rows behind
    /// gets `RecvError::Lagged` and is expected to take [`Service::standing`] as the state it is in. The OPC UA server
    /// turns these into alarm and condition events. Nothing about this can change a condition.
    pub fn subscribe(&self) -> broadcast::Receiver<HistoryRow> {
        self.core().rows.subscribe()
    }

    /// Resolves when something changed that the engine task has to look at (a new history row, new definitions).
    pub async fn changed(&self) {
        self.changed.notified().await
    }

    /// Take the definitions the node now runs (at start and after a reload). Conditions keep their state; those whose
    /// definition or limit is gone, disabled or now on another tag are dropped, with a history row for the standing
    /// ones. `channels` are the running channels.
    pub fn configure(
        &self,
        alarms: &[AlarmSpec],
        channels: &[Channel],
        cfg: &AlarmsNodeCfg,
        now: Now,
    ) -> Vec<HistoryRow> {
        let mut core = self.core();
        core.publish = cfg.mqtt;
        core.store.set_max_history(cfg.history_max_rows);
        let defs: HashMap<&str, &AlarmSpec> = alarms.iter().map(|a| (a.id.as_str(), a)).collect();
        let mut writes = Vec::new();
        let keys: Vec<String> = core.records.keys().cloned().collect();
        for key in keys {
            let Some(r) = core.records.get(&key).cloned() else { continue };
            let spec = defs.get(r.alarm.as_str());
            let gone = match spec {
                None => Some(Event::Removed),
                Some(s) if s.tag != r.tag || !s.conditions().contains(&r.condition) => Some(Event::Removed),
                Some(s) if !s.enabled => Some(Event::Disabled),
                Some(_) => None,
            };
            if let Some(event) = gone {
                core.records.remove(&key);
                let standing = r.state != AlarmState::Cleared;
                let record = Record { state: AlarmState::Cleared, last_change: iso_utc(now.utc), ..r };
                writes.push(Write { record, event: standing.then_some(event), who: None, delete: true });
            } else if let Some(s) = spec {
                let (severity, message) = (s.severity_of(r.condition), s.message_of(r.condition));
                if r.severity != severity || r.message != message {
                    let record = Record { severity, message, ..r };
                    core.records.insert(key, record.clone());
                    writes.push(Write { record, event: None, who: None, delete: false });
                }
            }
        }
        let mut old = std::mem::take(&mut core.slots);
        core.watched.clear();
        for spec in alarms.iter().filter(|a| a.enabled) {
            let mut slot = match old.remove(&spec.id) {
                // unchanged: pending delays and the rate history carry over the reload
                Some(slot) if slot.monitor.spec() == spec => slot,
                _ => {
                    let mut monitor = Monitor::new(spec.clone());
                    for c in spec.conditions() {
                        if let Some(r) = core.records.get(&spec.key(c)) {
                            monitor.restore(c, r.state, r.occurrence);
                        }
                    }
                    Slot { monitor }
                }
            };
            slot.monitor.set_scan_ms(scan_ms(channels, spec));
            core.watched
                .entry(spec.device_id().to_string())
                .or_default()
                .entry(spec.tag_name().to_string())
                .or_default()
                .push(spec.id.clone());
            core.slots.insert(spec.id.clone(), slot);
        }
        let rows = core.commit(writes);
        drop(core);
        self.changed.notify_one();
        rows
    }

    /// Every condition's record, the state the standby copies (RFC 0003 phase R5).
    pub fn snapshot(&self) -> Vec<Record> {
        self.core().records.values().cloned().collect()
    }

    /// Take the active node's alarm state as this node's own: what stands, what was acknowledged by whom and when, the
    /// occurrence counts. Nothing is published and no history row is written (the history is each node's own); the
    /// monitors of the running definitions are put back to the copied state, so that after a takeover a standing alarm
    /// goes on where it was (an acknowledged alarm stays acknowledged, and is not raised again).
    pub fn replace_state(&self, records: Vec<Record>) -> Result<(), StoreError> {
        let mut core = self.core();
        let new: BTreeMap<String, Record> = records.into_iter().map(|r| (r.key.clone(), r)).collect();
        let mut writes: Vec<Write> =
            new.values().map(|r| Write { record: r.clone(), event: None, who: None, delete: false }).collect();
        for (key, old) in &core.records {
            if !new.contains_key(key) {
                writes.push(Write { record: old.clone(), event: None, who: None, delete: true });
            }
        }
        core.store.apply(&writes, false)?;
        for slot in core.slots.values_mut() {
            let spec = slot.monitor.spec().clone();
            for c in spec.conditions() {
                match new.get(&spec.key(c)) {
                    Some(r) => slot.monitor.restore(c, r.state, r.occurrence),
                    None => slot.monitor.restore(c, AlarmState::Cleared, 0),
                };
            }
        }
        core.records = new;
        drop(core);
        self.changed.notify_one();
        Ok(())
    }

    /// The devices and tags the definitions watch.
    pub fn watched(&self) -> BTreeMap<String, Vec<String>> {
        let core = self.core();
        core.watched.iter().map(|(d, tags)| (d.clone(), tags.keys().cloned().collect())).collect()
    }

    /// New readings of one device's tags.
    pub fn observe<'a>(
        &self,
        device: &str,
        readings: impl IntoIterator<Item = (&'a str, &'a TagValue)>,
        now: Now,
    ) -> Vec<HistoryRow> {
        let mut core = self.core();
        let mut writes = Vec::new();
        for (tag, reading) in readings {
            let Some(ids) = core.watched.get(device).and_then(|t| t.get(tag)).cloned() else { continue };
            for id in ids {
                let Some(slot) = core.slots.get_mut(&id) else { continue };
                let transitions = slot.monitor.observe(reading, now.ms);
                core.follow(&id, &transitions, now, &mut writes);
            }
        }
        core.commit(writes)
    }

    /// Finish the delays that are over.
    pub fn tick(&self, now: Now) -> Vec<HistoryRow> {
        let mut core = self.core();
        let due: Vec<String> = core
            .slots
            .iter()
            .filter(|(_, s)| s.monitor.deadline().is_some_and(|d| d <= now.ms))
            .map(|(id, _)| id.clone())
            .collect();
        let mut writes = Vec::new();
        for id in due {
            let Some(slot) = core.slots.get_mut(&id) else { continue };
            let transitions = slot.monitor.tick(now.ms);
            core.follow(&id, &transitions, now, &mut writes);
        }
        core.commit(writes)
    }

    /// When [`Service::tick`] next has something to do (the monotonic milliseconds of [`Now`]).
    pub fn deadline(&self) -> Option<i64> {
        self.core().slots.values().filter_map(|s| s.monitor.deadline()).min()
    }

    /// Every condition that is not cleared, in key order.
    pub fn standing(&self) -> Vec<Record> {
        self.core().records.values().filter(|r| r.state != AlarmState::Cleared).cloned().collect()
    }

    pub fn active(&self, q: &ActiveQuery) -> ActivePage {
        let core = self.core();
        let mut summary = Summary::default();
        for r in core.records.values().filter(|r| q.filter.only.is_none_or(|only| only.show(&r.tag))) {
            match r.state {
                AlarmState::Active => summary.active += 1,
                AlarmState::Acknowledged => summary.acknowledged += 1,
                AlarmState::UnackedCleared => summary.unacked_cleared += 1,
                AlarmState::Cleared => continue,
            }
            summary.highest_severity = summary.highest_severity.max(Some(r.severity));
        }
        let mut items: Vec<Record> = core.records.values().filter(|r| q.filter.matches(r)).cloned().collect();
        drop(core);
        let natural_descending = matches!(q.sort, Sort::Severity | Sort::Since);
        let descending = q.descending.unwrap_or(natural_descending);
        items.sort_by(|a, b| {
            let first = match q.sort {
                Sort::Severity => a.severity.cmp(&b.severity).then_with(|| a.active_since.cmp(&b.active_since)),
                Sort::Since => a.active_since.cmp(&b.active_since),
                Sort::Tag => a.tag.cmp(&b.tag),
                Sort::State => a.state.as_str().cmp(b.state.as_str()),
            };
            let first = if descending { first.reverse() } else { first };
            first.then_with(|| a.key.cmp(&b.key))
        });
        let total = items.len();
        let items = items.into_iter().skip(q.offset).take(q.limit.unwrap_or(usize::MAX)).collect();
        ActivePage { items, total, summary }
    }

    pub fn history(&self, q: &HistoryQuery) -> Result<(Vec<HistoryRow>, Option<i64>), StoreError> {
        self.core().store.history(q)
    }

    /// The events waiting to be published, oldest first.
    pub fn unpublished(&self, limit: usize) -> Result<Vec<HistoryRow>, StoreError> {
        self.core().store.unpublished(limit)
    }

    pub fn mark_published(&self, seq: i64) -> Result<(), StoreError> {
        self.core().store.mark_published(seq)
    }

    /// The tag that an alarm is about, if it was ever raised.
    pub fn tag_of(&self, key: &str) -> Option<String> {
        self.core().records.get(key).map(|r| r.tag.clone())
    }

    /// Acknowledge one condition. `audit` writes the audit line and runs before anything changes.
    pub fn ack(
        &self,
        key: &str,
        occurrence: Option<u64>,
        who: &str,
        comment: Option<&str>,
        now: Now,
        audit: impl FnOnce(&Record) -> Result<(), String>,
    ) -> Result<Record, AckFailure> {
        let mut core = self.core();
        let Some(r) = core.records.get(key).cloned() else {
            // a configured condition that was never raised exists, it just has nothing to acknowledge
            let configured = key.rsplit_once(':').and_then(|(id, c)| {
                core.slots.get(id).and_then(|s| ConditionKind::parse(c).filter(|c| s.monitor.condition(*c).is_some()))
            });
            return Err(match configured {
                Some(_) => AckFailure::Refused(AckError::NothingToAcknowledge),
                None => AckFailure::NotFound(key.into()),
            });
        };
        let slot = core.slots.get(&r.alarm).ok_or(AckFailure::Refused(AckError::NothingToAcknowledge))?;
        slot.monitor.check_ack(r.condition, occurrence).map_err(AckFailure::Refused)?;
        audit(&r).map_err(AckFailure::Audit)?;
        let next = Core::acknowledged(&r, who, comment, now);
        core.acknowledge(std::slice::from_ref(&next), who)?;
        drop(core);
        self.changed.notify_one();
        Ok(next)
    }

    /// Acknowledge every unacknowledged condition that matches. `audit` sees them all and runs first; it is not
    /// called when there is nothing to do.
    pub fn ack_all(
        &self,
        filter: &Filter,
        who: &str,
        comment: Option<&str>,
        now: Now,
        audit: impl FnOnce(&[Record]) -> Result<(), String>,
    ) -> Result<Vec<Record>, AckFailure> {
        let mut core = self.core();
        let found: Vec<Record> = core
            .records
            .values()
            .filter(|r| r.state.unacknowledged() && filter.matches(r) && core.slots.contains_key(&r.alarm))
            .cloned()
            .collect();
        if found.is_empty() {
            return Ok(found);
        }
        audit(&found).map_err(AckFailure::Audit)?;
        let next: Vec<Record> = found.iter().map(|r| Core::acknowledged(r, who, comment, now)).collect();
        core.acknowledge(&next, who)?;
        if next.len() > 1 {
            info!(count = next.len(), who, "alarm.acknowledged_all");
        }
        drop(core);
        self.changed.notify_one();
        Ok(next)
    }
}
