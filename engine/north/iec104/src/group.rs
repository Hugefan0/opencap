//! The redundancy groups of the server (IEC 60870-5-104 section 10.1, D-772): of the connections of one group, one at a time
//! has data transfer. It is the one that was started last; the one before stays open and is as if it had sent STOPDT.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Value as Json};
use tokio::sync::watch;
use tracing::info;

use opentag_core::config::iec104_server::{Iec104RedundancyGroup, Iec104ServerCfg};

/// The connection that was started last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Started {
    id: u64,
    peer: SocketAddr,
    /// It is there and has data transfer.
    has_transfer: bool,
}

#[derive(Debug)]
struct Group {
    cfg: Iec104RedundancyGroup,
    started: watch::Sender<Option<Started>>,
    switchovers: AtomicU64,
}

/// Every group of the settings, for the connections and for the status.
#[derive(Debug, Clone)]
pub struct Groups {
    all: Arc<Vec<Arc<Group>>>,
    next_id: Arc<AtomicU64>,
}

impl Groups {
    pub fn new(cfg: &Iec104ServerCfg) -> Self {
        let group = |cfg: &Iec104RedundancyGroup| {
            Arc::new(Group { cfg: cfg.clone(), started: watch::channel(None).0, switchovers: AtomicU64::new(0) })
        };
        Self { all: Arc::new(cfg.redundancy_groups.iter().map(group).collect()), next_id: Arc::default() }
    }

    /// The place of a new connection from `peer`.
    pub fn join(&self, peer: SocketAddr) -> Place {
        let group = self.all.iter().find(|g| g.cfg.has(peer.ip())).cloned();
        let changes = group.as_ref().map(|g| g.started.subscribe());
        Place { group, changes, id: self.next_id.fetch_add(1, Ordering::Relaxed), peer }
    }

    /// `None` without groups, so that the status is as it was.
    pub fn snapshot(&self) -> Option<Json> {
        let one = |g: &Arc<Group>| {
            let started = g.started.borrow().filter(|s| s.has_transfer).map(|s| s.peer.to_string());
            json!({"name": g.cfg.name, "started": started, "switchovers": g.switchovers.load(Ordering::Relaxed)})
        };
        (!self.all.is_empty()).then(|| self.all.iter().map(one).collect())
    }
}

/// One connection among those of its group; a client in no group is alone.
pub struct Place {
    group: Option<Arc<Group>>,
    changes: Option<watch::Receiver<Option<Started>>>,
    id: u64,
    peer: SocketAddr,
}

impl Place {
    /// This connection got data transfer: no other one of the group has it from now on.
    pub fn started(&self) {
        let Some(group) = &self.group else { return };
        let now = Started { id: self.id, peer: self.peer, has_transfer: true };
        let Some(before) = group.started.send_replace(Some(now)) else { return };
        // a client that connects again from the same address after a break is not a switch-over
        if before.id != self.id && (before.has_transfer || before.peer.ip() != self.peer.ip()) {
            group.switchovers.fetch_add(1, Ordering::Relaxed);
            info!(group = %group.cfg.name, peer = %self.peer, previous = %before.peer, "iec104_server.switchover");
        }
    }

    /// It has no data transfer any more: STOPDT, or it ended.
    pub fn stopped(&self) {
        let Some(group) = &self.group else { return };
        group.started.send_if_modified(|started| match started {
            Some(s) if s.id == self.id && s.has_transfer => {
                s.has_transfer = false;
                true
            }
            _ => false,
        });
    }

    /// Whether another connection of the group was started after this one.
    pub fn is_replaced(&self) -> bool {
        self.changes.as_ref().is_some_and(|c| c.borrow().is_some_and(|s| s.id != self.id))
    }

    /// Waits until something changed in the group; for ever without one.
    pub async fn changed(&mut self) {
        if let Some(changes) = &mut self.changes {
            if changes.changed().await.is_ok() {
                return;
            }
        }
        std::future::pending().await
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.stopped();
    }
}
