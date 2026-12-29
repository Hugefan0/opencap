//! The derived tags (docs/spec/derived-tags.md): the task that computes them, the one writer of the virtual devices that hold
//! them, and the files that keep the totals of the totalizers (D-571) and the samples of the windows (D-774) across a restart.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use opentag_api::DerivedFailure;
use opentag_core::config::derived::{virtual_channels, DerivedKind, DerivedNodeCfg, DerivedSpec};
use opentag_core::config::{Channel, DType, Device, LoadedConfig};
use opentag_core::sync::{lock, rlock};
use opentag_core::value::{iso_utc, now_utc};
use opentag_streams::derived::state::{current_total, load_into, reset_total, Persister};
use opentag_streams::derived::window_file::{self, WindowFile};
use opentag_streams::derived::{DerivedShared, DerivedState, DerivedTask};

use super::agent::STOP_GRACE;
use super::Poller;
use opentag_core::time::Timestamp;

#[derive(Default)]
pub(super) struct Derived {
    task: Mutex<Option<(CancellationToken, JoinHandle<()>)>>,
    /// What the API reads of the task.
    shared: DerivedShared,
    /// What outlives a reload: the totals of totalizers and the samples of time windows.
    state: DerivedState,
    /// The virtual devices the last task registered in the tag store.
    devices: Mutex<HashSet<String>>,
    /// The writer of the state file, while the project has a totalizer that persists.
    writer: Mutex<Option<Writer>>,
    /// The state file was read: once, when the first totalizer that persists is built.
    state_read: AtomicBool,
    /// The same for the file of the windows.
    window_writer: Mutex<Option<WindowWriter>>,
    windows_read: AtomicBool,
}

struct Writer {
    file: Arc<Persister>,
    interval: Duration,
    stop: CancellationToken,
    task: JoinHandle<()>,
}

struct WindowWriter {
    path: PathBuf,
    interval: Duration,
    stop: CancellationToken,
    task: JoinHandle<()>,
}

/// The derived tags of a project as channels of virtual devices.
pub(super) fn channels(loaded: &LoadedConfig) -> Vec<Channel> {
    virtual_channels(&loaded.derived)
}

/// The virtual devices of a project's derived tags, with the default topic of a device.
pub(super) fn devices(loaded: &LoadedConfig) -> Vec<Device> {
    let mut devices: Vec<Device> = channels(loaded).into_iter().flat_map(|c| c.devices).collect();
    for d in &mut devices {
        if d.publish.topic.is_none() {
            d.publish.topic = Some(opentag_core::config::default_topic(d, &loaded.poller.mqtt.topic_prefix));
        }
    }
    devices
}

impl Derived {
    /// Is this one of the virtual devices that hold derived tags?
    pub fn is_device(&self, device_id: &str) -> bool {
        lock(&self.devices).contains(device_id)
    }

    /// (Re)start the task from the loaded project: stop the old one, register the virtual devices, drop the ones the project
    /// no longer has, and run. Totals and window samples are kept; `ctx.state` of a script is not.
    pub async fn restart(&self, engine: &Poller) {
        self.stop().await;
        let (specs, limits, channels, node, saf_path) = {
            let l = rlock(&engine.loaded);
            let p = &l.poller;
            (l.derived.clone(), p.streams.script, l.channels.clone(), p.derived.clone(), p.saf.path.clone())
        };
        self.keep_totals(specs.iter().any(DerivedSpec::persists), &node, &saf_path).await;
        self.keep_windows(&specs, &node, &saf_path).await;
        let dtypes: HashMap<String, DType> = channels
            .iter()
            .flat_map(|c| c.devices.iter().map(move |d| (c, d)))
            .flat_map(|(c, d)| d.tags.iter().map(move |t| (format!("{}/{}/{}", c.name, d.name, t.name), t.dtype)))
            .collect();
        let task = DerivedTask::new(
            engine.store.clone(),
            &specs,
            &|path| dtypes.get(path).copied(),
            &limits,
            self.state.clone(),
            Arc::new(now_utc),
            Some(&self.shared),
        );
        for p in task.problems() {
            warn!(derived = %p.id, error = %p.message, "derived.build_failed");
        }
        let now: HashSet<String> = task.devices().into_iter().collect();
        let before = std::mem::replace(&mut *lock(&self.devices), now.clone());
        for gone in before.difference(&now) {
            engine.store.unregister(gone);
        }
        if specs.iter().any(|s| s.enabled) {
            let stop = CancellationToken::new();
            let handle = tokio::spawn(task.run(stop.clone()));
            *lock(&self.task) = Some((stop, handle));
        }
    }

    pub async fn stop(&self) {
        let running = lock(&self.task).take();
        if let Some((stop, task)) = running {
            stop.cancel();
            let _ = tokio::time::timeout(STOP_GRACE, task).await;
        }
    }

    /// Keep the state file of the totalizers that persist: read it once, when the first of them is built, then write it every
    /// `persist_interval_s` and at a clean stop. Without such a totalizer nothing runs and no file is written.
    async fn keep_totals(&self, wanted: bool, node: &DerivedNodeCfg, saf_path: &str) {
        let path = node.file(saf_path);
        let interval = Duration::from_secs(node.persist_interval_s);
        let runs = |w: &Writer| w.file.path() == path && w.interval == interval;
        if wanted && lock(&self.writer).as_ref().is_some_and(runs) {
            return;
        }
        // not wanted any more, or another file or interval: write what there is and stop
        self.stop_writer().await;
        if !wanted {
            return;
        }
        let (totals, status) = (&self.state.totals, &self.shared.persistence);
        if !self.state_read.swap(true, Ordering::SeqCst) {
            let (file, into) = (path.clone(), totals.clone());
            if let Ok(loaded) = tokio::task::spawn_blocking(move || load_into(&file, &into)).await {
                let mut status = lock(status);
                status.restored = loaded.restored;
                status.problem = loaded.problem;
            }
        }
        let file = Arc::new(Persister::new(path.clone(), totals.clone(), status.clone()));
        file.assume_written();
        {
            let mut status = lock(status);
            status.file = Some(path);
            status.interval_s = node.persist_interval_s;
            status.running = true;
        }
        let stop = CancellationToken::new();
        let task = tokio::spawn(file.clone().run(interval, stop.clone()));
        *lock(&self.writer) = Some(Writer { file, interval, stop, task });
    }

    /// The same for the samples of the windows with `persist` (D-774). They are in a file of their own, because it is written
    /// less often than the totals.
    async fn keep_windows(&self, specs: &[DerivedSpec], node: &DerivedNodeCfg, saf_path: &str) {
        let wanted = specs.iter().any(DerivedSpec::keeps_window);
        let path = node.window_file(saf_path);
        let interval = Duration::from_secs(node.window_persist_interval_s);
        let runs = |w: &WindowWriter| w.path == path && w.interval == interval;
        if wanted && lock(&self.window_writer).as_ref().is_some_and(runs) {
            return;
        }
        self.stop_window_writer().await;
        if !wanted {
            return;
        }
        let status = &self.shared.window_persistence;
        if !self.windows_read.swap(true, Ordering::SeqCst) {
            let (file, specs, state) = (path.clone(), specs.to_vec(), self.state.clone());
            let read = move || window_file::load_into(&file, &specs, &state, now_utc());
            if let Ok(loaded) = tokio::task::spawn_blocking(read).await {
                let mut status = lock(status);
                status.restored = loaded.restored;
                status.problem = loaded.problem;
            }
        }
        {
            let mut status = lock(status);
            status.file = Some(path.clone());
            status.interval_s = node.window_persist_interval_s;
            status.running = true;
        }
        let file = Arc::new(WindowFile::new(path.clone(), self.state.clone(), status.clone()));
        let stop = CancellationToken::new();
        let task = tokio::spawn(file.run(interval, stop.clone()));
        *lock(&self.window_writer) = Some(WindowWriter { path, interval, stop, task });
    }

    async fn stop_window_writer(&self) {
        let running = lock(&self.window_writer).take();
        if let Some(writer) = running {
            writer.stop.cancel();
            let _ = tokio::time::timeout(STOP_GRACE, writer.task).await;
            lock(&self.shared.window_persistence).running = false;
        }
    }

    /// Write the totals and the windows one last time and stop the writers.
    pub async fn stop_writers(&self) {
        tokio::join!(self.stop_writer(), self.stop_window_writer());
    }

    async fn stop_writer(&self) {
        let running = lock(&self.writer).take();
        if let Some(writer) = running {
            writer.stop.cancel();
            let _ = tokio::time::timeout(STOP_GRACE, writer.task).await;
            lock(&self.shared.persistence).running = false;
        }
    }

    /// `GET /api/v1/derived/_state`.
    pub fn state_json(&self) -> Value {
        use Ordering::Relaxed;
        let running = lock(&self.task).is_some();
        let problems: Vec<Value> =
            lock(&self.shared.problems).iter().map(|p| json!({"id": p.id, "message": p.message})).collect();
        let mut tags: Vec<Value> = lock(&self.shared.stats)
            .iter()
            .map(|(id, s)| {
                let last = s.last_error().map(|(at, m)| json!({"at": iso_utc(at), "message": m}));
                json!({"id": id, "engine": s.engine(), "evaluations": s.evaluations.load(Relaxed),
                       "errors": s.errors.load(Relaxed), "last_error": last})
            })
            .collect();
        tags.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        let mut persistence = lock(&self.shared.persistence).to_json();
        persistence["windows"] = lock(&self.shared.window_persistence).to_json();
        json!({"running": running, "problems": problems, "tags": tags, "persistence": persistence})
    }

    /// Put the total of a totalizer to `value` (D-601).
    pub fn reset_total(
        &self,
        spec: &DerivedSpec,
        value: f64,
        audit: &mut dyn FnMut(&Value) -> Result<(), String>,
    ) -> Result<Value, DerivedFailure> {
        use DerivedFailure as Fail;
        let id = &spec.id;
        if spec.kind != DerivedKind::Totalizer {
            return Err(Fail::NotATotalizer(format!(
                "the derived tag {id:?} is not a totalizer, so it has no total to reset"
            )));
        }
        if !value.is_finite() {
            return Err(Fail::Invalid("must be a finite number".into()));
        }
        let (totals, persists) = (&self.state.totals, spec.persists());
        let previous = current_total(totals, spec);
        // the record is written first: if it cannot be, nothing is changed
        audit(&json!({"derived": id, "action": "reset_total", "previous": previous, "value": value, "persists": persists}))
            .map_err(Fail::Audit)?;
        let done = reset_total(totals, spec, value).map_err(Fail::Invalid)?;
        // the tag shows the new total now, not at its next evaluation
        self.shared.poke.tag(id);
        // and the state file has it before the answer: a crash a moment later must not bring the old total back
        let file = lock(&self.writer).as_ref().map(|w| w.file.clone()).filter(|_| persists);
        if let Some(file) = &file {
            file.save(Timestamp::now()).map_err(|e| Fail::Persist(format!("{}: {e}", file.path().display())))?;
        }
        let saved = file.is_some();
        info!(derived = %id, previous = done.previous, value = done.total, saved, "derived.total_reset");
        Ok(json!({"id": id, "previous": done.previous, "value": done.total, "persists": persists, "saved": saved}))
    }
}
