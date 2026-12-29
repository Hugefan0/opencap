//! What the system and diagnostic tags (docs/spec/system-tags.md, #56) read of the engine.

use std::collections::HashMap;

use opentag_core::time::{Span, Timestamp};

use opentag_core::config::streams::StreamSpec;
use opentag_core::config::{config_revision, PollerConfig};
use opentag_core::metrics::device_counts;
use opentag_core::sync::rlock;
use opentag_core::system_tags::{
    north_tags, stream_tags, ChannelState, DeviceState, DeviceStatusState, NodeState, NorthState, Outbox, State,
    StreamState, Tags, TurnState,
};
use opentag_core::value::iso_utc;
use opentag_core::worker::DeviceStatus;
use opentag_north::saf::SafStatus;

use super::Poller;
use crate::systags::Source;

impl Source for Poller {
    fn static_state(&self) -> State {
        let loaded = rlock(&self.loaded);
        let cfg = &loaded.poller;
        let folder = || self.config_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let node = NodeState {
            product_version: env!("CARGO_PKG_VERSION").into(),
            engine: "rust".into(),
            instance: cfg.instance.clone(),
            project_name: loaded.project_name.clone().unwrap_or_else(folder),
            project_title: Some(loaded.project_title.clone()),
            project_revision: config_revision(&self.config_dir),
            start_time: iso_utc(self.started_utc),
            timezone: cfg.payload.timezone.clone(),
            ..Default::default()
        };
        State {
            now: iso_utc(Timestamp::now()),
            node,
            north: self.agents().iter().flat_map(|agent| agent.folders(cfg)).collect(),
            streams: Vec::new(),
            channels: loaded.channels.iter().filter(|c| self.selects(c)).map(ChannelState::of).collect(),
        }
    }

    fn refresh_device(&self, channel: &ChannelState, dev: &mut DeviceState) {
        let id = format!("{}/{}", channel.name, dev.name);
        dev.counters = device_counts(&id).snapshot();
        let polled = channel.enabled && dev.enabled;
        let status = polled.then(|| self.worker_for(&id).and_then(|w| w.device_status(&id))).flatten();
        dev.tags_scanned = status.as_ref().map_or(0, |s| s.scanned_tags);
        dev.status = Some(status.map_or_else(
            // an enabled device without a worker (yet): spec section 9, "no cycle counted yet"
            || DeviceStatusState { state: "offline".into(), ..Default::default() },
            status_state,
        ));
    }

    fn refresh_channel(&self, ch: &mut ChannelState) {
        let running = rlock(&self.channels);
        let worker = running.workers.get(&ch.name);
        (ch.in_flight, ch.max_in_flight) = worker.map_or((0, 0), |w| w.in_flight());
        ch.turns = worker.and_then(|w| w.turns()).map(|t| TurnState {
            owner: t.owner,
            turns: t.turns,
            owned_seconds: t.owned_seconds,
        });
    }

    fn refresh_streams(&self, out: &mut Vec<StreamState>) {
        *out = self.streams.states();
    }

    /// Each folder takes what its agent says now. One whose agent is gone since the folders were made (a stream connection on a
    /// standby) is not connected, and its outbox shows its last numbers.
    fn refresh_node(&self, _node: &mut NodeState, north: &mut Vec<NorthState>) {
        let outboxes = self.outbox_statuses();
        let loaded = rlock(&self.loaded);
        let now = self.agents().into_iter().flat_map(|agent| agent.folders(&loaded.poller));
        let mut now: HashMap<String, NorthState> = now.map(|folder| (folder.name.clone(), folder)).collect();
        for folder in north {
            let live = now.remove(&folder.name).unwrap_or_else(|| NorthState::new(&folder.name, &folder.kind));
            let status = outboxes.iter().find(|(_, status)| status.agent == folder.name);
            let outbox = status.map(|(_, status)| outbox_state(status)).or_else(|| folder.outbox.take());
            *folder = NorthState { outbox, ..live };
        }
    }
}

impl Poller {
    /// The tags of the north agents and of the streams, for their names and types: what they say now is not complete, since
    /// the agents may still be starting.
    pub(super) fn node_folder_tags(&self, cfg: &PollerConfig, streams: &[StreamSpec]) -> Tags {
        let mut north: Vec<NorthState> = self.agents().iter().flat_map(|agent| agent.folders(cfg)).collect();
        for (_, status) in self.outbox_statuses() {
            if let Some(agent) = north.iter_mut().find(|agent| agent.name == status.agent) {
                agent.outbox = Some(outbox_state(&status));
            }
        }
        let now = Timestamp::now();
        let mut tags = Tags::new();
        for mut agent in north {
            // Sparkplug opens its outbox when it starts, which is after the streams
            if agent.kind == "sparkplug" && agent.outbox.is_none() {
                agent.outbox = Some(Outbox::default());
            }
            if let Err(why) = north_tags(&agent, now, &mut tags) {
                tracing::warn!(error = %why, part = "north", "system_tags_failed");
            }
        }
        for stream in streams {
            let state = StreamState { id: stream.id.clone(), ..Default::default() };
            if let Err(why) = stream_tags(&state, &mut tags) {
                tracing::warn!(error = %why, part = "streams", "system_tags_failed");
            }
        }
        tags
    }
}

fn status_state(s: DeviceStatus) -> DeviceStatusState {
    DeviceStatusState {
        state: s.state.as_str().to_string(),
        consecutive_failures: s.consecutive_failures,
        error_since: s.error_since,
        last_good: s.last_good,
        errors: s.errors,
        last_error: s.last_error,
        cycle_ms: s.cycle_ms,
        connected: s.connected,
        last_connect_failed: s.last_connect_failed,
        active_path: s.path.map(|p| p.active),
    }
}

fn outbox_state(s: &SafStatus) -> Outbox {
    let oldest = |age_s: f64| iso_utc(Timestamp::now() - Span::from_millis((age_s * 1000.0) as i64));
    Outbox {
        messages: s.messages,
        bytes: s.bytes,
        oldest: s.oldest_age_s.map(oldest),
        max_bytes: s.max_bytes,
        full: s.full,
        disk_free_bytes: s.disk_usable_bytes(),
        disk_low: s.disk_low,
        available: s.available,
        dropped: s.dropped,
        forward_mode: None,
        capacity_bytes: Some(s.capacity_bytes),
        paused: s.paused,
        dropped_disk: s.dropped_disk,
        memory_messages: s.memory_messages,
    }
}
