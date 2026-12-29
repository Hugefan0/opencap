//! What a north **server** (the Modbus TCP server, the IEC 60870-5-104 server, the DNP3 outstation) reports about itself:
//! the numbers behind `GET /api/v1/{modbus,iec104,dnp3}-server/status`, `GET /api/v1/north-servers`, `/health` and
//! `/metrics` (`<kind>_server_connections`, `<kind>_server_points`, `<kind>_server_requests_total{result}`, ...). The
//! OPC UA server has the same kind of handle in its own crate (`OpcUaStatus`); this one is for the three socket servers
//! that share a shape ([`crate::server`]): a listening socket, masters or clients that connect, a point map resolved
//! against the project and requests that are answered or refused.
//!
//! The handle ([`ServerStatus`]) is made before the server starts and outlives it, so a server that could not start (the
//! port is taken, the settings are refused) is still described, with its error. It is cheap to clone and cheap on the hot
//! path: every counter is an atomic, a request costs a few relaxed adds and one Prometheus counter increment. The only
//! lock that is not about a last error is the table of open connections, taken when a connection opens or closes and when
//! the status is read; nothing is awaited while it is held.
//!
//! A connection is registered by [`ServerStatus::open`], which returns a [`ConnGuard`]: the guard removes the connection
//! when it is dropped, so a task that is aborted at shutdown or on a reload leaves nothing behind.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex};

use opentag_core::time::Timestamp;
use prometheus::{IntCounter, IntCounterVec, IntGauge, Opts};
use serde_json::{json, Map, Value as Json};
use tracing::warn;

use opentag_core::config::Device;
use opentag_core::metrics::METRICS;
use opentag_core::sync::lock;
use opentag_core::value::iso_utc;

/// How many open connections (and how many unresolved map entries) the status lists. The counts are always complete.
pub const MAX_LISTED: usize = 100;

/// `ConnStats::master` while the master address is not known.
pub const NO_MASTER: u32 = u32::MAX;

/// A map entry that did not resolve: the project has no such tag, so the point is not served.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Unresolved {
    /// The tag path as the map names it (`<channel>.<device>.<tag>`).
    tag: String,
    reason: String,
}

/// Why `path` (`<channel>.<device>.<tag>`) is not served: the devices are the project's enabled ones, as the servers
/// resolve against.
fn unresolved_reason(devices: &[Device], path: &str) -> String {
    let mut best: Option<(&Device, &str)> = None;
    for d in devices {
        let base = format!("{}.{}.", d.channel, d.name);
        if let Some(rest) = path.strip_prefix(&base) {
            if best.is_none_or(|(b, _)| b.name.len() < d.name.len()) {
                best = Some((d, rest));
            }
        }
    }
    match best {
        Some((d, rest)) => format!("device {}.{} has no tag {rest}", d.channel, d.name),
        None => "no enabled device of the project matches the path (it must be <channel>.<device>.<tag>)".to_string(),
    }
}

// ------------------------------------------------------------------------------------------------ metrics

/// The Prometheus series of one kind of server, registered once per process.
struct KindMetrics {
    running: IntGauge,
    connections: IntGauge,
    points: IntGauge,
    answered: IntCounter,
    refused: IntCounter,
    refused_commands: IntCounter,
    connections_total: IntCounter,
    connections_refused: IntCounter,
    bytes_in: IntCounter,
    bytes_out: IntCounter,
}

static METRIC_SETS: LazyLock<Mutex<HashMap<&'static str, Arc<KindMetrics>>>> = LazyLock::new(Default::default);

fn register<C: prometheus::core::Collector + Clone + 'static>(c: C) -> C {
    METRICS.registry.register(Box::new(c.clone())).expect("register");
    c
}

fn metrics_for(kind: &'static str) -> Arc<KindMetrics> {
    let mut sets = lock(&METRIC_SETS);
    if let Some(m) = sets.get(kind) {
        return m.clone();
    }
    let gauge =
        |name: &str, help: String| register(IntGauge::new(format!("{kind}_server_{name}"), help).expect("metric"));
    let counter =
        |name: &str, help: String| register(IntCounter::new(format!("{kind}_server_{name}"), help).expect("metric"));
    let requests = register(
        IntCounterVec::new(
            Opts::new(format!("{kind}_server_requests_total"), format!("{kind} server requests by result")),
            &["result"],
        )
        .expect("metric"),
    );
    let bytes = register(
        IntCounterVec::new(
            Opts::new(format!("{kind}_server_bytes_total"), format!("{kind} server bytes by direction")),
            &["direction"],
        )
        .expect("metric"),
    );
    let m = Arc::new(KindMetrics {
        running: gauge("running", format!("1 while the {kind} server listens")),
        connections: gauge("connections", format!("{kind} server connections open")),
        points: gauge("points", format!("{kind} server points mapped to a tag of the project")),
        answered: requests.with_label_values(&["answered"]),
        refused: requests.with_label_values(&["refused"]),
        refused_commands: counter(
            "refused_commands_total",
            format!("{kind} server control, command and write requests refused (the server is read-only)"),
        ),
        connections_total: counter("connections_total", format!("{kind} server connections accepted")),
        connections_refused: counter(
            "connections_refused_total",
            format!("{kind} server connections turned away (client not allowed, too many)"),
        ),
        bytes_in: bytes.with_label_values(&["in"]),
        bytes_out: bytes.with_label_values(&["out"]),
    });
    sets.insert(kind, m.clone());
    m
}

/// Register the series of a kind of server now, so that a disabled server shows zeros rather than nothing.
pub fn register_metrics(kind: &'static str) {
    drop(metrics_for(kind));
}

// ------------------------------------------------------------------------------------------------ the handle

/// What one connection has done. Plain atomics: the connection's task writes them, the status reads them.
#[derive(Debug)]
pub struct ConnStats {
    /// Requests received (answered, refused and ignored).
    pub requests: AtomicU64,
    pub answered: AtomicU64,
    pub refused: AtomicU64,
    /// Of the refused: control, command and write requests.
    pub refused_commands: AtomicU64,
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
    /// IEC 104: data transfer is on (STARTDT confirmed).
    pub started: AtomicBool,
    /// DNP3: the master's link address, [`NO_MASTER`] until it has sent a frame.
    pub master: AtomicU32,
    /// DNP3: events waiting in this connection's buffer. IEC 104: spontaneous changes waiting to be sent.
    pub queued: AtomicU64,
}

impl Default for ConnStats {
    fn default() -> Self {
        Self {
            requests: AtomicU64::new(0),
            answered: AtomicU64::new(0),
            refused: AtomicU64::new(0),
            refused_commands: AtomicU64::new(0),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            started: AtomicBool::new(false),
            master: AtomicU32::new(NO_MASTER),
            queued: AtomicU64::new(0),
        }
    }
}

struct ConnEntry {
    peer: SocketAddr,
    since: Timestamp,
    stats: Arc<ConnStats>,
}

struct Core {
    kind: &'static str,
    enabled: bool,
    bind: String,
    port: i64,
    max_connections: i64,
    running: AtomicBool,
    listen: Mutex<Option<String>>,
    since: Mutex<Option<Timestamp>>,
    /// The message, when, and whether it is why the server did not start (it is cleared when the server listens).
    last_error: Mutex<Option<(String, Timestamp, bool)>>,
    mapped: AtomicU64,
    unresolved: Mutex<(u64, Vec<Unresolved>)>,
    conns: Mutex<BTreeMap<u64, ConnEntry>>,
    next_conn: AtomicU64,
    current: AtomicU64,
    total: AtomicU64,
    turned_away: AtomicU64,
    answered: AtomicU64,
    refused: AtomicU64,
    refused_commands: AtomicU64,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    metrics: Arc<KindMetrics>,
}

/// A cheap handle: clone it into the server, the runtime and the API.
#[derive(Clone)]
pub struct ServerStatus(Arc<Core>);

impl std::fmt::Debug for ServerStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ServerStatus({} running={} connections={})", self.0.kind, self.running(), self.connections())
    }
}

impl ServerStatus {
    /// `kind` is the plugin kind (`modbus`, `iec104`, `dnp3`); it names the metrics (`<kind>_server_*`).
    pub fn new(kind: &'static str, enabled: bool, bind: &str, port: i64, max_connections: i64) -> Self {
        Self(Arc::new(Core {
            kind,
            enabled,
            bind: bind.to_string(),
            port,
            max_connections,
            running: AtomicBool::new(false),
            listen: Mutex::new(None),
            since: Mutex::new(None),
            last_error: Mutex::new(None),
            mapped: AtomicU64::new(0),
            unresolved: Mutex::new((0, Vec::new())),
            conns: Mutex::new(BTreeMap::new()),
            next_conn: AtomicU64::new(1),
            current: AtomicU64::new(0),
            total: AtomicU64::new(0),
            turned_away: AtomicU64::new(0),
            answered: AtomicU64::new(0),
            refused: AtomicU64::new(0),
            refused_commands: AtomicU64::new(0),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            metrics: metrics_for(kind),
        }))
    }

    pub fn kind(&self) -> &'static str {
        self.0.kind
    }

    pub fn enabled(&self) -> bool {
        self.0.enabled
    }

    pub fn running(&self) -> bool {
        self.0.running.load(Relaxed)
    }

    /// The address of the settings: what the server is to listen on.
    pub fn address(&self) -> (&str, u16) {
        (&self.0.bind, self.0.port as u16)
    }

    pub(crate) fn max_connections(&self) -> usize {
        self.0.max_connections as usize
    }

    /// Connections open now.
    pub fn connections(&self) -> u64 {
        self.0.current.load(Relaxed)
    }

    /// The points the map put on the air.
    pub fn mapped(&self) -> u64 {
        self.0.mapped.load(Relaxed)
    }

    /// The map entries whose tag the project does not have.
    pub fn unresolved(&self) -> u64 {
        lock(&self.0.unresolved).0
    }

    /// Connections accepted since the server was made.
    pub fn connections_total(&self) -> u64 {
        self.0.total.load(Relaxed)
    }

    /// Connections turned away (a client that is not allowed, too many).
    pub fn connections_turned_away(&self) -> u64 {
        self.0.turned_away.load(Relaxed)
    }

    pub fn answered(&self) -> u64 {
        self.0.answered.load(Relaxed)
    }

    pub fn refused(&self) -> u64 {
        self.0.refused.load(Relaxed)
    }

    pub fn last_error(&self) -> Option<String> {
        lock(&self.0.last_error).as_ref().map(|(e, _, _)| e.clone())
    }

    /// The points the map put on the air, and the tags it names that the project (its enabled `devices`) does not have: each
    /// is logged, and listed in the status with the reason.
    pub fn set_points(&self, mapped: usize, devices: &[Device], missing: &[String]) {
        self.0.mapped.store(mapped as u64, Relaxed);
        self.0.metrics.points.set(i64::try_from(mapped).unwrap_or(i64::MAX));
        for tag in missing {
            warn!(tag = %tag, "{}_server_tag_not_in_project", self.0.kind);
        }
        let listed = missing.iter().take(MAX_LISTED);
        let listed = listed.map(|t| Unresolved { tag: t.clone(), reason: unresolved_reason(devices, t) }).collect();
        *lock(&self.0.unresolved) = (missing.len() as u64, listed);
    }

    /// The server listens on `local` (the address the socket is really bound to).
    pub fn set_listening(&self, local: &str) {
        *lock(&self.0.listen) = Some(local.to_string());
        *lock(&self.0.since) = Some(Timestamp::now());
        self.0.running.store(true, Relaxed);
        self.0.metrics.running.set(1);
        // the reason the server did not start (this one's or the one it replaced) is over; a runtime error stays
        let mut last = lock(&self.0.last_error);
        if last.as_ref().is_some_and(|(_, _, start)| *start) {
            *last = None;
        }
    }

    /// The server does not listen any more (it ended, or it never started). Its connections are gone with its tasks.
    pub fn set_stopped(&self) {
        self.0.running.store(false, Relaxed);
        *lock(&self.0.listen) = None;
        self.0.metrics.running.set(0);
        self.0.metrics.connections.set(i64::try_from(self.connections()).unwrap_or(i64::MAX));
    }

    /// Record the last thing that went wrong while the server ran (a client that sent a frame that is not the protocol, a
    /// link that failed). It stays until another error replaces it.
    pub fn set_error(&self, error: impl Into<String>) {
        *lock(&self.0.last_error) = Some((error.into(), Timestamp::now(), false));
    }

    /// Record why the server did not start (the port is taken, the settings are refused). The error goes when the server
    /// listens, so a server whose port was freed and that was restarted shows no error.
    pub fn set_start_error(&self, error: impl Into<String>) {
        *lock(&self.0.last_error) = Some((error.into(), Timestamp::now(), true));
    }

    /// A server that replaces one that failed shows that one's error until it has listened itself: the supervisor makes a
    /// new server every time it restarts the old one, and the page must not flicker between "failed" and "no error".
    pub fn inherit_error(&self, old: &ServerStatus) {
        let old = lock(&old.0.last_error).clone();
        if let Some(e) = old {
            let mut mine = lock(&self.0.last_error);
            if mine.is_none() {
                *mine = Some(e);
            }
        }
    }

    /// A connection that was turned away before it was a connection.
    pub fn turn_away(&self) {
        self.0.turned_away.fetch_add(1, Relaxed);
        self.0.metrics.connections_refused.inc();
    }

    /// Register an accepted connection; it is removed when the guard is dropped.
    pub fn open(&self, peer: SocketAddr) -> ConnGuard {
        let id = self.0.next_conn.fetch_add(1, Relaxed);
        let stats = Arc::new(ConnStats::default());
        lock(&self.0.conns).insert(id, ConnEntry { peer, since: Timestamp::now(), stats: stats.clone() });
        let now = self.0.current.fetch_add(1, Relaxed) + 1;
        self.0.total.fetch_add(1, Relaxed);
        self.0.metrics.connections_total.inc();
        self.0.metrics.connections.set(i64::try_from(now).unwrap_or(i64::MAX));
        ConnGuard { core: self.0.clone(), id, stats }
    }

    /// The numbers every server has, as the status route answers them. `conn_extra` adds a server's own fields to the
    /// entry of each listed connection.
    pub fn snapshot(&self, conn_extra: &dyn Fn(&ConnStats, &mut Map<String, Json>)) -> Json {
        let c = &*self.0;
        let (listed, current) = {
            let conns = lock(&c.conns);
            let listed: Vec<Json> = conns
                .values()
                .take(MAX_LISTED)
                .map(|e| {
                    let s = &e.stats;
                    let mut m = Map::new();
                    m.insert("peer".into(), json!(e.peer.to_string()));
                    m.insert("since".into(), json!(iso_utc(e.since)));
                    m.insert("requests".into(), json!(s.requests.load(Relaxed)));
                    m.insert("answered".into(), json!(s.answered.load(Relaxed)));
                    m.insert("refused".into(), json!(s.refused.load(Relaxed)));
                    m.insert("refused_commands".into(), json!(s.refused_commands.load(Relaxed)));
                    m.insert("bytes_in".into(), json!(s.bytes_in.load(Relaxed)));
                    m.insert("bytes_out".into(), json!(s.bytes_out.load(Relaxed)));
                    conn_extra(s, &mut m);
                    Json::Object(m)
                })
                .collect();
            (listed, conns.len() as u64)
        };
        let (unresolved_count, unresolved) = lock(&c.unresolved).clone();
        let last = lock(&c.last_error).clone();
        json!({
            "name": c.kind,
            "enabled": c.enabled,
            "running": self.running(),
            "bind": c.bind,
            "port": c.port,
            "listen": lock(&c.listen).clone(),
            "since": lock(&c.since).filter(|_| self.running()).map(iso_utc),
            "last_error": last.as_ref().map(|(e, _, _)| e.clone()),
            "last_error_at": last.as_ref().map(|(_, t, _)| iso_utc(*t)),
            "points": {
                "mapped": c.mapped.load(Relaxed),
                "unresolved": unresolved_count,
                "unresolved_list": unresolved.iter().map(|u| json!({"tag": u.tag, "reason": u.reason})).collect::<Vec<_>>(),
            },
            "connections": {
                "current": current,
                "max": c.max_connections,
                "total": c.total.load(Relaxed),
                "turned_away": c.turned_away.load(Relaxed),
                "listed": listed,
                "listed_max": MAX_LISTED,
                "truncated": current > MAX_LISTED as u64,
            },
            "requests": {
                "answered": c.answered.load(Relaxed),
                "refused": c.refused.load(Relaxed),
                "refused_commands": c.refused_commands.load(Relaxed),
            },
            "bytes": {"in": c.bytes_in.load(Relaxed), "out": c.bytes_out.load(Relaxed)},
        })
    }

    /// One line of `GET /api/v1/north-servers`.
    pub fn summary(&self) -> Json {
        let c = &*self.0;
        json!({
            "name": c.kind, "enabled": c.enabled, "running": self.running(), "port": c.port,
            "connections": self.connections(), "points": c.mapped.load(Relaxed),
            "last_error": self.last_error(),
        })
    }

    /// What `/health` says: only what a monitor needs.
    pub fn health(&self) -> Json {
        json!({"enabled": self.0.enabled, "running": self.running(), "connections": self.connections()})
    }
}

/// One open connection. Dropping it removes the connection from the status.
pub struct ConnGuard {
    core: Arc<Core>,
    id: u64,
    pub stats: Arc<ConnStats>,
}

impl ConnGuard {
    /// A request that was answered.
    pub fn answered(&self) {
        self.stats.requests.fetch_add(1, Relaxed);
        self.stats.answered.fetch_add(1, Relaxed);
        self.core.answered.fetch_add(1, Relaxed);
        self.core.metrics.answered.inc();
    }

    /// A request that was refused. `command`: it asked to control, command or write something.
    pub fn refused(&self, command: bool) {
        self.stats.requests.fetch_add(1, Relaxed);
        self.stats.refused.fetch_add(1, Relaxed);
        self.core.refused.fetch_add(1, Relaxed);
        self.core.metrics.refused.inc();
        if command {
            self.stats.refused_commands.fetch_add(1, Relaxed);
            self.core.refused_commands.fetch_add(1, Relaxed);
            self.core.metrics.refused_commands.inc();
        }
    }

    /// Something that arrived and was neither answered nor refused (a frame the protocol says to drop).
    pub fn ignored(&self) {
        self.stats.requests.fetch_add(1, Relaxed);
    }

    pub fn bytes_in(&self, n: usize) {
        self.stats.bytes_in.fetch_add(n as u64, Relaxed);
        self.core.bytes_in.fetch_add(n as u64, Relaxed);
        self.core.metrics.bytes_in.inc_by(n as u64);
    }

    pub fn bytes_out(&self, n: usize) {
        self.stats.bytes_out.fetch_add(n as u64, Relaxed);
        self.core.bytes_out.fetch_add(n as u64, Relaxed);
        self.core.metrics.bytes_out.inc_by(n as u64);
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        lock(&self.core.conns).remove(&self.id);
        let now = self.core.current.fetch_sub(1, Relaxed).saturating_sub(1);
        self.core.metrics.connections.set(i64::try_from(now).unwrap_or(i64::MAX));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn status(kind: &'static str) -> ServerStatus {
        ServerStatus::new(kind, true, "127.0.0.1", 1502, 4)
    }

    #[test]
    fn a_server_that_never_ran_is_described() {
        let s = status("modbus");
        let v = s.snapshot(&|_, _| {});
        assert_eq!(
            (v["name"].clone(), v["enabled"].clone(), v["running"].clone()),
            (json!("modbus"), json!(true), json!(false))
        );
        assert_eq!(
            (v["bind"].clone(), v["port"].clone(), v["listen"].clone()),
            (json!("127.0.0.1"), json!(1502), Json::Null)
        );
        assert_eq!(v["connections"]["current"], 0);
        assert_eq!(v["connections"]["max"], 4);
        assert_eq!(v["requests"]["answered"], 0);
        assert!(v["last_error"].is_null() && v["since"].is_null());
    }

    #[test]
    fn listening_and_stopping_and_an_error_that_is_inherited_until_the_new_server_has_its_own() {
        let s = status("modbus");
        s.set_start_error("cannot listen on 127.0.0.1:1502: Address already in use");
        assert!(!s.running());
        let v = s.snapshot(&|_, _| {});
        assert_eq!(v["last_error"], "cannot listen on 127.0.0.1:1502: Address already in use");
        assert!(v["last_error_at"].as_str().is_some_and(|t| t.ends_with('Z')), "{v}");

        let next = status("modbus");
        assert!(next.last_error().is_none());
        next.inherit_error(&s);
        assert_eq!(next.last_error(), s.last_error(), "the new server shows why the old one failed");
        next.set_listening("127.0.0.1:1502");
        assert!(next.running());
        let v = next.snapshot(&|_, _| {});
        assert_eq!(v["listen"], "127.0.0.1:1502");
        assert!(v["since"].is_string());
        assert!(v["last_error"].is_null(), "a server that listens has no start error: {v}");
        // an error of the running server is not a start error: it stays
        next.set_error("127.0.0.1:5: not a Modbus TCP frame");
        next.set_listening("127.0.0.1:1502");
        assert_eq!(next.last_error().as_deref(), Some("127.0.0.1:5: not a Modbus TCP frame"));
        next.set_stopped();
        assert!(!next.running());
        assert!(next.snapshot(&|_, _| {})["since"].is_null());
        // a server that has its own error keeps it
        let third = status("modbus");
        third.set_start_error("own");
        third.inherit_error(&s);
        assert_eq!(third.last_error().as_deref(), Some("own"));
    }

    #[test]
    fn connections_are_counted_listed_and_removed_with_their_guard() {
        let s = status("iec104");
        let a = s.open(peer(1));
        let b = s.open(peer(2));
        assert_eq!((s.connections(), s.connections_total()), (2, 2));
        a.answered();
        a.answered();
        a.refused(true);
        a.refused(false);
        a.ignored();
        a.bytes_in(10);
        a.bytes_out(30);
        b.answered();
        a.stats.started.store(true, Relaxed);
        let v = s.snapshot(&|st, m| {
            m.insert("started".into(), json!(st.started.load(Relaxed)));
        });
        let list = v["connections"]["listed"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["peer"], "127.0.0.1:1");
        assert_eq!(
            (
                list[0]["requests"].clone(),
                list[0]["answered"].clone(),
                list[0]["refused"].clone(),
                list[0]["refused_commands"].clone()
            ),
            (json!(5), json!(2), json!(2), json!(1))
        );
        assert_eq!((list[0]["bytes_in"].clone(), list[0]["bytes_out"].clone()), (json!(10), json!(30)));
        assert_eq!((list[0]["started"].clone(), list[1]["started"].clone()), (json!(true), json!(false)));
        assert_eq!(v["requests"], json!({"answered": 3, "refused": 2, "refused_commands": 1}));
        assert_eq!(v["bytes"], json!({"in": 10, "out": 30}));
        drop(a);
        assert_eq!(s.connections(), 1);
        let v = s.snapshot(&|_, _| {});
        assert_eq!(v["connections"]["listed"].as_array().unwrap().len(), 1);
        assert_eq!(v["connections"]["listed"][0]["peer"], "127.0.0.1:2");
        assert_eq!(v["requests"]["answered"], 3, "the totals outlive the connection");
        drop(b);
        assert_eq!((s.connections(), s.connections_total()), (0, 2));
    }

    #[test]
    fn at_most_a_hundred_connections_are_listed_and_the_count_is_complete() {
        let s = ServerStatus::new("dnp3", true, "127.0.0.1", 20000, 1000);
        let guards: Vec<ConnGuard> = (0..130).map(|i| s.open(peer(1000 + i))).collect();
        let v = s.snapshot(&|_, _| {});
        assert_eq!(v["connections"]["current"], 130);
        assert_eq!(v["connections"]["listed"].as_array().unwrap().len(), MAX_LISTED);
        assert_eq!(v["connections"]["truncated"], true);
        assert_eq!(v["connections"]["listed"][0]["peer"], "127.0.0.1:1000", "the oldest first");
        drop(guards);
        assert_eq!(s.connections(), 0);
        s.turn_away();
        s.turn_away();
        assert_eq!(s.snapshot(&|_, _| {})["connections"]["turned_away"], 2);
    }

    #[test]
    fn points_and_the_entries_that_did_not_resolve() {
        let s = status("dnp3");
        let missing: Vec<String> = (0..150).map(|i| format!("Plant.PLC1.T{i}")).collect();
        s.set_points(7, &[device("Plant", "PLC1", &["Level"])], &missing);
        let v = s.snapshot(&|_, _| {});
        assert_eq!(v["points"]["mapped"], 7);
        assert_eq!(v["points"]["unresolved"], 150, "the count is complete");
        assert_eq!(v["points"]["unresolved_list"].as_array().unwrap().len(), MAX_LISTED);
        assert_eq!(
            v["points"]["unresolved_list"][0],
            json!({"tag": "Plant.PLC1.T0", "reason": "device Plant.PLC1 has no tag T0"})
        );
        assert_eq!((s.mapped(), s.unresolved()), (7, 150));
        assert_eq!(s.summary()["points"], 7);
    }

    fn device(channel: &str, name: &str, tags: &[&str]) -> Device {
        use opentag_core::config::{DType, Tag};
        let tags = tags.iter().map(|n| Tag::new(n, "40001", DType::Int32)).collect();
        Device::new(&format!("{channel}/{name}"), channel, name, "modbus_tcp", "192.0.2.1", 502, tags)
    }

    #[test]
    fn the_reason_says_whether_the_device_or_the_tag_is_missing() {
        let devices = vec![device("Plant", "PLC1", &["Level"]), device("Plant", "PLC1.B", &["Run"])];
        assert_eq!(unresolved_reason(&devices, "Plant.PLC1.Gone"), "device Plant.PLC1 has no tag Gone");
        assert_eq!(unresolved_reason(&devices, "Plant.PLC1.B.Gone"), "device Plant.PLC1.B has no tag Gone");
        assert!(unresolved_reason(&devices, "Other.PLC9.Level").starts_with("no enabled device"));
    }

    #[test]
    fn the_series_are_named_for_the_server_and_registered_once() {
        // another status of the same kind reuses the series (a restart makes a new status)
        let a = status("modbus");
        let b = status("modbus");
        a.set_points(3, &[], &[]);
        let _guard = a.open(peer(9));
        let text = opentag_core::metrics::render();
        for series in [
            "modbus_server_connections",
            "modbus_server_points",
            "modbus_server_running",
            "modbus_server_requests_total{result=\"answered\"}",
            "modbus_server_requests_total{result=\"refused\"}",
            "modbus_server_refused_commands_total",
        ] {
            assert!(text.contains(series), "{series} is exposed:\n{text}");
        }
        drop(b);
    }
}
