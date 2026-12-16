//! The running logger: one north plugin task that fires the log groups from the tag store's change bus and the
//! passing of time, and one writer task per destination. It reads the store only (`NorthContext`).
//!
//! The runtime builds a new one at every reload; the outbox files carry over.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::{json, Value as Json};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::error;

use opencap_core::config::logger::{LogGroup, LoggerNodeCfg};
use opencap_core::config::Channel;
use opencap_core::config::SafCfg;
use opencap_core::store::{Change, Snapshot, TagStoreReader};
use opencap_core::value::{iso_utc, TagValue};
use opencap_north::plugin::{NorthContext, NorthError, NorthPlugin, Outbox};
use opencap_north::saf::SafOptions;

use crate::destination::{Backoff, Destination};
use crate::group::{Group, Readings};
use crate::record::Record;
use crate::sink::{self, Env, PruneControl, PruneGuard, Sink};

/// The `kind` of the north plugin (agent name `datalogger`).
pub const KIND: &str = "datalogger";
/// Most tags all groups of a node may log together.
pub const MAX_TAGS: usize = 20_000;
/// The wait when nothing is timed.
const FOREVER: Duration = Duration::from_secs(3600);

#[derive(Debug, Default, Clone)]
struct GroupCounts {
    destination: String,
    enabled: bool,
    tags: usize,
    firings: u64,
    rows: u64,
    last_row: Option<String>,
    error: Option<String>,
    /// Inside its `run` window (`None`: it has none).
    active: Option<bool>,
    /// Whether the condition of its trigger held at the last look (`None`: it has none).
    condition: Option<bool>,
}

/// What a running logger shows: its destinations (with their backlogs) and groups.
pub struct LoggerStatus {
    destinations: BTreeMap<String, Arc<Destination>>,
    groups: Mutex<BTreeMap<String, GroupCounts>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl LoggerStatus {
    /// `(agent, outbox)` of every destination: the node's controls and status see them with the other agents'.
    pub fn outboxes(&self) -> Vec<(String, Outbox)> {
        self.destinations.iter().map(|(name, d)| (format!("logger-{name}"), d.outbox())).collect()
    }

    pub fn destination(&self, name: &str) -> Option<&Arc<Destination>> {
        self.destinations.get(name)
    }

    pub fn destinations(&self) -> Vec<Json> {
        self.destinations.values().map(|d| d.status()).collect()
    }

    /// The waiting firings of one destination (`None`: this node has no such destination).
    pub fn backlog(&self, name: &str, limit: usize) -> Option<Json> {
        self.destinations.get(name).map(|d| d.backlog(limit))
    }

    pub fn groups(&self) -> Vec<Json> {
        lock(&self.groups)
            .iter()
            .map(|(id, g)| {
                json!({"id": id, "destination": g.destination, "enabled": g.enabled, "tags": g.tags,
                       "firings": g.firings, "rows": g.rows, "last_row": g.last_row, "error": g.error,
                       "active": g.active, "condition": g.condition})
            })
            .collect()
    }
}

struct Running {
    group: Group,
    destination: Arc<Destination>,
}

pub struct LoggerPlugin {
    status: Arc<LoggerStatus>,
    groups: Vec<Running>,
    sinks: Vec<(Arc<Destination>, Box<dyn Sink>)>,
    backoff: Backoff,
}

/// A device's values from one snapshot; another device's straight from the store.
struct Values<'a> {
    store: &'a TagStoreReader,
    snapshot: Option<(&'a str, Snapshot)>,
}

impl Readings for Values<'_> {
    fn read(&self, device: &str, tag: &str) -> Option<TagValue> {
        match &self.snapshot {
            Some((d, s)) if *d == device => s.get(tag).cloned(),
            _ => self.store.get(device, tag),
        }
    }
}

impl LoggerPlugin {
    /// Open the outboxes of the node's destinations (in `directory`) and resolve the project's groups against the
    /// running channels. What cannot be used is reported in the status and does not stop the rest.
    pub fn build(
        node: &LoggerNodeCfg,
        directory: &Path,
        groups: &[LogGroup],
        channels: &[Channel],
        env: Env,
    ) -> (LoggerPlugin, Arc<LoggerStatus>) {
        // no free-space reserve: the engine passes the node's `saf` settings to `build_with`
        let saf = SafCfg { min_free_bytes: 0, ..SafCfg::default() };
        Self::build_with(node, directory, groups, channels, env, &saf)
    }

    /// [`LoggerPlugin::build`] with the node's `saf` settings (free-space reserve, memory queue) for the outboxes.
    pub fn build_with(
        node: &LoggerNodeCfg,
        directory: &Path,
        groups: &[LogGroup],
        channels: &[Channel],
        env: Env,
        saf: &SafCfg,
    ) -> (LoggerPlugin, Arc<LoggerStatus>) {
        let mut destinations = BTreeMap::new();
        let mut sinks = Vec::new();
        // one guard for the process, so that a reload does not make it forget what the wall clock did
        let guard = PruneGuard::process();
        guard.set_step_limit(Duration::from_secs(u64::try_from(node.prune_step_limit_s).unwrap_or(3600)));
        for (name, cfg) in &node.destinations {
            let opts = SafOptions::from_cfg(&format!("logger-{name}"), saf);
            let d = Destination::open(name, cfg.kind(), cfg.target(), directory, node.outbox_max_bytes, opts);
            let mut sink = sink::open(cfg, env.clone());
            sink.set_retention(
                groups
                    .iter()
                    .filter(|g| g.enabled && g.destination == *name)
                    .filter_map(|g| {
                        g.retain_days.map(|days| sink::Retention {
                            table: g.table.clone(),
                            time_column: g.time_column().to_string(),
                            days,
                        })
                    })
                    .collect(),
            );
            sink.set_prune_control(PruneControl::new(guard.clone(), d.prune_stats()));
            sinks.push((d.clone(), sink));
            destinations.insert(name.clone(), d);
        }
        let mut counts = BTreeMap::new();
        let mut running = Vec::new();
        let mut total = 0;
        for spec in groups {
            let mut c =
                GroupCounts { destination: spec.destination.clone(), enabled: spec.enabled, ..Default::default() };
            if spec.enabled {
                let made = Group::new(spec.clone(), channels).and_then(|g| {
                    let d = destinations
                        .get(&spec.destination)
                        .ok_or_else(|| format!("the destination {} is not available", spec.destination))?;
                    if total + g.items().len() > MAX_TAGS {
                        return Err(format!("more than {MAX_TAGS} tags in all log groups"));
                    }
                    Ok((g, d.clone()))
                });
                match made {
                    Ok((group, destination)) => {
                        c.tags = group.items().len();
                        total += c.tags;
                        if c.tags == 0 {
                            c.error = Some("no tag matches the selection".into());
                        }
                        running.push(Running { group, destination });
                    }
                    Err(e) => {
                        error!(group = %spec.id, error = %e, "logger.config_failed");
                        c.error = Some(e);
                    }
                }
            }
            counts.insert(spec.id.clone(), c);
        }
        let status = Arc::new(LoggerStatus { destinations, groups: Mutex::new(counts) });
        (LoggerPlugin { status: status.clone(), groups: running, sinks, backoff: Backoff::default() }, status)
    }

    pub fn with_backoff(mut self, backoff: Backoff) -> Self {
        self.backoff = backoff;
        self
    }

    /// Prune with another guard (its clocks and step limit) than the process's: tests that step the wall clock.
    pub fn with_prune_guard(mut self, guard: Arc<PruneGuard>) -> Self {
        for (d, sink) in &mut self.sinks {
            sink.set_prune_control(PruneControl::new(guard.clone(), d.prune_stats()));
        }
        self
    }

    fn emit(status: &LoggerStatus, running: &Running, record: &Record) {
        if !running.destination.put(record) {
            return;
        }
        if let Some(c) = lock(&status.groups).get_mut(&record.group) {
            c.firings += 1;
            c.rows += record.rows.len() as u64;
            c.last_row = Some(iso_utc(Utc::now()));
        }
    }

    /// What a group shows of its window and its condition, after a look at it.
    fn note(status: &LoggerStatus, running: &Running) {
        let g = &running.group;
        let state = (g.window_open(), g.condition_holds());
        if state == (None, None) {
            return;
        }
        if let Some(c) = lock(&status.groups).get_mut(&g.spec().id) {
            (c.active, c.condition) = state;
        }
    }

    /// Every group that watches one device (or, with `None`, all of the devices it watches) looks at it: an on_change
    /// group logs what moved, a condition and a window are looked at again.
    fn look(&mut self, store: &TagStoreReader, device: Option<&str>, now: i64, index: &HashMap<String, Vec<usize>>) {
        let devices: Vec<&str> = match device {
            Some(d) => vec![d],
            None => index.keys().map(String::as_str).collect(),
        };
        for d in devices {
            let Some(watching) = index.get(d) else { continue };
            let values = Values { store, snapshot: Some((d, store.snapshot(d))) };
            for i in watching {
                let running = &mut self.groups[*i];
                if let Some(record) = running.group.changed(d, &values, now, Utc::now()) {
                    Self::emit(&self.status, running, &record);
                }
                Self::note(&self.status, running);
            }
        }
    }

    /// Fire the interval groups, the periods of the condition groups and the heartbeats that are due.
    fn timers(&mut self, store: &TagStoreReader, now: i64) {
        let values = Values { store, snapshot: None };
        for running in &mut self.groups {
            if running.group.due_at().is_some_and(|t| t <= now) {
                if let Some(record) = running.group.tick(&values, now, Utc::now()) {
                    Self::emit(&self.status, running, &record);
                }
                Self::note(&self.status, running);
            }
        }
    }

    fn deadline(&self) -> Option<i64> {
        self.groups.iter().filter_map(|r| r.group.due_at()).min()
    }

    async fn serve(mut self, mut ctx: NorthContext) {
        let mut writers = JoinSet::new();
        let stop = ctx.shutdown.child_token();
        for (destination, sink) in std::mem::take(&mut self.sinks) {
            writers.spawn(destination.run(sink, self.backoff, stop.clone()));
        }
        let start = Instant::now();
        let elapsed = |at: Instant| i64::try_from(at.duration_since(start).as_millis()).unwrap_or(i64::MAX);
        let mut index: HashMap<String, Vec<usize>> = HashMap::new();
        {
            let values = Values { store: &ctx.store, snapshot: None };
            for (i, r) in self.groups.iter_mut().enumerate() {
                r.group.start(&values, 0);
                for d in r.group.watched_devices() {
                    index.entry(d.to_string()).or_default().push(i);
                }
                Self::note(&self.status, r);
            }
        }
        self.look(&ctx.store, None, 0, &index);
        loop {
            let wake = self
                .deadline()
                .map_or_else(|| Instant::now() + FOREVER, |t| start + Duration::from_millis(t.max(0) as u64));
            tokio::select! {
                () = ctx.shutdown.cancelled() => break,
                change = ctx.events.recv() => match change {
                    Some(Change::Batch(b)) => self.look(&ctx.store, Some(b.device_name()), elapsed(Instant::now()), &index),
                    Some(Change::Lagged(_)) => self.look(&ctx.store, None, elapsed(Instant::now()), &index),
                    None => break,
                },
                () = tokio::time::sleep_until(wake) => {}
            }
            // whatever woke the loop: a busy bus must not starve the timers
            self.timers(&ctx.store, elapsed(Instant::now()));
        }
        stop.cancel();
        while writers.join_next().await.is_some() {}
    }
}

#[async_trait]
impl NorthPlugin for LoggerPlugin {
    fn kind(&self) -> &'static str {
        KIND
    }

    async fn run(self: Box<Self>, ctx: NorthContext) -> Result<(), NorthError> {
        (*self).serve(ctx).await;
        Ok(())
    }
}
