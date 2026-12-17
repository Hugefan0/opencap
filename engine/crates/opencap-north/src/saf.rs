//! Store-and-forward outbox in SQLite (Python `opencap.north.saf`), same schema and file
//! format, so an outbox written by one engine is drained by the other.
//!
//! Outbox-always: every outgoing message (data and status) is written here first; the MQTT
//! link drains it strictly in `id` order and deletes a row only after the broker's PUBACK.
//! WAL journal with `synchronous=NORMAL`. `max_bytes` caps `len(topic) + len(payload)` of
//! the queued messages; the oldest rows are dropped first and counted.
//!
//! Three more rules keep an outbox from taking the node down with it (plan 11, D-403 to D-405):
//!
//! - **Degraded mode (SAF-04).** When the file cannot be opened, or a write fails, the outbox does not fail the
//!   agent: new messages wait in a bounded memory queue (`memory_max`, the oldest dropped and counted), the open
//!   is retried every `retry`, and when it works the memory queue goes into the file in order. Rows that may
//!   still be in an unreadable file hold the drain, so the order never changes.
//! - **Free-disk reserve (SAF-06).** Below `min_free_bytes` of free space the queue stops growing: the oldest rows
//!   make room for a new message, or the new message is refused (`DiskPolicy`).
//! - **Controls (SAF-16).** Forwarding can be paused (messages keep queueing) and the queue purged.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, params_from_iter, Connection};
use serde_json::{json, Value};
use tracing::{error, info, warn};

use opencap_core::config::{DiskPolicy, SafCfg};
use opencap_core::metrics::METRICS;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS outbox (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,   -- AUTOINCREMENT: ids never go back, even when empty
    topic   TEXT    NOT NULL,
    payload BLOB    NOT NULL,
    qos     INTEGER NOT NULL,
    retain  INTEGER NOT NULL,
    size    INTEGER NOT NULL,                    -- len(topic utf-8) + len(payload)
    created REAL    NOT NULL                     -- unix time of put()
)
";
const CHUNK: usize = 500;
/// Ids of messages that wait in memory start here, far above any id a file will reach.
pub const MEMORY_ID_BASE: i64 = 1 << 60;
/// The window of the message rate behind "outage covered".
const RATE_WINDOW_S: u64 = 300;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutMsg {
    pub id: i64,
    pub topic: String,
    pub payload: Vec<u8>,
    pub qos: i64,
    pub retain: bool,
}

pub fn message_size(topic: &str, payload: &[u8]) -> i64 {
    (topic.len() + payload.len()) as i64
}

#[derive(Debug, thiserror::Error)]
pub enum SafError {
    #[error("StoreAndForward is closed")]
    Closed,
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Io(String),
}

/// Why a purge did not happen.
#[derive(Debug, PartialEq, Eq)]
pub enum PurgeError {
    /// The queue holds another number of messages than the caller saw.
    Changed {
        current: i64,
    },
    /// The file cannot be reached, so what is in it cannot be deleted.
    Unavailable(String),
    /// The caller's hook (the audit record) refused.
    Refused(String),
    Failed(String),
}

/// Free space in bytes of the disk that holds `path`'s directory; `None` when it cannot be read.
pub type FreeSpace = Arc<dyn Fn(&Path) -> Option<u64> + Send + Sync>;

/// The real free space: the nearest existing directory of `path`, what an unprivileged writer may use.
pub fn disk_free(path: &Path) -> Option<u64> {
    let mut dir = path.parent().unwrap_or(Path::new("."));
    if dir.as_os_str().is_empty() {
        dir = Path::new(".");
    }
    loop {
        if dir.is_dir() {
            return fs4::available_space(dir).ok();
        }
        match dir.parent() {
            Some(p) if !p.as_os_str().is_empty() => dir = p,
            _ => return fs4::available_space(Path::new(".")).ok(),
        }
    }
}

/// How an outbox behaves and what it is called.
#[derive(Clone)]
pub struct SafOptions {
    /// The agent's name in logs, metrics and system tags (`mqtt`, `sparkplug`, `logger-<destination>`).
    pub agent: String,
    /// This is the MQTT link's outbox: its size and drops are also the legacy `saf_*` metrics.
    pub metered: bool,
    pub min_free_bytes: i64,
    pub disk_policy: DiskPolicy,
    /// Messages kept in memory while the file is unavailable.
    pub memory_max: usize,
    /// Between two tries to open an unavailable file.
    pub retry: Duration,
    /// The shortest time between two looks at the free space.
    pub disk_check: Duration,
    pub free_space: FreeSpace,
    /// `PRAGMA synchronous=FULL` instead of `NORMAL` (`saf.sync: full`).
    pub full_sync: bool,
}

impl Default for SafOptions {
    fn default() -> Self {
        Self {
            agent: String::new(),
            metered: false,
            min_free_bytes: 0,
            disk_policy: DiskPolicy::DropOldest,
            memory_max: 10_000,
            retry: Duration::from_secs(30),
            disk_check: Duration::from_secs(1),
            free_space: Arc::new(disk_free),
            full_sync: false,
        }
    }
}

impl SafOptions {
    pub fn agent(name: &str) -> Self {
        Self { agent: name.to_string(), ..Self::default() }
    }

    /// The node's `saf` settings for the agent `name`.
    pub fn from_cfg(name: &str, cfg: &SafCfg) -> Self {
        Self {
            agent: name.to_string(),
            min_free_bytes: cfg.min_free_bytes,
            disk_policy: cfg.disk_policy,
            memory_max: usize::try_from(cfg.memory_max_messages).unwrap_or(10_000),
            full_sync: cfg.sync == opencap_core::config::SafSync::Full,
            ..Self::default()
        }
    }

    pub fn metered(mut self) -> Self {
        self.metered = true;
        self
    }
}

#[derive(Debug, Clone)]
struct Problem {
    /// `open` or `write`: what failed first.
    what: &'static str,
    reason: String,
    since: SystemTime,
}

struct Queued {
    id: i64,
    topic: String,
    payload: Vec<u8>,
    qos: i64,
    retain: bool,
    size: i64,
    created: f64,
}

#[derive(Default)]
struct Disk {
    free: Option<u64>,
    checked: Option<Instant>,
    low: bool,
}

/// Messages per second and bytes per second over the last five minutes.
#[derive(Default)]
struct Rate {
    started: Option<u64>,
    /// (second, messages, bytes)
    buckets: VecDeque<(u64, u64, u64)>,
}

impl Rate {
    fn record(&mut self, now: u64, size: i64) {
        self.started.get_or_insert(now);
        match self.buckets.back_mut() {
            Some(b) if b.0 == now => {
                b.1 += 1;
                b.2 += size.max(0) as u64;
            }
            _ => self.buckets.push_back((now, 1, size.max(0) as u64)),
        }
        while self.buckets.front().is_some_and(|b| b.0 + RATE_WINDOW_S <= now) {
            self.buckets.pop_front();
        }
    }

    /// `(messages/s, bytes/s)`; a window shorter than five minutes is divided by what has passed.
    fn per_second(&self, now: u64) -> (f64, f64) {
        let Some(started) = self.started else { return (0.0, 0.0) };
        let (mut m, mut b) = (0u64, 0u64);
        for x in self.buckets.iter().filter(|x| x.0 + RATE_WINDOW_S > now) {
            m += x.1;
            b += x.2;
        }
        let span = (now.saturating_sub(started) + 1).min(RATE_WINDOW_S) as f64;
        (m as f64 / span, b as f64 / span)
    }
}

/// What an outbox shows (`GET /api/v1/outboxes`, the metrics, the system tags): one snapshot, one source.
#[derive(Debug, Clone, PartialEq)]
pub struct SafStatus {
    pub agent: String,
    pub path: String,
    pub messages: u64,
    pub bytes: u64,
    pub max_bytes: u64,
    /// `max_bytes` - `bytes`, never below 0.
    pub capacity_bytes: u64,
    pub oldest_created: Option<f64>,
    pub oldest_age_s: Option<f64>,
    pub dropped: u64,
    pub dropped_disk: u64,
    pub dropped_memory: u64,
    pub purged: u64,
    /// The file is usable (not in degraded mode, not closed).
    pub available: bool,
    pub paused: bool,
    pub disk_low: bool,
    pub full: bool,
    pub disk_free_bytes: Option<u64>,
    pub min_free_bytes: u64,
    pub disk_policy: &'static str,
    pub memory_messages: u64,
    pub memory_max: u64,
    pub problem: Option<String>,
    pub last_error: Option<String>,
    pub problem_since: Option<f64>,
    pub rate_messages_s: f64,
    pub rate_bytes_s: f64,
    /// How long the free capacity lasts at the last five minutes' byte rate; `None` while nothing arrives.
    pub outage_covered_s: Option<f64>,
}

impl SafStatus {
    /// Free bytes above the reserve (`_OutboxDiskFreeBytes`, `saf_disk_free_bytes`); `None` when the disk is unread.
    pub fn disk_usable_bytes(&self) -> Option<u64> {
        self.disk_free_bytes.map(|f| f.saturating_sub(self.min_free_bytes))
    }

    /// `ok`, `paused`, `disk_low`, `degraded` (worst last).
    pub fn state(&self) -> &'static str {
        if !self.available {
            "degraded"
        } else if self.disk_low {
            "disk_low"
        } else if self.paused {
            "paused"
        } else {
            "ok"
        }
    }

    /// `unavailable` or `disk_low` (the `/health` `saf_problem`), `None` when the outbox is fine.
    pub fn problem_name(&self) -> Option<&'static str> {
        if !self.available {
            Some("unavailable")
        } else if self.disk_low {
            Some("disk_low")
        } else {
            None
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "agent": self.agent, "path": self.path, "state": self.state(),
            "messages": self.messages, "bytes": self.bytes, "max_bytes": self.max_bytes,
            "capacity_bytes": self.capacity_bytes, "oldest_age_s": self.oldest_age_s,
            "dropped": self.dropped, "dropped_disk": self.dropped_disk, "dropped_memory": self.dropped_memory,
            "purged": self.purged, "available": self.available, "paused": self.paused,
            "disk_low": self.disk_low, "full": self.full, "disk_free_bytes": self.disk_free_bytes,
            "disk_usable_bytes": self.disk_usable_bytes(),
            "min_free_bytes": self.min_free_bytes, "disk_policy": self.disk_policy,
            "memory_messages": self.memory_messages, "memory_max": self.memory_max,
            "problem": self.problem_name(), "last_error": self.last_error,
            "problem_since": self.problem_since,
            "rate_messages_s": round3(self.rate_messages_s), "rate_bytes_s": round3(self.rate_bytes_s),
            "outage_covered_s": self.outage_covered_s.map(round3),
        })
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub struct StoreAndForward {
    pub path: PathBuf,
    pub max_bytes: i64,
    opts: SafOptions,
    db: Option<Connection>,
    closed: bool,
    /// Rows in the file, as last known (an unreachable file keeps the number it had).
    count: i64,
    bytes: i64,
    /// Rows dropped (size cap, disk reserve, full memory queue) since the outbox was opened.
    dropped: u64,
    dropped_disk: u64,
    dropped_memory: u64,
    // degraded mode
    problem: Option<Problem>,
    last_attempt: Option<Instant>,
    mem: VecDeque<Queued>,
    mem_bytes: i64,
    mem_next: i64,
    /// File rows may exist that cannot be read now: nothing is forwarded from memory ahead of them.
    held: bool,
    /// Acknowledged file rows that could not be deleted yet.
    pending_acks: Vec<i64>,
    /// Memory ids that became file ids at recovery (a window may still be in flight).
    remap: HashMap<i64, i64>,
    /// The same map as of the last recovery, kept for [`StoreAndForward::peek_after`]: a drain that had sent messages
    /// from memory holds a memory id as its place in the queue, and the file ids that replaced them are in the same order.
    recovered: BTreeMap<i64, i64>,
    oldest_cached: Option<f64>,
    disk: Disk,
    paused: bool,
    purged: u64,
    rate: Rate,
}

impl StoreAndForward {
    pub fn open(path: impl AsRef<Path>, max_bytes: i64) -> Result<Self, SafError> {
        Self::open_with(path.as_ref(), max_bytes, SafOptions::default().metered())
    }

    /// An outbox of another agent (the data logger's): it does not move the MQTT outbox's metrics.
    pub fn open_unmetered(path: impl AsRef<Path>, max_bytes: i64) -> Result<Self, SafError> {
        Self::open_with(path.as_ref(), max_bytes, SafOptions::default())
    }

    /// Open the file or fail: for tools and tests. The engine uses [`StoreAndForward::open_or_degraded`].
    pub fn open_with(path: &Path, max_bytes: i64, opts: SafOptions) -> Result<Self, SafError> {
        let (db, count, bytes) = open_db(path, false, opts.full_sync)?;
        let mut s = Self::empty(path, max_bytes, opts);
        s.db = Some(db);
        s.count = count;
        s.bytes = bytes;
        s.after_open();
        Ok(s)
    }

    /// Open the file, or start in degraded mode when it cannot be (`saf.open_failed`): the agent keeps running, new
    /// messages wait in memory and the open is tried again every `opts.retry`. A file that is not a database is
    /// moved aside (`saf.corrupt`), never deleted, and a new one is made.
    pub fn open_or_degraded(path: &Path, max_bytes: i64, opts: SafOptions) -> Self {
        let full_sync = opts.full_sync;
        let mut s = Self::empty(path, max_bytes, opts);
        s.last_attempt = Some(Instant::now());
        match open_db(path, true, full_sync) {
            Ok((db, count, bytes)) => {
                s.db = Some(db);
                s.count = count;
                s.bytes = bytes;
                s.after_open();
            }
            Err(e) => {
                // a file that exists but cannot be opened may hold rows: they keep the drain back
                s.held = path.exists();
                s.fail("open", e.to_string());
            }
        }
        s
    }

    fn empty(path: &Path, max_bytes: i64, opts: SafOptions) -> Self {
        Self {
            path: path.to_path_buf(),
            max_bytes,
            opts,
            db: None,
            closed: false,
            count: 0,
            bytes: 0,
            dropped: 0,
            dropped_disk: 0,
            dropped_memory: 0,
            problem: None,
            last_attempt: None,
            mem: VecDeque::new(),
            mem_bytes: 0,
            mem_next: MEMORY_ID_BASE,
            held: false,
            pending_acks: Vec::new(),
            remap: HashMap::new(),
            recovered: BTreeMap::new(),
            oldest_cached: None,
            disk: Disk::default(),
            paused: false,
            purged: 0,
            rate: Rate::default(),
        }
    }

    fn after_open(&mut self) {
        if self.count > 0 {
            info!(agent = %self.opts.agent, path = %self.path.display(), messages = self.count, bytes = self.bytes,
                  "saf_reopened");
        }
        if let Err(e) = self.trim_to(self.max_bytes, false) {
            // max_bytes may have been lowered; a failed trim is a failed write
            self.fail("write", e.to_string());
        }
        self.gauge();
    }

    fn agent_label(&self) -> Option<&str> {
        Some(self.opts.agent.as_str()).filter(|a| !a.is_empty())
    }

    fn gauge(&self) {
        if self.opts.metered {
            METRICS.saf_queue.set(self.count());
        }
    }

    pub fn agent(&self) -> &str {
        &self.opts.agent
    }

    /// Rows the caps have dropped since the outbox was opened (size cap, disk reserve, full memory queue).
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    pub fn dropped_disk(&self) -> u64 {
        self.dropped_disk
    }

    fn count_dropped(&mut self, n: u64, disk: bool, memory: bool) {
        self.dropped += n;
        if self.opts.metered {
            METRICS.saf_dropped.inc_by(n);
        }
        if let Some(a) = self.agent_label() {
            METRICS.north_dropped.with_label_values(&[a]).inc_by(n);
        }
        if disk {
            self.dropped_disk += n;
            if let Some(a) = self.agent_label() {
                METRICS.saf_dropped_disk.with_label_values(&[a]).inc_by(n);
            }
        }
        if memory {
            self.dropped_memory += n;
            if let Some(a) = self.agent_label() {
                METRICS.saf_dropped_memory.with_label_values(&[a]).inc_by(n);
            }
        }
    }

    fn db(&self) -> Result<&Connection, SafError> {
        self.db.as_ref().ok_or(SafError::Closed)
    }

    // ------------------------------------------------------------------------------------ degraded mode

    /// The file failed: leave file mode (`what` is `open` or `write`). Queued rows stay in the file.
    fn fail(&mut self, what: &'static str, reason: String) {
        let first = self.problem.is_none();
        if first {
            self.oldest_cached = self.db.as_ref().and_then(query_oldest);
            self.problem = Some(Problem { what, reason: reason.clone(), since: SystemTime::now() });
            // rows in the file that cannot be read now hold the drain; an empty file does not
            self.held = self.held || self.count > 0;
        } else if let Some(p) = &mut self.problem {
            p.reason = reason.clone();
        }
        self.db = None;
        if what == "write" && first {
            error!(agent = %self.opts.agent, path = %self.path.display(), reason = %reason,
                   memory_max = self.opts.memory_max, "saf.write_failed");
        } else {
            error!(agent = %self.opts.agent, path = %self.path.display(), reason = %reason,
                   memory_max = self.opts.memory_max, "saf.open_failed");
        }
    }

    /// Try to leave degraded mode when the retry time has passed.
    fn maybe_recover(&mut self) {
        if self.closed || self.db.is_some() {
            return;
        }
        if self.last_attempt.is_some_and(|t| t.elapsed() < self.opts.retry) {
            return;
        }
        self.last_attempt = Some(Instant::now());
        self.recover();
    }

    fn recover(&mut self) {
        let (mut db, _, _) = match open_db(&self.path, true, self.opts.full_sync) {
            Ok(x) => x,
            Err(e) => {
                self.fail("open", e.to_string());
                return;
            }
        };
        // acknowledged rows are deleted, then the memory queue goes in behind what the file holds, in one transaction
        let moved = (|| -> Result<HashMap<i64, i64>, rusqlite::Error> {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            for chunk in self.pending_acks.chunks(CHUNK) {
                let marks = vec!["?"; chunk.len()].join(",");
                tx.execute(&format!("DELETE FROM outbox WHERE id IN ({marks})"), params_from_iter(chunk.iter()))?;
            }
            let mut map = HashMap::new();
            {
                let mut ins = tx.prepare(
                    "INSERT INTO outbox (topic, payload, qos, retain, size, created) VALUES (?, ?, ?, ?, ?, ?)",
                )?;
                for q in &self.mem {
                    ins.execute(params![q.topic, q.payload, q.qos, q.retain as i64, q.size, q.created])?;
                    map.insert(q.id, tx.last_insert_rowid());
                }
            }
            tx.commit()?;
            Ok(map)
        })();
        let map = match moved {
            Ok(m) => m,
            Err(e) => {
                self.fail("open", e.to_string());
                return;
            }
        };
        let counted: Result<(i64, i64), _> =
            db.query_row("SELECT COUNT(*), COALESCE(SUM(size), 0) FROM outbox", [], |r| Ok((r.get(0)?, r.get(1)?)));
        let Ok((count, bytes)) = counted else {
            self.fail("open", "the outbox cannot be counted".into());
            return;
        };
        let (flushed, since) = (self.mem.len(), self.problem.as_ref().map(|p| p.since));
        self.mem.clear();
        self.mem_bytes = 0;
        self.pending_acks.clear();
        self.recovered = map.iter().map(|(k, v)| (*k, *v)).collect();
        self.remap = map;
        self.db = Some(db);
        self.count = count;
        self.bytes = bytes;
        self.held = false;
        self.problem = None;
        self.oldest_cached = None;
        let down_s = since.and_then(|t| t.elapsed().ok()).map_or(0.0, |d| d.as_secs_f64());
        info!(agent = %self.opts.agent, path = %self.path.display(), flushed, queued = count,
              down_s = round3(down_s), "saf.recovered");
        if let Err(e) = self.trim_to(self.max_bytes, false) {
            self.fail("write", e.to_string());
        }
        self.gauge();
    }

    fn mem_push(&mut self, topic: &str, payload: &[u8], qos: i64, retain: bool, size: i64, created: f64) -> i64 {
        if self.mem.len() >= self.opts.memory_max.max(1) {
            if let Some(old) = self.mem.pop_front() {
                self.mem_bytes -= old.size;
                self.count_dropped(1, false, true);
                warn!(agent = %self.opts.agent, memory_max = self.opts.memory_max, dropped = self.dropped_memory,
                      "saf.memory_full");
            }
        }
        let id = self.mem_next;
        self.mem_next += 1;
        self.mem.push_back(Queued {
            id,
            topic: topic.to_string(),
            payload: payload.to_vec(),
            qos,
            retain,
            size,
            created,
        });
        self.mem_bytes += size;
        self.gauge();
        id
    }

    /// Give a stopped or paused outbox its housekeeping: try to open an unavailable file, look at the free space.
    /// Called by the agent's idle loop; cheap.
    pub fn maintain(&mut self) {
        self.maybe_recover();
        self.refresh_disk();
    }

    /// True while the agent's loop must come back to [`StoreAndForward::maintain`] without a message to wake it.
    pub fn needs_attention(&self) -> bool {
        !self.closed && (self.db.is_none() || self.paused)
    }

    // ------------------------------------------------------------------------------------ disk reserve

    fn refresh_disk(&mut self) -> bool {
        let due = self.disk.checked.is_none_or(|t| t.elapsed() >= self.opts.disk_check);
        if due {
            self.disk.free = (self.opts.free_space)(&self.path);
            self.disk.checked = Some(Instant::now());
            let low = self.opts.min_free_bytes > 0
                && self.disk.free.is_some_and(|f| i64::try_from(f).unwrap_or(i64::MAX) < self.opts.min_free_bytes);
            if low != self.disk.low {
                if low {
                    warn!(agent = %self.opts.agent, path = %self.path.display(), free_bytes = self.disk.free,
                          min_free_bytes = self.opts.min_free_bytes, policy = self.opts.disk_policy.as_str(),
                          "saf.disk_low");
                } else {
                    info!(agent = %self.opts.agent, free_bytes = self.disk.free, "saf.disk_ok");
                }
            }
            self.disk.low = low;
        }
        self.disk.low
    }

    // ------------------------------------------------------------------------------------ the queue

    /// Drop the oldest rows until the file's queue fits in `limit` bytes. `disk`: the limit is the disk reserve's.
    fn trim_to(&mut self, limit: i64, disk: bool) -> Result<(), SafError> {
        let excess = self.bytes - limit;
        if excess <= 0 || self.db.is_none() {
            return Ok(());
        }
        let (mut dropped, mut freed) = (0i64, 0i64);
        let mut cutoff: Option<i64> = None;
        {
            let db = self.db()?;
            db.execute_batch("BEGIN IMMEDIATE")?;
            let result = (|| -> Result<(), rusqlite::Error> {
                let mut stmt = db.prepare("SELECT id, size FROM outbox WHERE id > ? ORDER BY id LIMIT 256")?;
                'outer: while freed < excess {
                    let rows: Vec<(i64, i64)> = stmt
                        .query_map([cutoff.unwrap_or(0)], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<Result<_, _>>()?;
                    if rows.is_empty() {
                        break;
                    }
                    for (id, size) in rows {
                        cutoff = Some(id);
                        freed += size;
                        dropped += 1;
                        if freed >= excess {
                            break 'outer;
                        }
                    }
                }
                if let Some(c) = cutoff {
                    db.execute("DELETE FROM outbox WHERE id <= ?", [c])?;
                }
                Ok(())
            })();
            match result {
                Ok(()) => db.execute_batch("COMMIT")?,
                Err(e) => {
                    let _ = db.execute_batch("ROLLBACK");
                    return Err(e.into());
                }
            }
        }
        self.count -= dropped;
        self.bytes -= freed;
        self.count_dropped(dropped as u64, disk, false);
        // At the cap every put() drops a row or two: one line each, which the engine's flood
        // control (LOG-R7) turns into the first line and a summary with `suppressed` a minute.
        if disk {
            warn!(agent = %self.opts.agent, dropped = dropped as u64, free_bytes = self.disk.free,
                  min_free_bytes = self.opts.min_free_bytes, queued = self.count, "saf.disk_low");
        } else {
            warn!(
                dropped = dropped as u64,
                max_bytes = self.max_bytes,
                up_to_id = cutoff.unwrap_or(0),
                queued = self.count,
                "saf_dropped_oldest"
            );
        }
        Ok(())
    }

    /// Append a message; returns its id. May drop the oldest rows to respect max_bytes (a
    /// single message larger than max_bytes is dropped right away, and counted). In degraded mode the message waits
    /// in memory (id >= [`MEMORY_ID_BASE`]); a message the disk reserve refuses returns id 0 and is counted.
    pub fn put(&mut self, topic: &str, payload: &[u8], qos: i64, retain: bool) -> Result<i64, SafError> {
        if self.closed {
            return Err(SafError::Closed);
        }
        let size = message_size(topic, payload);
        let created = now_secs();
        self.rate.record(created as u64, size);
        self.maybe_recover();
        if self.db.is_none() {
            return Ok(self.mem_push(topic, payload, qos, retain, size, created));
        }
        let low = self.refresh_disk();
        let mut limit = self.max_bytes;
        if low {
            if self.opts.disk_policy == DiskPolicy::Refuse {
                self.count_dropped(1, true, false);
                warn!(agent = %self.opts.agent, dropped = 1u64, free_bytes = self.disk.free,
                      min_free_bytes = self.opts.min_free_bytes, queued = self.count, policy = "refuse",
                      "saf.disk_low");
                return Ok(0);
            }
            // the queue may not grow: the new message pushes out as many bytes of the oldest as it adds
            limit = limit.min(self.bytes);
        }
        let inserted = self.db()?.execute(
            "INSERT INTO outbox (topic, payload, qos, retain, size, created) VALUES (?, ?, ?, ?, ?, ?)",
            params![topic, payload, qos, retain as i64, size, created],
        );
        let id = match inserted {
            Ok(_) => self.db()?.last_insert_rowid(),
            Err(e) => {
                self.fail("write", e.to_string());
                return Ok(self.mem_push(topic, payload, qos, retain, size, created));
            }
        };
        self.count += 1;
        self.bytes += size;
        if let Err(e) = self.trim_to(limit, low) {
            self.fail("write", e.to_string());
        }
        self.gauge();
        Ok(id)
    }

    /// The oldest `limit` messages, oldest first. Nothing is removed. In degraded mode: the memory queue.
    pub fn peek(&self, limit: usize) -> Result<Vec<OutMsg>, SafError> {
        self.peek_from(0, limit)
    }

    /// The oldest `limit` messages with an id above `after`, oldest first (`WHERE id > ? ORDER BY id`; in degraded mode
    /// the same filter on the memory queue). Ids only grow, so `after` = the id of the last message handed out is a
    /// place in the queue that other messages can be deleted around.
    fn peek_from(&self, after: i64, limit: usize) -> Result<Vec<OutMsg>, SafError> {
        if self.closed {
            return Err(SafError::Closed);
        }
        let Some(db) = self.db.as_ref() else {
            return Ok(self
                .mem
                .iter()
                .filter(|q| q.id > after)
                .take(limit)
                .map(|q| OutMsg {
                    id: q.id,
                    topic: q.topic.clone(),
                    payload: q.payload.clone(),
                    qos: q.qos,
                    retain: q.retain,
                })
                .collect());
        };
        let mut stmt =
            db.prepare_cached("SELECT id, topic, payload, qos, retain FROM outbox WHERE id > ? ORDER BY id LIMIT ?")?;
        let rows = stmt
            .query_map(params![after, limit as i64], |r| {
                Ok(OutMsg {
                    id: r.get(0)?,
                    topic: r.get(1)?,
                    payload: r.get(2)?,
                    qos: r.get(3)?,
                    retain: r.get::<_, i64>(4)? != 0,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// What the agent may send now: [`StoreAndForward::peek`], except nothing while paused, and nothing from the memory
    /// queue while unread rows of the file are ahead of it.
    pub fn peek_drain(&mut self, limit: usize) -> Result<Vec<OutMsg>, SafError> {
        if self.closed {
            return Err(SafError::Closed);
        }
        self.maybe_recover();
        if self.paused || (self.db.is_none() && self.held) {
            return Ok(Vec::new());
        }
        self.peek(limit)
    }

    /// What the agent may send now after the message `after` (the id of the last one it handed out; 0: from the
    /// oldest): the next `limit` messages, under the same rules as [`StoreAndForward::peek_drain`] (nothing while
    /// paused, nothing from the memory queue while unread rows of the file are ahead of it). A pipelined drain asks
    /// for more as acknowledgements free its slots, and deletes in order behind them, so it never reads a row twice.
    pub fn peek_after(&mut self, after: i64, limit: usize) -> Result<Vec<OutMsg>, SafError> {
        if self.closed {
            return Err(SafError::Closed);
        }
        self.maybe_recover();
        if self.paused || (self.db.is_none() && self.held) {
            return Ok(Vec::new());
        }
        let after = self.cursor_in_file(after);
        self.peek_from(after, limit)
    }

    /// `after`, as a place in the file's queue. A message that waited in memory was given a file id at recovery; a
    /// drain that sent it still names it by its memory id, so its place is the file id of the last such message at or
    /// before it (0 when there is none: nothing of what moved was sent, so all of it is still to send).
    fn cursor_in_file(&self, after: i64) -> i64 {
        if after < MEMORY_ID_BASE || self.db.is_none() {
            return after;
        }
        self.recovered.range(..=after).next_back().map_or(0, |(_, file_id)| *file_id)
    }

    /// Delete acknowledged messages. Unknown ids (already acked or dropped) are ignored. A file that cannot be written
    /// keeps the ids and deletes them when it comes back, so nothing is sent twice for it.
    pub fn ack(&mut self, ids: &[i64]) -> Result<(), SafError> {
        if self.closed {
            return Err(SafError::Closed);
        }
        let mut seen = HashSet::new();
        let mut file_ids: Vec<i64> = Vec::with_capacity(ids.len());
        let mut memory_ids: HashSet<i64> = HashSet::new();
        for &i in ids {
            if !seen.insert(i) {
                continue;
            }
            if i < MEMORY_ID_BASE {
                file_ids.push(i);
            } else if self.db.is_some() {
                // it went into the file at recovery
                if let Some(new) = self.remap.remove(&i) {
                    file_ids.push(new);
                }
            } else {
                memory_ids.insert(i);
            }
        }
        if !memory_ids.is_empty() {
            let before = self.mem.len();
            self.mem.retain(|q| !memory_ids.contains(&q.id));
            if self.mem.len() != before {
                self.mem_bytes = self.mem.iter().map(|q| q.size).sum();
            }
        }
        if file_ids.is_empty() {
            self.gauge();
            return Ok(());
        }
        if self.db.is_none() {
            self.pending_acks.extend(file_ids);
            return Ok(());
        }
        let (mut removed, mut freed) = (0i64, 0i64);
        let done = {
            let db = self.db()?;
            db.execute_batch("BEGIN IMMEDIATE").and_then(|()| {
                let result = (|| -> Result<(), rusqlite::Error> {
                    for chunk in file_ids.chunks(CHUNK) {
                        let marks = vec!["?"; chunk.len()].join(",");
                        let (n, size): (i64, i64) = db.query_row(
                            &format!("SELECT COUNT(*), COALESCE(SUM(size), 0) FROM outbox WHERE id IN ({marks})"),
                            params_from_iter(chunk.iter()),
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )?;
                        db.execute(
                            &format!("DELETE FROM outbox WHERE id IN ({marks})"),
                            params_from_iter(chunk.iter()),
                        )?;
                        removed += n;
                        freed += size;
                    }
                    Ok(())
                })();
                match result {
                    Ok(()) => db.execute_batch("COMMIT"),
                    Err(e) => {
                        let _ = db.execute_batch("ROLLBACK");
                        Err(e)
                    }
                }
            })
        };
        match done {
            Ok(()) => {
                self.count -= removed;
                self.bytes -= freed;
            }
            Err(e) => {
                self.fail("write", e.to_string());
                self.pending_acks.extend(file_ids);
            }
        }
        self.gauge();
        Ok(())
    }

    /// Messages queued: in the file and in memory.
    pub fn count(&self) -> i64 {
        self.count + self.mem.len() as i64
    }

    /// Unix time (seconds) the oldest queued message was put, `None` when empty or closed
    /// (system tag `_OutboxAgeS`).
    pub fn oldest_created(&self) -> Option<f64> {
        if self.closed {
            return None;
        }
        match &self.db {
            Some(db) => query_oldest(db),
            None => self.oldest_cached.or_else(|| self.mem.front().map(|q| q.created)),
        }
    }

    /// Logical queue size: sum of topic + payload bytes (what max_bytes limits), file and memory.
    pub fn size_bytes(&self) -> i64 {
        self.bytes + self.mem_bytes
    }

    /// The file is open and writable as far as we know.
    pub fn available(&self) -> bool {
        !self.closed && self.db.is_some()
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    /// Hold back forwarding; messages keep queueing. Lasts until [`StoreAndForward::resume`] or a restart.
    pub fn pause(&mut self) {
        if !self.paused {
            self.paused = true;
            info!(agent = %self.opts.agent, queued = self.count(), "saf.paused");
        }
    }

    pub fn resume(&mut self) {
        if self.paused {
            self.paused = false;
            info!(agent = %self.opts.agent, queued = self.count(), "saf.resumed");
        }
    }

    /// Delete every queued message. With `expected`, only when the queue holds exactly that many (the caller saw
    /// the number); `before(n)` runs with the number about to go, and its `Err` stops the purge (the audit record).
    /// Returns how many were deleted.
    pub fn purge(
        &mut self,
        expected: Option<i64>,
        before: &mut dyn FnMut(i64) -> Result<(), String>,
    ) -> Result<i64, PurgeError> {
        if self.closed {
            return Err(PurgeError::Unavailable("the outbox is closed".into()));
        }
        self.maybe_recover();
        let Some(db) = self.db.as_ref() else {
            let why = self.problem.as_ref().map_or_else(|| "the file is not open".to_string(), |p| p.reason.clone());
            return Err(PurgeError::Unavailable(format!("the outbox file cannot be reached ({why})")));
        };
        let current = self.count;
        if expected.is_some_and(|e| e != current) {
            return Err(PurgeError::Changed { current });
        }
        before(current).map_err(PurgeError::Refused)?;
        if let Err(e) = db.execute("DELETE FROM outbox", []) {
            return Err(PurgeError::Failed(e.to_string()));
        }
        // the file shrinks: the WAL is folded back and truncated (best effort, a reader may hold it)
        let _ = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        self.count = 0;
        self.bytes = 0;
        self.purged += current as u64;
        self.remap.clear();
        info!(agent = %self.opts.agent, purged = current, "saf.purged");
        self.gauge();
        Ok(current)
    }

    /// One snapshot of everything an outbox shows.
    pub fn status(&mut self) -> SafStatus {
        self.maybe_recover();
        self.refresh_disk();
        let now = now_secs();
        let oldest = self.oldest_created();
        let bytes = self.size_bytes().max(0) as u64;
        let max = self.max_bytes.max(0) as u64;
        let capacity = max.saturating_sub(bytes);
        let (rate_m, rate_b) = self.rate.per_second(now as u64);
        let problem = self.problem.clone();
        SafStatus {
            agent: self.opts.agent.clone(),
            path: self.path.display().to_string(),
            messages: self.count().max(0) as u64,
            bytes,
            max_bytes: max,
            capacity_bytes: capacity,
            oldest_created: oldest,
            oldest_age_s: oldest.filter(|_| self.count() > 0).map(|t| (now - t).max(0.0)),
            dropped: self.dropped,
            dropped_disk: self.dropped_disk,
            dropped_memory: self.dropped_memory,
            purged: self.purged,
            available: self.available(),
            paused: self.paused,
            disk_low: self.disk.low,
            full: !self.closed && self.db.is_some() && bytes >= max,
            disk_free_bytes: self.disk.free,
            min_free_bytes: self.opts.min_free_bytes.max(0) as u64,
            disk_policy: self.opts.disk_policy.as_str(),
            memory_messages: self.mem.len() as u64,
            memory_max: self.opts.memory_max as u64,
            problem: problem.as_ref().map(|p| p.what.to_string()),
            last_error: problem.as_ref().map(|p| p.reason.clone()),
            problem_since: problem
                .as_ref()
                .and_then(|p| p.since.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64()),
            rate_messages_s: rate_m,
            rate_bytes_s: rate_b,
            outage_covered_s: (rate_b > 0.0).then(|| capacity as f64 / rate_b),
        }
    }

    /// Close the file. Idempotent. Queued messages stay on disk for the next start (memory-only messages are lost).
    pub fn close(&mut self) {
        self.db = None;
        self.closed = true;
    }

    pub fn closed(&self) -> bool {
        self.closed
    }
}

fn query_oldest(db: &Connection) -> Option<f64> {
    db.query_row("SELECT created FROM outbox ORDER BY id LIMIT 1", [], |r| r.get(0)).ok()
}

/// Open (creating the directory and the file), set the journal and the schema, and count the rows.
/// `repair`: a file that is not a database is moved aside to `<file>.corrupt-<unix time>` (`saf.corrupt`) and a new
/// one is made.
fn open_db(path: &Path, repair: bool, full_sync: bool) -> Result<(Connection, i64, i64), SafError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| SafError::Io(format!("cannot create {}: {e}", parent.display())))?;
    }
    match open_file(path, full_sync) {
        Err(SafError::Sqlite(e)) if repair && is_corrupt(&e) => {
            let aside = move_aside(path)?;
            error!(path = %path.display(), moved_to = %aside.display(), reason = %e, "saf.corrupt");
            open_file(path, full_sync)
        }
        other => other,
    }
}

fn open_file(path: &Path, full_sync: bool) -> Result<(Connection, i64, i64), SafError> {
    let db = Connection::open(path)?;
    let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        warn!(path = %path.display(), journal_mode = %mode, "saf_not_wal");
    }
    db.execute_batch(if full_sync { "PRAGMA synchronous=FULL" } else { "PRAGMA synchronous=NORMAL" })?;
    db.execute_batch(SCHEMA)?;
    let (count, size): (i64, i64) =
        db.query_row("SELECT COUNT(*), COALESCE(SUM(size), 0) FROM outbox", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok((db, count, size))
}

fn is_corrupt(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(f, _)
            if matches!(f.code, rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt)
    )
}

/// `<file>` (and its `-wal` and `-shm`) to `<file>.corrupt-<unix time>`: kept for the operator, never deleted.
fn move_aside(path: &Path) -> Result<PathBuf, SafError> {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let name = file_name(path);
    let aside_name = format!("{name}.corrupt-{stamp}");
    let aside = path.with_file_name(&aside_name);
    std::fs::rename(path, &aside)
        .map_err(|e| SafError::Io(format!("cannot move the damaged file {} aside: {e}", path.display())))?;
    for suffix in ["-wal", "-shm"] {
        let side = path.with_file_name(format!("{name}{suffix}"));
        if side.exists() {
            let _ = std::fs::rename(&side, path.with_file_name(format!("{aside_name}{suffix}")));
        }
    }
    Ok(aside)
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Move an agent's old outbox file to its new place (SAF-19): `old` (with its `-wal` and `-shm`) becomes `new` when
/// `new` does not exist. Returns what happened, so the caller can log it. Nothing is ever overwritten or deleted:
/// when both files exist the new one is used and the old one stays where it is.
#[derive(Debug, PartialEq, Eq)]
pub enum Adoption {
    /// There is no old file.
    Nothing,
    /// `old` was moved to `new`.
    Moved,
    /// Both exist: `old` is left alone and not read.
    BothExist,
    Failed(String),
}

pub fn adopt_legacy(old: &Path, new: &Path) -> Adoption {
    if old == new || !old.is_file() {
        return Adoption::Nothing;
    }
    if new.exists() {
        return Adoption::BothExist;
    }
    if let Some(parent) = new.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return Adoption::Failed(format!("cannot create {}: {e}", parent.display()));
        }
    }
    // the side files first: a crash between the renames leaves a main file that opens without them
    for suffix in ["-wal", "-shm"] {
        let (from, to) = (
            old.with_file_name(format!("{}{suffix}", file_name(old))),
            new.with_file_name(format!("{}{suffix}", file_name(new))),
        );
        if from.exists() {
            if let Err(e) = std::fs::rename(&from, &to) {
                return Adoption::Failed(format!("cannot move {}: {e}", from.display()));
            }
        }
    }
    match std::fs::rename(old, new) {
        Ok(()) => Adoption::Moved,
        Err(e) => Adoption::Failed(format!("cannot move {}: {e}", old.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("opencap-saf-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.join("saf.sqlite")
    }

    #[test]
    fn put_peek_ack_in_order() {
        let mut s = StoreAndForward::open(tmp("order"), 10_000_000).unwrap();
        let ids: Vec<i64> =
            (0..5).map(|i| s.put(&format!("t/{i}"), format!("p{i}").as_bytes(), 1, false).unwrap()).collect();
        s.put("s/status", b"{\"state\":\"ok\"}", 1, true).unwrap();
        let msgs = s.peek(10).unwrap();
        assert_eq!(
            msgs.iter().map(|m| m.topic.as_str()).collect::<Vec<_>>(),
            ["t/0", "t/1", "t/2", "t/3", "t/4", "s/status"]
        );
        assert_eq!(msgs[0], OutMsg { id: ids[0], topic: "t/0".into(), payload: b"p0".to_vec(), qos: 1, retain: false });
        assert!(msgs[5].retain);
        s.ack(&[ids[1], ids[3], 999_999, ids[1]]).unwrap();
        assert_eq!(s.count(), 4);
        assert_eq!(s.peek(2).unwrap().iter().map(|m| m.id).collect::<Vec<_>>(), [ids[0], ids[2]]);
        s.ack(&[]).unwrap();
    }

    #[test]
    fn ack_many_ids() {
        let mut s = StoreAndForward::open(tmp("many"), 10_000_000).unwrap();
        let ids: Vec<i64> = (0..1234).map(|_| s.put("t", b"x", 1, false).unwrap()).collect();
        s.ack(&ids[..ids.len() - 1]).unwrap();
        assert_eq!(s.peek(10).unwrap().iter().map(|m| m.id).collect::<Vec<_>>(), [ids[1233]]);
    }

    #[test]
    fn cap_drops_oldest() {
        let mut s = StoreAndForward::open(tmp("cap"), 1000).unwrap();
        let payload = vec![b'x'; 89];
        assert_eq!(message_size("op/s/d/data", &payload), 100);
        let ids: Vec<i64> = (0..15).map(|_| s.put("op/s/d/data", &payload, 1, false).unwrap()).collect();
        assert_eq!((s.count(), s.size_bytes()), (10, 1000));
        assert_eq!(s.peek(100).unwrap().iter().map(|m| m.id).collect::<Vec<_>>(), ids[5..]);
        s.put("op/s/d/data", &[b'y'; 289], 1, false).unwrap();
        assert_eq!((s.count(), s.size_bytes()), (8, 1000));
        assert_eq!(s.peek(1).unwrap()[0].id, ids[8]);
        let mut small = StoreAndForward::open(tmp("small"), 50).unwrap();
        small.put("t", &[b'a'; 10], 1, false).unwrap();
        small.put("t", &[b'b'; 100], 1, false).unwrap();
        assert_eq!((small.count(), small.size_bytes()), (0, 0));
    }

    #[test]
    fn reopen_continues_and_ids_never_go_back() {
        let path = tmp("reopen");
        let mut s = StoreAndForward::open(&path, 1_000_000).unwrap();
        let ids: Vec<i64> = (0..4).map(|i| s.put("t", i.to_string().as_bytes(), 1, i == 2).unwrap()).collect();
        s.ack(&[ids[0], ids[3]]).unwrap();
        s.close();
        s.close();
        assert!(matches!(s.peek(1), Err(SafError::Closed)));
        let mut s2 = StoreAndForward::open(&path, 1_000_000).unwrap();
        assert_eq!((s2.count(), s2.size_bytes()), (2, 4));
        let new = s2.put("t", b"4", 1, false).unwrap();
        assert!(new > ids[3]);
        let journal: String = s2.db().unwrap().query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(journal, "wal");
        let sync: i64 = s2.db().unwrap().query_row("PRAGMA synchronous", [], |r| r.get(0)).unwrap();
        assert_eq!(sync, 1);
        s2.close();
        let s3 = StoreAndForward::open(&path, 3).unwrap(); // smaller cap trims on open
        assert_eq!(s3.count(), 1);
    }

    #[test]
    fn saf_sync_full_makes_every_commit_durable_and_the_default_stays_normal() {
        let path = tmp("sync-full");
        let opts = SafOptions { full_sync: true, ..SafOptions::default() };
        let mut s = StoreAndForward::open_with(&path, 1_000_000, opts).unwrap();
        let sync: i64 = s.db().unwrap().query_row("PRAGMA synchronous", [], |r| r.get(0)).unwrap();
        assert_eq!(sync, 2, "FULL");
        s.close();
        let cfg: opencap_core::config::SafCfg = serde_json::from_str(r#"{"sync": "full"}"#).unwrap();
        assert!(SafOptions::from_cfg("mqtt", &cfg).full_sync);
        assert!(!SafOptions::from_cfg("mqtt", &opencap_core::config::SafCfg::default()).full_sync);
    }

    // ---- the pipelined drain's view of the queue

    fn ids(msgs: &[OutMsg]) -> Vec<i64> {
        msgs.iter().map(|m| m.id).collect()
    }

    #[test]
    fn peek_after_continues_after_the_last_id_whatever_is_deleted_around_it() {
        let mut s = StoreAndForward::open(tmp("after"), 10_000_000).unwrap();
        let id: Vec<i64> = (0..10).map(|i| s.put("t", format!("{i}").as_bytes(), 1, false).unwrap()).collect();
        assert_eq!(ids(&s.peek_after(0, 4).unwrap()), id[..4]);
        assert_eq!(ids(&s.peek_after(id[3], 4).unwrap()), id[4..8]);
        // deleting the front, or something already handed out, changes nothing about where it continues
        s.ack(&[id[0], id[1], id[5]]).unwrap();
        assert_eq!(ids(&s.peek_after(id[3], 3).unwrap()), [id[4], id[6], id[7]]);
        assert_eq!(ids(&s.peek_after(id[9], 3).unwrap()), Vec::<i64>::new());
        // a row put meanwhile follows
        let late = s.put("t", b"late", 1, false).unwrap();
        assert_eq!(ids(&s.peek_after(id[9], 3).unwrap()), [late]);
        // a purge does not take the place back: new rows have higher ids than the cursor
        s.purge(None, &mut |_| Ok(())).unwrap();
        let after_purge = s.put("t", b"new", 1, false).unwrap();
        assert!(after_purge > late);
        assert_eq!(ids(&s.peek_after(late, 3).unwrap()), [after_purge]);
        assert!(matches!(s.close(), ()));
        assert!(matches!(s.peek_after(0, 1), Err(SafError::Closed)));
    }

    #[test]
    fn peek_after_obeys_pause_like_peek_drain() {
        let mut s = StoreAndForward::open(tmp("after-pause"), 10_000_000).unwrap();
        let id: Vec<i64> = (0..3).map(|_| s.put("t", b"x", 1, false).unwrap()).collect();
        s.pause();
        assert!(s.peek_after(0, 3).unwrap().is_empty());
        assert!(s.peek_drain(3).unwrap().is_empty());
        s.resume();
        assert_eq!(ids(&s.peek_after(id[0], 3).unwrap()), id[1..]);
    }

    #[test]
    fn peek_after_serves_the_memory_queue_while_the_file_is_unavailable_and_holds_it_behind_unread_rows() {
        // the file cannot be opened and nothing is in it: the memory queue is the queue
        let (blocker, path) = blocked("after-degraded");
        let mut s = StoreAndForward::open_or_degraded(&path, 1_000_000, SafOptions { retry: Duration::MAX, ..quick() });
        let m: Vec<i64> = (0..5).map(|i| s.put("t", format!("m{i}").as_bytes(), 1, false).unwrap()).collect();
        assert_eq!(ids(&s.peek_after(0, 2).unwrap()), m[..2]);
        assert_eq!(ids(&s.peek_after(m[1], 10).unwrap()), m[2..]);
        assert_eq!(ids(&s.peek_after(m[4], 10).unwrap()), Vec::<i64>::new());
        // the drain handed out m0..m2 by their memory ids; the file comes back; it continues with m3
        s.ack(&[m[0]]).unwrap();
        std::fs::remove_file(&blocker).unwrap();
        s.opts.retry = Duration::ZERO;
        s.maintain();
        assert!(s.available());
        let rest = s.peek_after(m[2], 10).unwrap();
        assert_eq!(rest.iter().map(|x| x.payload.clone()).collect::<Vec<_>>(), [b"m3", b"m4"]);
        assert!(rest.iter().all(|x| x.id < MEMORY_ID_BASE), "they have file ids now");
        // and once the drain names the file id it got, nothing is translated
        assert_eq!(ids(&s.peek_after(rest[0].id, 10).unwrap()), [rest[1].id]);
        // m1 and m2 were in flight: their memory ids still delete their rows
        s.ack(&[m[1], m[2]]).unwrap();
        assert_eq!(s.peek(10).unwrap().iter().map(|x| x.payload.clone()).collect::<Vec<_>>(), [b"m3", b"m4"]);
    }

    #[test]
    fn peek_after_sends_it_all_when_nothing_that_moved_was_sent() {
        let (blocker, path) = blocked("after-none");
        let opts = SafOptions { retry: Duration::MAX, memory_max: 2, ..quick() };
        let mut s = StoreAndForward::open_or_degraded(&path, 1_000_000, opts);
        // three messages into a memory queue of two: the first (sent, in the drain's window) is dropped before the move
        let m: Vec<i64> = (0..3).map(|i| s.put("t", format!("m{i}").as_bytes(), 1, false).unwrap()).collect();
        std::fs::remove_file(&blocker).unwrap();
        s.opts.retry = Duration::ZERO;
        s.maintain();
        assert!(s.available());
        // the drain's place is m0, which is not among the rows that moved: everything that moved is still to send
        let rows = s.peek_after(m[0], 10).unwrap();
        assert_eq!(rows.iter().map(|x| x.payload.clone()).collect::<Vec<_>>(), [b"m1", b"m2"]);
    }

    #[test]
    fn peek_after_waits_behind_unread_rows_of_an_unreadable_file() {
        let path = tmp("after-held");
        let mut s = StoreAndForward::open_or_degraded(&path, 1_000_000, quick());
        s.put("t", b"in the file", 1, false).unwrap();
        // the file fails on a write: rows may be in it that cannot be read, so memory must not go ahead of them
        s.db().unwrap().execute_batch("PRAGMA max_page_count=1").unwrap();
        s.opts.retry = Duration::MAX;
        s.last_attempt = Some(Instant::now());
        let m = s.put("t", &vec![b'z'; 20_000], 1, false).unwrap();
        assert!(m >= MEMORY_ID_BASE && !s.available());
        assert!(s.peek_after(0, 10).unwrap().is_empty());
        assert!(s.peek_drain(10).unwrap().is_empty());
    }

    // ---- degraded mode (SAF-04)

    /// A path under a regular file: the directory cannot be created, whoever runs the test.
    fn blocked(name: &str) -> (PathBuf, PathBuf) {
        let base = tmp(name).parent().unwrap().to_path_buf();
        let blocker = base.join("data");
        std::fs::write(&blocker, b"a file where the directory should be").unwrap();
        (blocker.clone(), blocker.join("saf.sqlite"))
    }

    fn quick() -> SafOptions {
        SafOptions { agent: "t".into(), retry: Duration::ZERO, disk_check: Duration::ZERO, ..SafOptions::default() }
    }

    #[test]
    fn an_outbox_that_cannot_be_opened_queues_in_memory_and_recovers_in_order() {
        let (blocker, path) = blocked("degraded");
        let mut s = StoreAndForward::open_or_degraded(&path, 1_000_000, SafOptions { retry: Duration::MAX, ..quick() });
        assert!(!s.available());
        let st = s.status();
        assert_eq!((st.state(), st.problem_name(), st.available), ("degraded", Some("unavailable"), false));
        assert!(st.last_error.as_deref().is_some_and(|e| e.contains("cannot create")), "{st:?}");
        // nothing was ever in the file: the memory queue is the queue and can be forwarded
        let ids: Vec<i64> = (0..5).map(|i| s.put("t", format!("m{i}").as_bytes(), 1, false).unwrap()).collect();
        assert!(ids.iter().all(|i| *i >= MEMORY_ID_BASE));
        assert_eq!((s.count(), s.size_bytes()), (5, 15));
        let forward = s.peek_drain(3).unwrap();
        assert_eq!(forward.iter().map(|m| m.payload.clone()).collect::<Vec<_>>(), [b"m0", b"m1", b"m2"]);
        s.ack(&[forward[0].id]).unwrap(); // m0 is gone for good
                                          // the directory becomes creatable: the next try opens it
        std::fs::remove_file(&blocker).unwrap();
        s.opts.retry = Duration::ZERO;
        s.maintain();
        assert!(s.available(), "{:?}", s.status());
        assert_eq!(s.status().problem_name(), None);
        let rows = s.peek(10).unwrap();
        assert_eq!(rows.iter().map(|m| m.payload.clone()).collect::<Vec<_>>(), [b"m1", b"m2", b"m3", b"m4"]);
        // m1 and m2 were sent but not acknowledged before the file came back: their old ids still work
        s.ack(&[forward[1].id, forward[2].id]).unwrap();
        assert_eq!(s.peek(10).unwrap().iter().map(|m| m.payload.clone()).collect::<Vec<_>>(), [b"m3", b"m4"]);
        // and new messages queue behind
        s.put("t", b"m5", 1, false).unwrap();
        assert_eq!(s.peek(10).unwrap().last().unwrap().payload, b"m5");
    }

    #[test]
    fn the_memory_queue_is_bounded_and_drops_the_oldest() {
        let (_blocker, path) = blocked("membound");
        let mut s = StoreAndForward::open_or_degraded(
            &path,
            1_000_000,
            SafOptions { memory_max: 3, retry: Duration::MAX, ..quick() },
        );
        for i in 0..7 {
            s.put("t", format!("m{i}").as_bytes(), 1, false).unwrap();
        }
        assert_eq!(s.count(), 3);
        assert_eq!(s.peek(10).unwrap().iter().map(|m| m.payload.clone()).collect::<Vec<_>>(), [b"m4", b"m5", b"m6"]);
        let st = s.status();
        assert_eq!((st.dropped, st.dropped_memory, st.memory_messages), (4, 4, 3));
    }

    #[test]
    fn rows_that_may_be_in_an_unreadable_file_hold_the_drain() {
        let path = tmp("held");
        let mut s = StoreAndForward::open_or_degraded(&path, 1_000_000, quick());
        s.put("t", b"in-file-1", 1, false).unwrap();
        s.put("t", b"in-file-2", 1, false).unwrap();
        // the write fails (database full): the file has rows, so memory may not be sent ahead of them
        s.db().unwrap().execute_batch("PRAGMA max_page_count=1").unwrap();
        s.opts.retry = Duration::MAX;
        s.last_attempt = Some(Instant::now());
        let big = vec![b'z'; 20_000];
        s.put("t", &big, 1, false).unwrap(); // fails in the file, goes to memory
        assert!(!s.available());
        assert_eq!(s.status().problem.as_deref(), Some("write"));
        s.put("t", b"after", 1, false).unwrap();
        assert_eq!(s.count(), 4);
        assert!(s.peek_drain(10).unwrap().is_empty(), "nothing is sent ahead of the file's rows");
        // the file comes back (a fresh connection has no page limit): file rows first, then the memory queue
        s.opts.retry = Duration::ZERO;
        s.maintain();
        assert!(s.available());
        let order: Vec<Vec<u8>> = s.peek_drain(10).unwrap().into_iter().map(|m| m.payload).collect();
        assert_eq!(order.len(), 4);
        assert_eq!(&order[0], b"in-file-1");
        assert_eq!(&order[1], b"in-file-2");
        assert_eq!(order[2].len(), 20_000);
        assert_eq!(&order[3], b"after");
    }

    #[test]
    fn an_ack_that_cannot_be_written_is_applied_when_the_file_comes_back() {
        let path = tmp("ackfail");
        let mut s = StoreAndForward::open_or_degraded(&path, 1_000_000, quick());
        let ids: Vec<i64> = (0..3).map(|i| s.put("t", format!("{i}").as_bytes(), 1, false).unwrap()).collect();
        s.db().unwrap().execute_batch("PRAGMA query_only=ON").unwrap();
        s.opts.retry = Duration::MAX;
        s.last_attempt = Some(Instant::now());
        s.ack(&ids[..2]).unwrap(); // the delete fails: remembered
        assert!(!s.available());
        s.opts.retry = Duration::ZERO;
        s.maintain();
        assert!(s.available());
        assert_eq!(s.peek(10).unwrap().iter().map(|m| m.id).collect::<Vec<_>>(), [ids[2]]);
    }

    #[test]
    fn a_damaged_file_is_moved_aside_and_never_deleted() {
        let path = tmp("corrupt");
        std::fs::write(&path, vec![0x55u8; 4096]).unwrap();
        let mut s = StoreAndForward::open_or_degraded(&path, 1_000_000, quick());
        assert!(s.available(), "{:?}", s.status());
        s.put("t", b"fresh", 1, false).unwrap();
        let aside: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(aside.len(), 1);
        assert_eq!(std::fs::read(aside[0].path()).unwrap(), vec![0x55u8; 4096]);
    }

    // ---- the disk reserve (SAF-06)

    fn with_free(free: Arc<AtomicU64>, policy: DiskPolicy, min_free: i64) -> SafOptions {
        SafOptions {
            min_free_bytes: min_free,
            disk_policy: policy,
            free_space: Arc::new(move |_| Some(free.load(Ordering::SeqCst))),
            ..quick()
        }
    }

    #[test]
    fn below_the_reserve_the_queue_stops_growing_and_the_oldest_make_room() {
        let free = Arc::new(AtomicU64::new(10_000));
        let mut s = StoreAndForward::open_or_degraded(
            &tmp("reserve"),
            1_000_000,
            with_free(free.clone(), DiskPolicy::DropOldest, 1000),
        );
        let ids: Vec<i64> = (0..5).map(|_| s.put("t", &[b'x'; 99], 1, false).unwrap()).collect(); // 100 B each
        assert_eq!((s.count(), s.size_bytes(), s.status().disk_low), (5, 500, false));
        free.store(999, Ordering::SeqCst); // below the reserve
        let new = s.put("t", &[b'y'; 99], 1, false).unwrap();
        let st = s.status();
        assert!(st.disk_low);
        assert_eq!((st.messages, st.bytes, st.dropped_disk, st.dropped), (5, 500, 1, 1), "{st:?}");
        assert_eq!((st.state(), st.problem_name()), ("disk_low", Some("disk_low")));
        let kept: Vec<i64> = s.peek(10).unwrap().iter().map(|m| m.id).collect();
        assert_eq!(kept, [ids[1], ids[2], ids[3], ids[4], new]);
        // a message bigger than everything queued pushes all of it out, itself included
        s.put("t", &vec![b'z'; 5000], 1, false).unwrap();
        assert_eq!(s.count(), 0);
        // an empty queue refuses the new message
        s.put("t", b"q", 1, false).unwrap();
        assert_eq!((s.count(), s.status().dropped_disk), (0, 8));
        // space comes back: the queue grows again
        free.store(5000, Ordering::SeqCst);
        s.put("t", b"q", 1, false).unwrap();
        let st = s.status();
        assert_eq!((st.messages, st.disk_low), (1, false));
    }

    #[test]
    fn the_refuse_policy_keeps_the_queue_and_turns_new_messages_away() {
        let free = Arc::new(AtomicU64::new(100));
        let mut s = StoreAndForward::open_or_degraded(
            &tmp("refuse"),
            1_000_000,
            with_free(free.clone(), DiskPolicy::Refuse, 1000),
        );
        let id = s.put("t", b"a", 1, false).unwrap();
        assert_eq!(id, 0, "refused");
        free.store(5000, Ordering::SeqCst);
        let keep = s.put("t", b"keep", 1, false).unwrap();
        free.store(100, Ordering::SeqCst);
        for _ in 0..4 {
            assert_eq!(s.put("t", b"x", 1, false).unwrap(), 0);
        }
        let st = s.status();
        assert_eq!((st.messages, st.dropped_disk), (1, 5));
        assert_eq!(s.peek(5).unwrap()[0].id, keep);
        assert_eq!(st.disk_policy, "refuse");
    }

    #[test]
    fn the_free_space_is_looked_at_most_once_a_second_and_zero_switches_the_reserve_off() {
        let calls = Arc::new(AtomicU64::new(0));
        let c = calls.clone();
        let opts = SafOptions {
            min_free_bytes: 1000,
            disk_check: Duration::from_secs(3600),
            free_space: Arc::new(move |_| {
                c.fetch_add(1, Ordering::SeqCst);
                Some(1)
            }),
            ..quick()
        };
        let mut s = StoreAndForward::open_or_degraded(&tmp("checks"), 1_000_000, opts);
        for _ in 0..50 {
            s.put("t", b"x", 1, false).unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let off = SafOptions { min_free_bytes: 0, free_space: Arc::new(|_| Some(0)), ..quick() };
        let mut s = StoreAndForward::open_or_degraded(&tmp("off"), 1_000_000, off);
        s.put("t", b"x", 1, false).unwrap();
        assert_eq!((s.count(), s.status().disk_low), (1, false));
    }

    // ---- pause, purge, status (SAF-14, SAF-16)

    #[test]
    fn pause_holds_the_drain_and_keeps_queueing() {
        let mut s = StoreAndForward::open_or_degraded(&tmp("pause"), 1_000_000, quick());
        s.put("t", b"a", 1, false).unwrap();
        assert_eq!(s.peek_drain(5).unwrap().len(), 1);
        s.pause();
        s.pause();
        s.put("t", b"b", 1, false).unwrap();
        assert!(s.peek_drain(5).unwrap().is_empty());
        assert_eq!(s.peek(5).unwrap().len(), 2, "peek still shows the queue");
        assert_eq!(s.status().state(), "paused");
        s.resume();
        assert_eq!(s.peek_drain(5).unwrap().len(), 2);
    }

    #[test]
    fn purge_deletes_the_queue_only_when_the_count_is_the_one_the_caller_saw() {
        let mut s = StoreAndForward::open_or_degraded(&tmp("purge"), 1_000_000, quick());
        for _ in 0..4 {
            s.put("t", b"abc", 1, false).unwrap();
        }
        let mut seen = Vec::new();
        assert_eq!(
            s.purge(Some(3), &mut |n| {
                seen.push(n);
                Ok(())
            }),
            Err(PurgeError::Changed { current: 4 })
        );
        assert_eq!((s.count(), seen.len()), (4, 0));
        assert_eq!(
            s.purge(Some(4), &mut |_| Err("audit log full".into())),
            Err(PurgeError::Refused("audit log full".into()))
        );
        assert_eq!(s.count(), 4);
        assert_eq!(
            s.purge(Some(4), &mut |n| {
                seen.push(n);
                Ok(())
            }),
            Ok(4)
        );
        assert_eq!((s.count(), s.size_bytes(), seen), (0, 0, vec![4]));
        assert_eq!(s.status().purged, 4);
        // ids never go back after a purge
        let next = s.put("t", b"x", 1, false).unwrap();
        assert!(next > 4);
        assert_eq!(s.purge(None, &mut |_| Ok(())), Ok(1));
    }

    #[test]
    fn a_purge_of_an_unreachable_file_is_refused() {
        let (_b, path) = blocked("purge-down");
        let mut s = StoreAndForward::open_or_degraded(&path, 1_000_000, SafOptions { retry: Duration::MAX, ..quick() });
        s.put("t", b"x", 1, false).unwrap();
        assert!(matches!(s.purge(None, &mut |_| Ok(())), Err(PurgeError::Unavailable(_))));
        assert_eq!(s.count(), 1);
    }

    #[test]
    fn the_status_has_bytes_age_capacity_and_the_outage_covered() {
        let mut s = StoreAndForward::open_or_degraded(&tmp("status"), 10_000, quick());
        let empty = s.status();
        assert_eq!((empty.messages, empty.oldest_age_s, empty.outage_covered_s), (0, None, None));
        for _ in 0..10 {
            s.put("t", &[b'x'; 99], 1, false).unwrap(); // 100 B each
        }
        let st = s.status();
        assert_eq!((st.messages, st.bytes, st.max_bytes, st.capacity_bytes), (10, 1000, 10_000, 9000));
        assert!(st.oldest_age_s.is_some_and(|a| (0.0..5.0).contains(&a)));
        // 1000 B over the first second of the window: 9 s of room left
        let covered = st.outage_covered_s.expect("a rate");
        assert!((1.0..=100.0).contains(&covered), "{covered}");
        assert!(st.rate_bytes_s > 0.0 && st.rate_messages_s > 0.0);
        assert!(!st.full);
        assert_eq!(st.to_json()["state"], "ok");
    }

    #[test]
    fn the_rate_window_forgets_old_seconds() {
        let mut r = Rate::default();
        r.record(1000, 100);
        r.record(1000, 100);
        r.record(1001, 100);
        let (m, b) = r.per_second(1001);
        assert!((m - 1.5).abs() < 1e-9 && (b - 150.0).abs() < 1e-9, "{m} {b}");
        let (m, _) = r.per_second(1000 + RATE_WINDOW_S + 5);
        assert_eq!(m, 0.0);
    }

    #[test]
    fn a_restart_with_a_full_outbox_keeps_every_row_and_trims_to_a_lower_cap() {
        let path = tmp("fullrestart");
        let mut s = StoreAndForward::open_or_degraded(&path, 10_000, quick());
        for i in 0..100 {
            s.put("t", format!("{i:0>99}").as_bytes(), 1, false).unwrap();
        }
        assert_eq!((s.count(), s.size_bytes()), (100, 10_000));
        assert!(s.status().full);
        s.close();
        let mut again = StoreAndForward::open_or_degraded(&path, 10_000, quick());
        assert_eq!((again.count(), again.size_bytes()), (100, 10_000));
        assert!(again.status().full);
        assert_eq!(again.peek(1).unwrap()[0].payload, format!("{:0>99}", 0).into_bytes());
        again.close();
        let lower = StoreAndForward::open_or_degraded(&path, 2_000, quick());
        assert_eq!(lower.count(), 20);
    }

    // ---- moving an old file (SAF-19)

    #[test]
    fn an_old_outbox_is_moved_to_its_new_place_with_every_row() {
        let old = tmp("adopt-old");
        let new = old.parent().unwrap().join("outbox").join("sparkplug.sqlite");
        let mut s = StoreAndForward::open_or_degraded(&old, 1_000_000, quick());
        for i in 0..5 {
            s.put("t", format!("{i}").as_bytes(), 1, false).unwrap();
        }
        s.close();
        assert_eq!(adopt_legacy(&old, &new), Adoption::Moved);
        assert!(!old.exists() && new.exists());
        let moved = StoreAndForward::open_or_degraded(&new, 1_000_000, quick());
        assert_eq!(
            moved.peek(10).unwrap().iter().map(|m| m.payload.clone()).collect::<Vec<_>>(),
            [b"0", b"1", b"2", b"3", b"4"]
        );
        // nothing to move, and both present: the old one is left alone
        assert_eq!(adopt_legacy(&old, &new), Adoption::Nothing);
        std::fs::write(&old, b"old again").unwrap();
        assert_eq!(adopt_legacy(&old, &new), Adoption::BothExist);
        assert_eq!(std::fs::read(&old).unwrap(), b"old again");
    }

    #[test]
    fn the_side_files_of_a_crashed_writer_move_with_the_file() {
        let old = tmp("adopt-side");
        let new = old.parent().unwrap().join("new.sqlite");
        for (suffix, body) in [("", "db"), ("-wal", "wal"), ("-shm", "shm")] {
            std::fs::write(old.with_file_name(format!("saf.sqlite{suffix}")), body).unwrap();
        }
        assert_eq!(adopt_legacy(&old, &new), Adoption::Moved);
        for (suffix, body) in [("", "db"), ("-wal", "wal"), ("-shm", "shm")] {
            assert_eq!(std::fs::read_to_string(new.with_file_name(format!("new.sqlite{suffix}"))).unwrap(), body);
            assert!(!old.with_file_name(format!("saf.sqlite{suffix}")).exists());
        }
    }
}
