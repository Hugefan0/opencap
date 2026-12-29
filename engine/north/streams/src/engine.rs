//! The running streams (RFC 0006 §2): one north plugin task that turns the tag store's change bus, the engine's
//! events and the passing of time into messages, with the pure parts of this crate (select, trigger, frame, shape).
//!
//! The task owns every stream's trigger state and reads the store only (`NorthContext`): it cannot touch a device and
//! has no write path (`no_write_path.rs` of `opentag-north`). Messages go to a [`MessageSink`]. The engine's puts each one
//! into the outbox of its stream's connection (`opentag-engine`, `streams/route.rs`), so what this task does never waits for
//! a broker, a web service or a database.
//!
//! Time comes from a [`Clock`] so the tests drive it with tokio's paused time. A bus lag (`Change::Lagged`) rebuilds
//! each stream from a snapshot (frames marked `resync`). A stream that cannot be built (a shape that is not available
//! in this build, a template error) is reported in [`StreamsPlugin::problems`] and does not stop the others.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use opentag_core::config::streams::{QualityFilter, ShapeSpec, StreamSpec, TriggerSpec, STREAM_EVENTS};
use opentag_core::store::{Change, ChangeBatch, DeviceId, TagLayout, TagStoreReader};
use opentag_core::sync::lock;
use opentag_core::time::{Span, Timestamp};
use opentag_core::value::{Quality, TagValue};
use opentag_north::plugin::{NorthContext, NorthError, NorthPlugin};
use serde_json::{Map, Value as Json};
use tokio::sync::broadcast;
use tracing::warn;

use crate::catalog::{Catalog, SelectionIndex, Selector};
use crate::frame;
use crate::script_state::{self, ScriptEnv};
use crate::shape::{Message, ShapeLimits, Shaper};
use crate::trigger::{EventObs, Fired, Trigger};

/// The `kind` of the north plugin (agent name `streams`).
pub const KIND: &str = "streams";

pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

/// Where a stream's messages go.
pub trait MessageSink: Send + Sync + 'static {
    /// One message of `stream`, produced at `at`. Must not block: the stream task waits for it (an outbox only appends).
    fn deliver(&self, stream: &str, at: Timestamp, message: Message);
}

/// Keeps every message, for tests and tools.
#[derive(Default)]
pub struct CollectingSink {
    pub messages: Mutex<Vec<(String, Timestamp, Message)>>,
}

impl MessageSink for CollectingSink {
    fn deliver(&self, stream: &str, at: Timestamp, message: Message) {
        lock(&self.messages).push((stream.to_string(), at, message));
    }
}

/// The numbers of one stream (RFC 0006 §11.1). `opentag-engine` shows them in `GET /api/v1/streams/_status`, as system tags
/// and in `/metrics` (`runtime/streams.rs`).
#[derive(Default)]
pub struct StreamStats {
    /// Frames a trigger produced (after the quality filter).
    pub frames: AtomicU64,
    /// Messages handed to the sink.
    pub messages: AtomicU64,
    /// Frames the shape turned into nothing.
    pub skipped: AtomicU64,
    /// Frames whose samples the quality filter removed entirely.
    pub filtered: AtomicU64,
    /// Frames the shape could not render (dropped).
    pub errors: AtomicU64,
    /// Times the persisted `ctx.state` of a script stream was written.
    pub state_saves: AtomicU64,
    /// Times it could not be written (too large, disk error); `state_problem` says why.
    pub state_errors: AtomicU64,
    last_error: Mutex<Option<(Timestamp, String)>>,
    state_problem: Mutex<Option<String>>,
}

impl StreamStats {
    pub fn get(&self, c: &AtomicU64) -> u64 {
        c.load(Ordering::Relaxed)
    }

    pub fn last_error(&self) -> Option<(Timestamp, String)> {
        lock(&self.last_error).clone()
    }

    /// Why the state of a persisting script stream was not restored or not written (the latest), when it was not.
    pub fn state_problem(&self) -> Option<String> {
        lock(&self.state_problem).clone()
    }

    fn set_state_problem(&self, p: Option<String>) {
        *lock(&self.state_problem) = p;
    }

    /// Record an error; true when it should be logged (the first, then at most once a minute).
    fn fail(&self, at: Timestamp, message: String) -> bool {
        self.errors.fetch_add(1, Ordering::Relaxed);
        let mut g = lock(&self.last_error);
        let log = g.as_ref().is_none_or(|(t, _)| at - *t >= Span::from_secs(60));
        *g = Some((at, message));
        log
    }
}

/// A stream that could not be built.
#[derive(Debug, Clone, PartialEq)]
pub struct BuildProblem {
    pub stream: String,
    pub message: String,
}

/// A stream, or one device of a stream whose trigger frames each device by itself (`per: device`): those share the
/// id, the shaper (a script has one `ctx.state` for the stream) and the counters.
struct Running {
    id: String,
    spec: TriggerSpec,
    trigger: Trigger,
    ids: Vec<usize>,
    filter: QualityFilter,
    shaper: Arc<Shaper>,
    stats: Arc<StreamStats>,
}

pub struct StreamsPlugin {
    catalog: Arc<Catalog>,
    streams: Vec<Running>,
    index: SelectionIndex,
    sink: Arc<dyn MessageSink>,
    clock: Clock,
    events: Option<broadcast::Receiver<EventObs>>,
    problems: Vec<BuildProblem>,
    problem_stats: Vec<(String, Arc<StreamStats>)>,
    env: ScriptEnv,
}

impl StreamsPlugin {
    /// Compile the enabled streams. Selection is resolved against `catalog` now (and again by the runtime on a
    /// reload, which builds a new plugin). A stream with a problem is left out and listed in [`Self::problems`].
    pub fn build(
        specs: &[StreamSpec],
        catalog: Catalog,
        sink: Arc<dyn MessageSink>,
        clock: Clock,
        events: Option<broadcast::Receiver<EventObs>>,
        limits: ShapeLimits,
    ) -> StreamsPlugin {
        StreamsPlugin::build_in(specs, catalog, sink, clock, events, limits, ScriptEnv::default())
    }

    /// As [`StreamsPlugin::build`] on a node: script files are read from `env.project_dir`, and the streams whose script
    /// persists `ctx.state` read and write their state files in `env.state_dir` (files of streams that no longer persist
    /// are removed).
    pub fn build_in(
        specs: &[StreamSpec],
        catalog: Catalog,
        sink: Arc<dyn MessageSink>,
        clock: Clock,
        events: Option<broadcast::Receiver<EventObs>>,
        limits: ShapeLimits,
        env: ScriptEnv,
    ) -> StreamsPlugin {
        let now = clock();
        if let Some(dir) = &env.state_dir {
            let keep = |id: &str| {
                specs.iter().any(|s| s.id == id && matches!(s.shape, ShapeSpec::Script { persist: true, .. }))
            };
            script_state::remove_stale(dir, &keep);
        }
        let mut streams = Vec::new();
        let mut index = SelectionIndex::new();
        let mut problems = Vec::new();
        let mut problem_stats = Vec::new();
        for s in specs.iter().filter(|s| s.enabled) {
            let mut fail = |message: String| {
                let st = Arc::new(StreamStats::default());
                st.fail(now, message.clone());
                problem_stats.push((s.id.clone(), st));
                problems.push(BuildProblem { stream: s.id.clone(), message });
            };
            let selector = match Selector::new(&s.select) {
                Ok(x) => x,
                Err(e) => {
                    fail(e);
                    continue;
                }
            };
            let shaper = match Shaper::build_in(&s.shape, &s.sink, limits, &env, &s.id) {
                Ok(x) => x,
                Err(e) => {
                    fail(e.to_string());
                    continue;
                }
            };
            let ids = selector.resolve(&catalog);
            let stats = Arc::new(StreamStats::default());
            // the rest of the row is still worth writing: the stream runs, and says what will be empty
            for tag in unknown_field_tags(&s.shape, &ids, &catalog) {
                let message = format!("no tag {tag:?} among the tags of this stream: its fields are null in every row");
                warn!(stream = %s.id, tag, "stream.field_tag_unknown");
                stats.fail(now, message);
            }
            if let Some(p) = shaper.state_problem() {
                stats.set_state_problem(Some(p.to_string()));
            }
            let shaper = Arc::new(shaper);
            for ids in frame_groups(&s.trigger, ids, &catalog) {
                index.add(&s.id, &triggering(&s.trigger, &ids, &catalog));
                streams.push(Running {
                    id: s.id.clone(),
                    spec: s.trigger.clone(),
                    trigger: Trigger::new(&s.trigger, now),
                    ids,
                    filter: selector.quality(),
                    shaper: shaper.clone(),
                    stats: stats.clone(),
                });
            }
        }
        StreamsPlugin { catalog: Arc::new(catalog), streams, index, sink, clock, events, problems, problem_stats, env }
    }

    pub fn problems(&self) -> &[BuildProblem] {
        &self.problems
    }

    /// The counters of every stream, including those that could not be built (their `last_error` says why).
    pub fn stats(&self) -> Vec<(String, Arc<StreamStats>)> {
        let running = self.by_stream().map(|of| (of[0].id.clone(), of[0].stats.clone()));
        running.chain(self.problem_stats.iter().cloned()).collect()
    }

    /// The number of tags each running stream selected.
    pub fn selected(&self) -> Vec<(String, usize)> {
        self.by_stream().map(|of| (of[0].id.clone(), of.iter().map(|r| r.ids.len()).sum())).collect()
    }

    /// What runs, stream by stream: the devices of one are next to each other.
    fn by_stream(&self) -> impl Iterator<Item = &[Running]> {
        self.streams.chunk_by(|a, b| a.id == b.id)
    }
}

/// The tags of a stream as its trigger wants them: all together, or those of each device (in the order of the catalog).
/// A stream that selects nothing still runs, with an empty selection.
fn frame_groups(trigger: &TriggerSpec, ids: Vec<usize>, catalog: &Catalog) -> Vec<Vec<usize>> {
    if !trigger.per_device() || ids.is_empty() {
        return vec![ids];
    }
    let mut at: HashMap<&str, usize> = HashMap::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for id in ids {
        let Some(tag) = catalog.get(id) else { continue };
        let i = *at.entry(&tag.device_id).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[i].push(id);
    }
    groups
}

/// The tags whose changes the trigger hears of: all of them, but for a frame per device not its system tags. Those change
/// all the time (its counters with every request), and are in the frame because it is about the device. A selection of
/// only system tags means them.
fn triggering(trigger: &TriggerSpec, ids: &[usize], catalog: &Catalog) -> Vec<usize> {
    let own: Vec<usize> = ids.iter().copied().filter(|id| catalog.get(*id).is_some_and(|t| !t.system)).collect();
    if !trigger.per_device() || own.is_empty() {
        return ids.to_vec();
    }
    own
}

/// The tags the fields of a snapshot name that the stream does not have (a tag that was removed by hand, a wrong name).
pub(crate) fn unknown_field_tags<'a>(shape: &'a ShapeSpec, ids: &[usize], catalog: &Catalog) -> Vec<&'a str> {
    let ShapeSpec::Fields { fields, .. } = shape else { return Vec::new() };
    let known = |path: &str| catalog.find(path).is_some_and(|id| ids.contains(&id));
    let mut out: Vec<&str> = fields.iter().filter_map(|f| f.tag.as_deref()).filter(|t| !known(t)).collect();
    out.sort_unstable();
    out.dedup();
    out
}

// --------------------------------------------------------------------------------------------------- the task

type DeviceMap = HashMap<DeviceId, (Arc<TagLayout>, Vec<Option<usize>>)>;

struct Loop<'a> {
    plugin: &'a mut StreamsPlugin,
    store: &'a TagStoreReader,
    devices: DeviceMap,
}

fn never_read() -> TagValue {
    TagValue { value: None, quality: Quality::Stale, source_ts: None, server_ts: None }
}

impl Loop<'_> {
    fn now(&self) -> Timestamp {
        (self.plugin.clock)()
    }

    /// The current reading of each id (a tag the store does not know is "never read").
    fn current(store: &TagStoreReader, catalog: &Catalog, ids: &[usize]) -> Vec<(usize, TagValue)> {
        ids.iter()
            .filter_map(|id| {
                let t = catalog.get(*id)?;
                Some((*id, {
                    let (device, tag) = t.slot();
                    store.get(device, tag).unwrap_or_else(never_read)
                }))
            })
            .collect()
    }

    fn emit(plugin: &StreamsPlugin, i: usize, now: Timestamp, fired: Vec<Fired>) {
        let r = &plugin.streams[i];
        for f in fired {
            let Some(fr) = frame::build(&r.id, now, &f, &plugin.catalog, r.filter) else {
                r.stats.filtered.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            r.stats.frames.fetch_add(1, Ordering::Relaxed);
            match r.shaper.shape(&fr.to_json()) {
                Ok(shaped) => {
                    if shaped.messages.is_empty() {
                        r.stats.skipped.fetch_add(1, Ordering::Relaxed);
                    }
                    for m in shaped.messages {
                        r.stats.messages.fetch_add(1, Ordering::Relaxed);
                        plugin.sink.deliver(&r.id, now, m);
                    }
                    if let Some(first) = shaped.misfits.first() {
                        if r.stats.fail(now, first.clone()) {
                            warn!(stream = %r.id, error = %first, "stream.field_misfit");
                        }
                    }
                }
                Err(e) => {
                    if r.stats.fail(now, e.to_string()) {
                        warn!(stream = %r.id, error = %e, "stream.shape_failed");
                    }
                }
            }
        }
    }

    fn on_batch(&mut self, b: &ChangeBatch) {
        let now = self.now();
        let entry = self.devices.entry(b.device);
        let map = match entry {
            std::collections::hash_map::Entry::Occupied(o) if Arc::ptr_eq(&o.get().0, &b.layout) => o.into_mut(),
            e => {
                let catalog = &self.plugin.catalog;
                let ids: Vec<Option<usize>> =
                    b.layout.names().map(|n| catalog.find_stored(b.layout.device(), n)).collect();
                match e {
                    std::collections::hash_map::Entry::Occupied(mut o) => {
                        o.insert((b.layout.clone(), ids));
                        o.into_mut()
                    }
                    std::collections::hash_map::Entry::Vacant(v) => v.insert((b.layout.clone(), ids)),
                }
            }
        };
        let mut per: BTreeMap<usize, Vec<(usize, TagValue)>> = BTreeMap::new();
        for (ti, tv) in &b.changes {
            let Some(Some(cat)) = map.1.get(*ti as usize) else { continue };
            for s in self.plugin.index.streams_of(*cat) {
                per.entry(*s).or_default().push((*cat, tv.clone()));
            }
        }
        for (pos, changes) in per {
            // the index was filled in the order the streams were built: its position is the stream's
            let i = pos;
            let (store, plugin) = (self.store, &mut *self.plugin);
            let Running { trigger, ids, .. } = &mut plugin.streams[i];
            let catalog = &plugin.catalog;
            let fired = trigger.changes(now, &changes, &|| Self::current(store, catalog, ids));
            Self::emit(self.plugin, i, now, fired);
        }
    }

    fn on_event(&mut self, ev: &EventObs) {
        let now = self.now();
        for i in 0..self.plugin.streams.len() {
            let (store, catalog) = (self.store.clone(), self.plugin.catalog.clone());
            let ids = self.plugin.streams[i].ids.clone();
            let cur = move || Self::current(&store, &catalog, &ids);
            let fired = self.plugin.streams[i].trigger.event(ev, &cur);
            Self::emit(self.plugin, i, now, fired);
        }
    }

    fn tick(&mut self) {
        let now = self.now();
        for i in 0..self.plugin.streams.len() {
            if self.plugin.streams[i].trigger.next_wakeup().is_none_or(|t| t > now) {
                continue;
            }
            let (store, catalog) = (self.store.clone(), self.plugin.catalog.clone());
            let ids = self.plugin.streams[i].ids.clone();
            let cur = move || Self::current(&store, &catalog, &ids);
            let fired = self.plugin.streams[i].trigger.tick(now, &cur);
            Self::emit(self.plugin, i, now, fired);
        }
    }

    fn resync(&mut self) {
        let now = self.now();
        for i in 0..self.plugin.streams.len() {
            let (store, catalog) = (self.store.clone(), self.plugin.catalog.clone());
            let ids = self.plugin.streams[i].ids.clone();
            let cur = move || Self::current(&store, &catalog, &ids);
            let fired = self.plugin.streams[i].trigger.resync(now, &cur);
            Self::emit(self.plugin, i, now, fired);
        }
    }

    fn next_wakeup(&self) -> Option<Timestamp> {
        self.plugin.streams.iter().filter_map(|r| r.trigger.next_wakeup()).min()
    }
}

impl StreamsPlugin {
    /// Write the `ctx.state` of every persisting script that changed since the last write (on a blocking thread when
    /// `blocking`; the last write at a stop is made in place). A write that fails is counted, logged once and tried again
    /// at the next flush.
    async fn flush_state(&self, blocking: bool) {
        let at = opentag_core::value::iso_utc((self.clock)());
        let mut jobs = Vec::new();
        for r in self.by_stream().map(|of| &of[0]) {
            let Some(path) = r.shaper.state_file() else { continue };
            if let Some(state) = r.shaper.take_dirty_state() {
                jobs.push((r.id.clone(), path.to_path_buf(), state));
            }
        }
        if jobs.is_empty() {
            return;
        }
        let write = move |jobs: Vec<(String, std::path::PathBuf, String)>| {
            jobs.into_iter()
                .map(|(id, path, state)| {
                    let r = script_state::save(&path, &id, &state, &at);
                    (id, r)
                })
                .collect::<Vec<_>>()
        };
        let results = if blocking {
            let w = write.clone();
            match tokio::task::spawn_blocking(move || w(jobs)).await {
                Ok(r) => r,
                Err(_) => return,
            }
        } else {
            write(jobs)
        };
        for (id, r) in results {
            let Some(run) = self.streams.iter().find(|r| r.id == id) else { continue };
            match r {
                Ok(()) => {
                    run.stats.state_saves.fetch_add(1, Ordering::Relaxed);
                    run.stats.set_state_problem(None);
                }
                Err(e) => {
                    run.stats.state_errors.fetch_add(1, Ordering::Relaxed);
                    run.stats.set_state_problem(Some(e.to_string()));
                    // a state over the limit stays over it until the script changes it: not asked for again
                    if !matches!(e, script_state::SaveError::TooLarge(_)) {
                        run.shaper.state_unsaved();
                    }
                }
            }
        }
    }
}

#[async_trait]
impl NorthPlugin for StreamsPlugin {
    fn kind(&self) -> &'static str {
        KIND
    }

    async fn run(self: Box<Self>, mut ctx: NorthContext) -> Result<(), NorthError> {
        let mut plugin = *self;
        // triggers start now: an interval counts from here, not from the build
        let start = (plugin.clock)();
        for r in &mut plugin.streams {
            r.trigger = Trigger::new(&r.spec, start);
        }
        let mut events = plugin.events.take();
        let mut flush = tokio::time::interval(plugin.env.flush_every());
        flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        flush.tick().await;
        let persists = plugin.streams.iter().any(|r| r.shaper.state_file().is_some());
        let store = ctx.store.clone();
        let mut lp = Loop { plugin: &mut plugin, store: &store, devices: HashMap::new() };
        loop {
            let sleep = lp
                .next_wakeup()
                .map(|t| std::time::Duration::try_from(t - lp.now()).unwrap_or_default())
                .unwrap_or(std::time::Duration::from_secs(3600))
                .min(std::time::Duration::from_secs(3600));
            let ev = async {
                match &mut events {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = ctx.shutdown.cancelled() => break,
                change = ctx.events.recv() => match change {
                    Some(Change::Batch(b)) => lp.on_batch(&b),
                    Some(Change::Lagged(_)) => lp.resync(),
                    None => break,
                },
                e = ev => match e {
                    Ok(e) => lp.on_event(&e),
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => events = None,
                },
                () = tokio::time::sleep(sleep) => lp.tick(),
                _ = flush.tick(), if persists => lp.plugin.flush_state(true).await,
            }
        }
        // what the scripts kept since the last write goes to disk before the task ends (a reload or a clean stop)
        plugin.flush_state(false).await;
        Ok(())
    }
}

/// An engine log line (the JSON object the log formatter writes) as an event a stream can trigger on:
/// `event` names it, the other fields (minus `timestamp`, `level`, `event`) are its fields. `None` for any other line.
pub fn parse_event_line(line: &str, now: Timestamp) -> Option<EventObs> {
    let Json::Object(m) = serde_json::from_str::<Json>(line).ok()? else { return None };
    let name = m.get("event")?.as_str()?;
    if !STREAM_EVENTS.contains(&name) {
        return None;
    }
    let ts = m.get("timestamp").and_then(Json::as_str).and_then(|t| Timestamp::parse(t).ok()).unwrap_or(now);
    let fields: Map<String, Json> = m
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "timestamp" | "level" | "event"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    Some(EventObs { name: name.to_string(), fields: Json::Object(fields), ts })
}
