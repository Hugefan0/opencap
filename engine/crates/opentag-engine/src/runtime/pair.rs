//! The node as one half of a redundant pair (RFC 0003). It starts as a standby, which polls nothing and passes nothing on; the
//! pair tells it when it is the active node and when no longer.

use std::path::PathBuf;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex, Weak};

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::info;

use opentag_core::config::PollerConfig;
use opentag_core::sync::{lock, rlock};
use opentag_core::FIRM_VERSION;

use super::Poller;
use crate::redundancy::{self, AlarmHooks, Bundle, Handle, Role, RoleInfo, Status, SyncHooks};

const STOPPING: &str = "the node is stopping";

#[derive(Default)]
pub(super) struct Pair {
    /// Set while the node has a pair (`redundancy.enabled`).
    handle: Mutex<Option<Handle>>,
    /// Follows the role the pair gives this node.
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Pair {
    /// This node's place in its pair, `None` without one.
    pub fn status(&self) -> Option<Status> {
        lock(&self.handle).as_ref().map(Handle::status)
    }

    pub fn stop(&self) {
        if let Some(task) = lock(&self.task).take() {
            task.abort();
        }
        if let Some(handle) = lock(&self.handle).take() {
            handle.stop();
        }
    }
}

impl Poller {
    /// False on a standby: nothing polls, and only the agents that can say so to a client run. Always true without a pair.
    pub(super) fn is_active(&self) -> bool {
        self.active.load(SeqCst)
    }

    /// Join the pair as a standby and follow the role it gives this node.
    pub(super) async fn join_pair(&self, cfg: &PollerConfig) -> Result<()> {
        self.active.store(false, SeqCst);
        self.opcua.set_level(0);
        self.fence.store(0, SeqCst);
        self.start_standby_agents().await;
        let handle = redundancy::start(
            &cfg.redundancy,
            &cfg.mqtt,
            &cfg.instance,
            &PathBuf::from(&cfg.saf.dir),
            FIRM_VERSION,
            cfg.redundancy.project_sync.then(|| self.sync_hooks()),
            self.fence.clone(),
        )
        .await
        .map_err(|e| anyhow!(e))?;
        let role = handle.role.clone();
        *lock(&self.pair.handle) = Some(handle);
        *lock(&self.pair.task) = Some(tokio::spawn(follow_role(self.me.clone(), role)));
        Ok(())
    }

    /// What the pair calls to keep the project and the alarms of the two nodes the same (RFC 0003 §8, phase R5).
    fn sync_hooks(&self) -> SyncHooks {
        let me = || self.me.clone();
        let (project, snapshot, records) = (me(), me(), me());
        SyncHooks {
            dir: self.config_dir.clone(),
            apply: Arc::new(move |bundle| {
                let engine = project.upgrade();
                Box::pin(async move { engine.ok_or(STOPPING)?.apply_synced_project(bundle).await })
            }),
            alarms: Some(AlarmHooks {
                snapshot: Arc::new(move || {
                    snapshot.upgrade().map(|engine| engine.alarms.snapshot()).unwrap_or_default()
                }),
                apply: Arc::new(move |new| records.upgrade().ok_or(STOPPING)?.alarms.replace(&new)),
            }),
        }
    }

    /// The standby got the active node's project: check it against this node's own files, write it, load it. A project
    /// that does not load here is refused and the running one stays.
    async fn apply_synced_project(&self, bundle: Bundle) -> Result<(), String> {
        let dir = self.config_dir.clone();
        let work = tokio::task::spawn_blocking(move || {
            if bundle.is_in(&dir) {
                return Ok(false); // the same project, written in another way by another version of OpenTag
            }
            bundle.validate(&dir)?;
            bundle.apply(&dir).map(|()| true)
        });
        let is_new = work.await.map_err(|e| e.to_string())??;
        if !is_new {
            return Ok(());
        }
        self.reload().await.map_err(|e| format!("the project was copied but does not load: {e}"))?;
        info!("pair.project_synced");
        Ok(())
    }

    /// The pair changed this node's role. One at a time with reloads.
    pub(super) async fn set_active(&self, active: bool) {
        let _guard = self.reload_lock.lock().await;
        if self.active.swap(active, SeqCst) == active {
            return;
        }
        if active {
            self.activate().await;
            info!("node_active");
        } else {
            // before all that takes its time: the other node writes from now on, and nobody was shown that here (D-754)
            #[cfg(feature = "writes")]
            if let Some(service) = self.write_service.get() {
                service.failover();
            }
            self.deactivate().await;
            info!("node_standby");
        }
    }

    /// The host of the active node while this node is a standby that copies the project: changes are made there.
    pub(super) fn active_peer(&self) -> Option<String> {
        let cfg = &rlock(&self.loaded).poller.redundancy;
        if !cfg.enabled || !cfg.project_sync || self.is_active() {
            return None;
        }
        // the nodes' API ports are not the redundancy port: the host is what an operator needs
        Some(cfg.peer.rsplit_once(':').map_or(cfg.peer.as_str(), |(host, _)| host).to_string())
    }

    /// `POST /api/v1/redundancy/switchover`: hand the duty to the peer.
    pub(super) async fn switch_over(&self, who: &str) -> Result<Value, String> {
        // the commander is taken out of the lock: the call waits for the pair's answer
        let (commands, status) = {
            let guard = lock(&self.pair.handle);
            let handle = guard.as_ref().ok_or("this node has no pair (redundancy.enabled is false)")?;
            (handle.commander(), handle.status())
        };
        commands.switchover(who).await?;
        Ok(json!({"ok": true, "from": status.role, "epoch": status.epoch,
                  "note": "this node stops polling, then releases the lease; the peer takes over"}))
    }

    /// `GET /api/v1/redundancy`.
    pub(super) fn pair_json(&self) -> Value {
        let cfg = &rlock(&self.loaded).poller.redundancy;
        match self.pair.status() {
            Some(status) => {
                json!({"enabled": true, "pair": cfg.pair, "priority": cfg.priority, "witness": cfg.witness.kind,
                       "heartbeat_ms": cfg.heartbeat_ms, "takeover_ms": cfg.takeover_ms, "status": status})
            }
            None => json!({"enabled": cfg.enabled, "role": "active"}),
        }
    }
}

/// Do what the pair says until the node stops.
async fn follow_role(me: Weak<Poller>, mut role: watch::Receiver<RoleInfo>) {
    loop {
        let now = role.borrow_and_update().role;
        let Some(engine) = me.upgrade() else { return };
        // what OPC UA clients are told: they leave a node as soon as it stops being the active one, and come to it once
        // it polls
        if now == Role::Active {
            engine.set_active(true).await;
            engine.opcua.set_level(200);
        } else {
            engine.opcua.set_level(if now == Role::Standby { 100 } else { 0 });
            engine.set_active(false).await;
            // a planned hand-over waits for this before it gives the lease up
            if let Some(handle) = &*lock(&engine.pair.handle) {
                handle.deactivated();
            }
        }
        drop(engine);
        if role.changed().await.is_err() {
            return;
        }
    }
}
