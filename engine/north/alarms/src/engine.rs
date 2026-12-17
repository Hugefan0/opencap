//! The running alarms: one north plugin task that feeds the [`Service`] from the tag store's change bus and from the
//! passing of time, and publishes what happened (`docs/spec/alarms.md` sections 3 and 9). It reads the store only
//! (`NorthContext`): it cannot touch a device.
//!
//! The runtime starts a new task after every reload, once the service has the new definitions. A bus lag is answered
//! with a snapshot of every watched device.
//!
//! MQTT: every history row that is not yet sent goes out as an event, in order, and is marked once the message is in
//! the link's outbox; then the retained state of each device whose list changed.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tracing::{error, warn};

use opencap_core::config::{Device, PayloadCfg};
use opencap_core::store::{Change, ChangeBatch, TagStoreReader};
use opencap_north::plugin::{NorthContext, NorthError, NorthPlugin};
use opencap_north::publisher::Sink;

use crate::payload::{topic, Envelope};
use crate::record::Record;
use crate::service::{Now, Service};

/// The `kind` of the north plugin (agent name `alarms`).
pub const KIND: &str = "alarms";
/// Events handed over in one go.
const BATCH: usize = 500;
/// How long a failed hand-over to the outbox waits before the next try.
const RETRY: Duration = Duration::from_secs(5);

pub type Clock = Arc<dyn Fn() -> Now + Send + Sync>;

/// Where the messages go and what they look like.
pub struct Publish {
    /// The MQTT link (its outbox keeps the messages while the broker is away).
    pub sink: Arc<dyn Sink>,
    /// The devices as the node publishes them (derived virtual devices included), shared with the other agents.
    pub devices: std::sync::Arc<Vec<Device>>,
    pub payload: PayloadCfg,
    pub topic_prefix: String,
}

pub struct AlarmEngine {
    service: Arc<Service>,
    /// `None`: the node does not publish alarms (`alarms.mqtt: false`).
    publish: Option<Publish>,
    clock: Clock,
}

/// What the task remembers between rounds.
#[derive(Default)]
struct Sent {
    /// device -> the alarm list last published.
    state: HashMap<String, String>,
    /// Devices whose list may have changed.
    dirty: BTreeSet<String>,
}

impl AlarmEngine {
    pub fn new(service: Arc<Service>, publish: Option<Publish>) -> Self {
        Self { service, publish, clock: Arc::new(Now::real) }
    }

    /// Time from somewhere else (tests).
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// Every watched tag of `device` as it stands.
    fn snapshot(&self, store: &TagStoreReader, device: &str, tags: &[String]) {
        let snap = store.snapshot(device);
        let readings = tags.iter().filter_map(|t| snap.get(t).map(|v| (t.as_str(), v)));
        self.service.observe(device, readings, (self.clock)());
    }

    fn resync(&self, store: &TagStoreReader, watched: &BTreeMap<String, Vec<String>>) {
        for (device, tags) in watched {
            self.snapshot(store, device, tags);
        }
    }

    fn batch(&self, batch: &ChangeBatch, watched: &BTreeMap<String, Vec<String>>) {
        let device = batch.device_name();
        if !watched.contains_key(device) {
            return;
        }
        self.service.observe(device, batch.iter(), (self.clock)());
    }

    /// Hand over the waiting events, then the state of the devices that changed. `false`: try again later.
    fn flush(&self, sent: &mut Sent) -> bool {
        let Some(p) = &self.publish else { return true };
        let secure = p.sink.is_secure();
        let device = |id: &str| p.devices.iter().find(|d| d.id == id);
        loop {
            let rows = match self.service.unpublished(BATCH) {
                Ok(rows) => rows,
                Err(e) => {
                    error!(error = %e, "alarm.publish_failed");
                    return false;
                }
            };
            let full = rows.len() == BATCH;
            let mut done = None;
            let mut failed = false;
            for row in rows {
                let id = row.record.device().to_string();
                let env = Envelope { device: device(&id), cfg: &p.payload, secure };
                let body = env.event(&row, (self.clock)().utc);
                if let Err(e) = p.sink.publish(&topic(&id, &p.topic_prefix, "event"), &body, false) {
                    warn!(error = %e, alarm = %row.record.key, "alarm.publish_failed");
                    failed = true;
                    break;
                }
                sent.dirty.insert(id);
                done = Some(row.seq);
            }
            if let Some(seq) = done {
                if let Err(e) = self.service.mark_published(seq) {
                    error!(error = %e, "alarm.publish_failed");
                    return false;
                }
            }
            if failed {
                return false;
            }
            if !full {
                break;
            }
        }
        if sent.dirty.is_empty() {
            return true;
        }
        let standing = self.service.standing();
        let mut left = BTreeSet::new();
        for id in std::mem::take(&mut sent.dirty) {
            let records: Vec<&Record> = standing.iter().filter(|r| r.device() == id).collect();
            let env = Envelope { device: device(&id), cfg: &p.payload, secure };
            let list = env.list(&records);
            if sent.state.get(&id) == Some(&list) {
                continue;
            }
            let body = env.state(&list, (self.clock)().utc);
            match p.sink.publish(&topic(&id, &p.topic_prefix, "state"), &body, true) {
                Ok(()) => {
                    sent.state.insert(id, list);
                }
                Err(e) => {
                    warn!(error = %e, device = %id, "alarm.publish_failed");
                    left.insert(id);
                }
            }
        }
        sent.dirty = left;
        sent.dirty.is_empty()
    }

    async fn serve(self, mut ctx: NorthContext) {
        // the definitions of this task: a reload starts a new one
        let watched = self.service.watched();
        let mut sent = Sent::default();
        sent.dirty.extend(watched.keys().cloned());
        sent.dirty.extend(self.service.standing().iter().map(|r| r.device().to_string()));
        self.resync(&ctx.store, &watched);
        loop {
            let ok = self.flush(&mut sent);
            let now = (self.clock)().ms;
            let timer = self.service.deadline().map(|d| Duration::from_millis(d.saturating_sub(now).max(0) as u64));
            let wait = match (timer, ok) {
                (Some(t), false) => Some(t.min(RETRY)),
                (None, false) => Some(RETRY),
                (t, true) => t,
            };
            tokio::select! {
                () = ctx.shutdown.cancelled() => break,
                change = ctx.events.recv() => match change {
                    Some(Change::Batch(batch)) => self.batch(&batch, &watched),
                    Some(Change::Lagged(_)) => self.resync(&ctx.store, &watched),
                    None => break,
                },
                () = self.service.changed() => {}
                () = tokio::time::sleep(wait.unwrap_or(RETRY)), if wait.is_some() => {
                    self.service.tick((self.clock)());
                }
            }
        }
        self.flush(&mut sent);
    }
}

#[async_trait]
impl NorthPlugin for AlarmEngine {
    fn kind(&self) -> &'static str {
        KIND
    }

    async fn run(self: Box<Self>, ctx: NorthContext) -> Result<(), NorthError> {
        (*self).serve(ctx).await;
        Ok(())
    }
}
