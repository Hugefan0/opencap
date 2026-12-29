//! What polls: a worker per channel. A reload restarts the workers of the channels that changed and leaves the others alone.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{json, Value};

use opentag_core::config::{Channel, Device};
use opentag_core::driver::DriverFactory;
use opentag_core::dynamic::slot_name;
use opentag_core::health::State;
use opentag_core::registry::Registry;
use opentag_core::sync::{rlock, wlock};
use opentag_core::worker::{ChannelWorker, OnCycle, WorkerOptions};

use super::Poller;

pub(super) struct Channels {
    pub registry: Registry,
    /// The revision of the project that the registry was built from.
    #[cfg(feature = "writes")]
    pub revision: String,
    pub workers: IndexMap<String, Arc<ChannelWorker>>,
    digests: HashMap<String, ChannelDigest>,
    /// Store ids of the devices of the channels that run (all registered, disabled ones too).
    device_ids: HashSet<String>,
}

/// What a reload did with the channels, by name: the answer to `POST /api/v1/reload`.
#[derive(Default, Serialize)]
pub(super) struct Changes {
    pub started: Vec<String>,
    pub restarted: Vec<String>,
    pub stopped: Vec<String>,
    pub unchanged: Vec<String>,
}

/// What a channel was started from, as a digest of its serialized form: a reload leaves a worker running when its
/// channel hashes to the same value. The serialized text used to be kept (about 200 bytes a tag); two different
/// texts have the same SHA-256 only by a 2^-256 accident, and equal texts always do.
type ChannelDigest = [u8; 32];

fn channel_digest(channel: &Channel) -> ChannelDigest {
    use sha2::{Digest, Sha256};
    struct Hash(Sha256);
    impl std::io::Write for Hash {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    // streamed: the text of a channel of 100,000 tags is megabytes, and is not needed as a whole
    let mut hash = Hash(Sha256::new());
    serde_json::to_writer(&mut hash, channel).expect("channel serializes");
    hash.0.finalize().into()
}

impl Channels {
    pub fn none(factory: &DriverFactory) -> Self {
        Self {
            registry: Registry::build([], factory),
            #[cfg(feature = "writes")]
            revision: String::new(),
            workers: IndexMap::new(),
            digests: HashMap::new(),
            device_ids: HashSet::new(),
        }
    }
}

impl Poller {
    /// Is this channel one of those the process was limited to, if it was (`--site`)?
    pub(super) fn selects(&self, channel: &Channel) -> bool {
        self.only.as_ref().is_none_or(|only| only.contains(&channel.name))
    }

    /// Does the channel run on this node?
    pub(super) fn runs(&self, channel: &Channel) -> bool {
        channel.enabled && self.selects(channel)
    }

    /// The channels of the loaded project that run on this node.
    pub(super) fn active_channels(&self) -> Vec<Channel> {
        rlock(&self.loaded).channels.iter().filter(|c| self.runs(c)).cloned().collect()
    }

    /// What an agent that picks its tags by path can choose from: the channels that run, and the derived tags as channels.
    pub(super) fn channels_and_derived(&self) -> Vec<Channel> {
        let mut channels = self.active_channels();
        channels.extend(super::derived::channels(&rlock(&self.loaded)));
        channels
    }

    /// Start, stop or restart workers so that they match the loaded project. It takes the processor for a while: call it off the
    /// async threads.
    pub(super) fn apply_channels(&self) -> Changes {
        let wanted: IndexMap<String, Channel> =
            self.active_channels().into_iter().map(|c| (c.name.clone(), c)).collect();
        let digests: HashMap<String, ChannelDigest> =
            wanted.iter().map(|(name, c)| (name.clone(), channel_digest(c))).collect();
        let mut changes = Changes::default();
        let stats_interval_s = rlock(&self.loaded).poller.stats_interval_s;
        self.turns.set_mode(rlock(&self.loaded).poller.serialization_mode); // also for the workers that go on
        let registry = Registry::build(wanted.values(), &self.factory);
        let mut running = wlock(&self.channels);
        running.registry = registry;
        #[cfg(feature = "writes")]
        {
            // one reload at a time: still that of the channels above
            running.revision = self.loaded_revision();
        }
        // the devices that have dynamic tags, before any worker starts: a worker follows the registry's entry for its device
        self.dynamic.configure(
            running.registry.plans.values().filter(|p| p.ok() && p.device.enabled).map(|p| p.device.clone()),
        );
        let names: Vec<String> = running.workers.keys().cloned().collect();
        for name in names {
            if !wanted.contains_key(&name) {
                if let Some(worker) = running.workers.shift_remove(&name) {
                    tokio::spawn(async move { worker.stop().await });
                }
                changes.stopped.push(name);
            }
        }
        for (name, channel) in &wanted {
            if running.workers.contains_key(name) && running.digests.get(name) == digests.get(name) {
                changes.unchanged.push(name.clone());
                continue;
            }
            if let Some(old) = running.workers.shift_remove(name) {
                tokio::spawn(async move { old.stop().await });
                changes.restarted.push(name.clone());
            } else {
                changes.started.push(name.clone());
            }
            // Every device gets a slot (disabled ones too, so the API can list their tags);
            // the worker registers the devices it polls again and keeps their writers,
            // which makes the previous worker's writers stale (ADR-0005: one writer).
            for device in &channel.devices {
                self.store.register(device);
            }
            let worker = self.start_worker(channel, &running.registry, stats_interval_s);
            running.workers.insert(name.clone(), worker);
        }
        running.digests = digests;
        // Devices of channels (or channels' devices) the reload removed: drop their slots, so their tags
        // disappear from the store (a later register continues the version counter).
        let now: HashSet<String> = wanted.values().flat_map(|c| c.devices.iter().map(|d| d.id.clone())).collect();
        for gone in running.device_ids.difference(&now) {
            self.store.unregister(gone);
            self.store.unregister(&slot_name(gone));
        }
        // a device that no longer has dynamic tags loses their slot (a device that still has them keeps its own)
        for id in now.iter().filter(|id| !self.dynamic.is_enabled(id)) {
            self.store.unregister(&slot_name(id));
        }
        running.device_ids = now;
        changes
    }

    fn start_worker(&self, channel: &Channel, registry: &Registry, stats_interval_s: f64) -> Arc<ChannelWorker> {
        let plans = channel
            .devices
            .iter()
            .filter_map(|d| registry.plans.get(&d.id).map(|p| (d.id.clone(), p.clone())))
            .collect();
        let me = self.me.clone();
        let on_cycle: OnCycle = Arc::new(move |id: &str| {
            if let Some(engine) = me.upgrade() {
                engine.systags.mark(id);
                engine.check_ready();
            }
        });
        let options = WorkerOptions {
            stats_interval_s,
            on_cycle: Some(on_cycle),
            fence: Some(self.fence.clone()),
            dynamic: Some(self.dynamic.clone()),
            turns: self.turns.clone(),
            client_rates: Some(self.client_rates.clone()),
            runtime: self.polls.get().cloned(),
            ..Default::default()
        };
        let worker = ChannelWorker::new(channel, &plans, self.store.clone(), self.factory.clone(), options);
        worker.start();
        worker
    }

    /// Stop polling: every worker, one after the other.
    pub(super) async fn stop_workers(&self) {
        let workers: Vec<Arc<ChannelWorker>> = {
            let mut running = wlock(&self.channels);
            running.digests.clear();
            running.workers.drain(..).map(|(_, worker)| worker).collect()
        };
        for worker in workers {
            worker.stop().await;
        }
    }

    /// The worker that polls a device of the project; `None` for an unknown device and one that is not polled.
    pub(super) fn worker_for(&self, device_id: &str) -> Option<Arc<ChannelWorker>> {
        let channel = device_id.split_once('/').map(|(c, _)| c).unwrap_or(device_id);
        let running = rlock(&self.channels);
        if !running.registry.plans.contains_key(device_id) {
            return None;
        }
        running.workers.get(channel).filter(|w| w.has_device(device_id)).cloned()
    }

    /// Look at every channel that runs with its worker, while it has one.
    fn each_channel<T>(&self, look: impl FnMut((&Channel, Option<&Arc<ChannelWorker>>)) -> T) -> Vec<T> {
        let (running, loaded) = (rlock(&self.channels), rlock(&self.loaded));
        let channels = loaded.channels.iter().filter(|c| self.runs(c));
        channels.map(|c| (c, running.workers.get(&c.name))).map(look).collect()
    }

    /// Enabled, polled devices that have not finished one cycle and are not demoted.
    pub(super) fn waiting_devices(&self) -> Vec<String> {
        let waiting = self.each_channel(|(channel, worker)| -> Vec<String> {
            let waits = |id: &str| worker.is_some_and(|w| w.awaiting_first_cycle(id));
            channel.devices.iter().filter(|d| waits(&d.id)).map(|d| d.id.clone()).collect()
        });
        waiting.concat()
    }

    /// How many devices are in each state. One that is not polled counts as offline.
    pub(super) fn device_states(&self) -> IndexMap<&'static str, u64> {
        let mut states: IndexMap<_, u64> = [State::Ok, State::Offline, State::Demoted].map(|s| (s.as_str(), 0)).into();
        self.each_channel(|(channel, worker)| {
            for device in &channel.devices {
                let status = worker.and_then(|w| w.device_status(&device.id));
                *states.entry(status.map_or(State::Offline, |s| s.state).as_str()).or_default() += 1;
            }
        });
        states
    }

    /// Every channel that runs with the state of its devices.
    pub(super) fn channels_summary_json(&self) -> Value {
        let channels = self.each_channel(|(channel, worker)| {
            let device = |device: &Device| {
                let status = worker.map_or_else(|| json!({"state": "offline"}), |w| device_status_json(w, &device.id));
                let mut out = json!({"id": device.id, "driver": device.driver, "state": status["state"],
                                     "last_good": status.get("last_good"), "errors": status.get("errors"),
                                     "cycle_ms": status.get("cycle_ms")});
                if let Some(mode) = status.get("scan_mode") {
                    out["scan_mode"] = mode.clone();
                }
                out
            };
            // configured tags, as `tags` of the channel routes (D-778)
            let tags: usize = channel.devices.iter().map(|d| d.tags.len()).sum();
            let mut out =
                json!({"name": channel.name, "tags": tags, "devices": channel.devices.iter().map(device).collect::<Vec<Value>>()});
            if let Some(t) = worker.and_then(|w| w.turns()) {
                out["serialization"] = json!({"group": t.group, "owner": t.owner, "turns": t.turns,
                    "owned_seconds": t.owned_seconds, "transactions_per_turn": t.transactions_per_turn});
            }
            out
        });
        Value::Array(channels)
    }
}

/// What the worker knows of a device's health.
pub(super) fn device_status_json(worker: &ChannelWorker, id: &str) -> Value {
    let Some(s) = worker.device_status(id) else { return json!({"state": "offline"}) };
    let mut out = json!({
        "state": s.state.as_str(), "last_good": s.last_good, "errors": s.errors,
        "cycle_ms": s.cycle_ms, "last_error": s.last_error, "last_reason": s.last_reason,
        "connected": s.connected,
    });
    // only for a device with alternates (DEV-18)
    if let Some(p) = &s.path {
        out["active_path"] = json!(p.active);
        out["path_switches"] = json!(p.switches);
    }
    // only for a device that is not periodic (#111): one that is read on demand is not offline because of a fault
    let mode = worker.scan_mode(id);
    if !mode.is_periodic() {
        out["scan_mode"] = json!(mode.as_str());
    }
    // only for a device with subscribed tags (D-460): a polled device's status is as it was
    if let Some(p) = &s.push {
        out["push"] = json!({
            "live": p.live, "subscribed_tags": p.subscribed_tags, "refused": p.refused,
            "updates": p.updates, "overflow": p.overflow, "queued": p.queued,
            "queue_capacity": p.queue_capacity,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn a_channel_is_told_from_another_by_the_digest_of_the_text_it_serializes_to() {
        let channel: Channel = serde_json::from_value(json!({"name": "Sim", "devices": [
            {"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator", "host": "sim", "port": 0,
             "params": {"a": 1, "b": 2}, "tags": [{"name": "N", "address": "CONST(1)", "dtype": "float32"}]}]}))
        .unwrap();
        // exactly the SHA-256 of the text the channel used to be kept as: the same bytes, the same equality
        let text = serde_json::to_string(&channel).unwrap();
        assert_eq!(channel_digest(&channel).as_slice(), Sha256::digest(text.as_bytes()).as_slice());
        // equal channels, equal digests; any change of the text is another digest
        assert_eq!(channel_digest(&channel), channel_digest(&channel.clone()));
        let mut edited = channel.clone();
        edited.devices[0].tags[0].description = Some("changed".into());
        assert_ne!(channel_digest(&edited), channel_digest(&channel));
        let mut edited = channel.clone();
        edited.devices[0].scan_ms += 1;
        assert_ne!(channel_digest(&edited), channel_digest(&channel));
        let mut edited = channel.clone();
        edited.enabled = false;
        assert_ne!(channel_digest(&edited), channel_digest(&channel));
    }
}
