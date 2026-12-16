//! One destination at work: its store-and-forward outbox (the SQLite outbox of the MQTT link, one file per
//! destination), the loop that drains it strictly in order into the sink, and its numbers.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value as Json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use opencap_core::value::iso_utc;
use opencap_north::plugin::Outbox;
use opencap_north::saf::{OutMsg, SafOptions, StoreAndForward};

use crate::record::Record;
use crate::sink::{Entry, PruneStats, Sink, SinkError};

/// Records taken from the outbox in one go, and the rows after which a transaction is closed.
const BATCH: usize = 100;
const BATCH_ROWS: usize = 5000;
const IDLE: Duration = Duration::from_secs(30);
const RECHECK: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    pub first: Duration,
    pub most: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self { first: Duration::from_secs(1), most: Duration::from_secs(30) }
    }
}

#[derive(Debug, Default, Clone)]
struct Health {
    /// `None` until the first attempt.
    connected: Option<bool>,
    last_error: Option<(String, String)>,
    last_write: Option<String>,
}

pub struct Destination {
    pub name: String,
    pub kind: &'static str,
    pub target: String,
    outbox: Outbox,
    path: PathBuf,
    /// Names this outbox to the destination (its row ids mean nothing without it): read from the file once it can be
    /// opened.
    writer: Mutex<Option<String>>,
    rejected_file: PathBuf,
    wake: Notify,
    health: Mutex<Health>,
    written_records: AtomicU64,
    written_rows: AtomicU64,
    rejected: AtomicU64,
    /// What the retention passes of this destination did, and what the clock guard refused (written by the sink).
    prune: Arc<PruneStats>,
    /// How long the writer waits with nothing to write before it does its housekeeping (`IDLE`; tests shorten it).
    idle_ms: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The random name kept inside the outbox file itself: a new file gets a new name.
fn writer_id(path: &Path) -> Result<String, rusqlite::Error> {
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS logger_writer (id TEXT NOT NULL)")?;
    if let Some(id) = db.query_row("SELECT id FROM logger_writer LIMIT 1", [], |r| r.get(0)).optional()? {
        return Ok(id);
    }
    let id = format!("{:032x}", rand::random::<u128>());
    db.execute("INSERT INTO logger_writer (id) VALUES (?)", [&id])?;
    Ok(id)
}

impl Destination {
    /// Open (or create) `<dir>/<name>.sqlite`. An outbox that cannot be opened does not fail the destination: it runs
    /// degraded (`saf.open_failed`, SAF-04) and writes nothing until the file can be used.
    pub fn open(
        name: &str,
        kind: &'static str,
        target: String,
        dir: &Path,
        max_bytes: i64,
        opts: SafOptions,
    ) -> Arc<Destination> {
        let path = dir.join(format!("{name}.sqlite"));
        let outbox = StoreAndForward::open_or_degraded(&path, max_bytes, opts);
        let writer = if outbox.available() { writer_id(&path).ok() } else { None };
        Arc::new(Destination {
            name: name.into(),
            kind,
            target,
            outbox: Arc::new(Mutex::new(outbox)),
            path,
            writer: Mutex::new(writer),
            rejected_file: dir.join(format!("{name}.rejected.jsonl")),
            wake: Notify::new(),
            health: Mutex::new(Health::default()),
            written_records: AtomicU64::new(0),
            written_rows: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            prune: Arc::new(PruneStats::default()),
            idle_ms: AtomicU64::new(IDLE.as_millis() as u64),
        })
    }

    /// Housekeeping (pruning, the age of a CSV file) runs this often while nothing is written (default 30 s).
    pub fn set_idle_every(&self, every: Duration) {
        self.idle_ms.store(u64::try_from(every.as_millis()).unwrap_or(u64::MAX).max(1), Ordering::Relaxed);
    }

    fn idle_every(&self) -> Duration {
        Duration::from_millis(self.idle_ms.load(Ordering::Relaxed))
    }

    /// The retention numbers the sink of this destination writes and the status shows.
    pub fn prune_stats(&self) -> Arc<PruneStats> {
        self.prune.clone()
    }

    /// The outbox, for the node's controls and status.
    pub fn outbox(&self) -> Outbox {
        self.outbox.clone()
    }

    /// The writer's name, once the outbox file can be read (`None`: it cannot yet).
    fn writer(&self) -> Option<String> {
        let mut w = lock(&self.writer);
        if w.is_none() && lock(&self.outbox).available() {
            match writer_id(&self.path) {
                Ok(id) => *w = Some(id),
                Err(e) => error!(destination = %self.name, error = %e, "logger.outbox_failed"),
            }
        }
        w.clone()
    }

    /// Queue one firing. `false`: it could not be stored.
    pub fn put(&self, record: &Record) -> bool {
        let stored = lock(&self.outbox).put(&record.group, &record.encode(), 0, false);
        match stored {
            // id 0: the disk reserve turned the firing away (counted by the outbox, `saf.disk_low`)
            Ok(0) => false,
            Ok(_) => {
                self.wake.notify_one();
                true
            }
            Err(e) => {
                error!(destination = %self.name, group = %record.group, error = %e, "logger.outbox_failed");
                false
            }
        }
    }

    /// Records waiting.
    pub fn queued(&self) -> i64 {
        lock(&self.outbox).count()
    }

    pub fn connected(&self) -> Option<bool> {
        lock(&self.health).connected
    }

    pub fn rejected_total(&self) -> u64 {
        self.rejected.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> Json {
        let ob = lock(&self.outbox).status();
        let (queued, bytes, age, dropped, max_bytes) =
            (ob.messages as i64, ob.bytes, ob.oldest_age_s, ob.dropped, ob.max_bytes);
        let h = lock(&self.health).clone();
        json!({
            "name": self.name,
            "type": self.kind,
            "target": self.target,
            "connected": h.connected,
            "queued": queued,
            "queued_bytes": bytes,
            "max_bytes": max_bytes,
            "oldest_age_s": age,
            "written_firings": self.written_records.load(Ordering::Relaxed),
            "written_rows": self.written_rows.load(Ordering::Relaxed),
            "rejected": self.rejected_total(),
            "dropped": dropped,
            "outbox": ob.to_json(),
            "last_write": h.last_write,
            "last_error": h.last_error.map(|(time, message)| json!({"time": time, "message": message})),
            "retention": self.prune.to_json(),
        })
    }

    /// The oldest firings still waiting, oldest first (`GET /api/v1/logger/backlog`): `{id, group, table, rows, time}`
    /// each, and the most recent firings the database refused (read from the rejected file, newest last).
    pub fn backlog(&self, limit: usize) -> Json {
        let waiting = match lock(&self.outbox).peek(limit) {
            Ok(m) => m,
            Err(e) => {
                error!(destination = %self.name, error = %e, "logger.outbox_failed");
                Vec::new()
            }
        };
        let items: Vec<Json> = waiting
            .iter()
            .map(|m| match Record::decode(&m.payload) {
                Ok(r) => json!({"id": m.id, "group": r.group, "table": r.table, "rows": r.rows.len(),
                                "time": r.rows.first().and_then(|row| row.first().cloned().flatten())}),
                Err(e) => json!({"id": m.id, "group": null, "table": null, "rows": 0, "time": null,
                                 "error": format!("unreadable record: {e}")}),
            })
            .collect();
        json!({"destination": self.name, "status": self.status(), "items": items,
               "rejected_recent": self.rejected_recent(limit.min(50))})
    }

    /// The last `n` lines of the rejected file, as `{time, outbox_id, error, group, table}`.
    fn rejected_recent(&self, n: usize) -> Vec<Json> {
        use std::io::{Read, Seek, SeekFrom};
        const TAIL: u64 = 256 * 1024;
        let Ok(mut f) = std::fs::File::open(&self.rejected_file) else { return Vec::new() };
        let len = f.metadata().map_or(0, |m| m.len());
        let start = len.saturating_sub(TAIL);
        let mut text = String::new();
        if f.seek(SeekFrom::Start(start)).is_err() || f.take(TAIL).read_to_string(&mut text).is_err() {
            return Vec::new();
        }
        let mut lines = text.lines();
        if start > 0 {
            lines.next(); // the first line of the tail is cut
        }
        let all: Vec<Json> = lines
            .filter_map(|l| serde_json::from_str::<Json>(l).ok())
            .map(|v| {
                json!({"time": v["time"], "outbox_id": v["outbox_id"], "error": v["error"],
                       "group": v["record"]["group"], "table": v["record"]["table"]})
            })
            .collect();
        all[all.len().saturating_sub(n)..].to_vec()
    }

    fn peek(&self) -> Vec<OutMsg> {
        let mut ob = lock(&self.outbox);
        // a file that cannot be read has no writer name: nothing is written from memory ahead of it
        if !ob.available() {
            ob.maintain();
            return Vec::new();
        }
        match ob.peek_drain(BATCH) {
            Ok(m) => m,
            Err(e) => {
                error!(destination = %self.name, error = %e, "logger.outbox_failed");
                Vec::new()
            }
        }
    }

    fn remove(&self, ids: &[i64]) {
        if let Err(e) = lock(&self.outbox).ack(ids) {
            // they are written again later; the destination skips them by their ids
            error!(destination = %self.name, error = %e, "logger.outbox_failed");
        }
    }

    /// A record that can never be written: kept in a file beside the outbox, and counted.
    fn reject(&self, id: i64, why: &str, payload: &[u8]) {
        let record: Json = serde_json::from_slice(payload)
            .unwrap_or_else(|_| Json::String(String::from_utf8_lossy(payload).into_owned()));
        let line = json!({"time": iso_utc(Utc::now()), "outbox_id": id, "error": why, "record": record});
        let kept = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.rejected_file)
            .and_then(|mut f| std::io::Write::write_all(&mut f, format!("{line}\n").as_bytes()));
        if let Err(e) = &kept {
            error!(destination = %self.name, error = %e, "logger.reject_file_failed");
        }
        self.rejected.fetch_add(1, Ordering::Relaxed);
        warn!(destination = %self.name, error = why, file = %self.rejected_file.display(), "logger.rows_rejected");
    }

    fn succeeded(&self, entries: &[Entry]) {
        let rows: usize = entries.iter().map(|e| e.record.rows.len()).sum();
        self.written_records.fetch_add(entries.len() as u64, Ordering::Relaxed);
        self.written_rows.fetch_add(rows as u64, Ordering::Relaxed);
        let mut h = lock(&self.health);
        if h.connected != Some(true) {
            info!(destination = %self.name, queued = lock(&self.outbox).count(), "logger.connected");
        }
        h.connected = Some(true);
        h.last_write = Some(iso_utc(Utc::now()));
    }

    fn failed(&self, message: &str) {
        let mut h = lock(&self.health);
        // one line per outage
        if h.connected != Some(false) {
            warn!(destination = %self.name, error = message, "logger.disconnected");
        }
        h.connected = Some(false);
        h.last_error = Some((iso_utc(Utc::now()), message.to_string()));
    }

    /// The oldest records, up to a transaction's worth; those that cannot be read are put aside.
    fn next_batch(&self) -> Vec<(Entry, Vec<u8>)> {
        let mut out = Vec::new();
        let mut rows = 0;
        for m in self.peek() {
            match Record::decode(&m.payload) {
                Ok(record) => {
                    rows += record.rows.len();
                    out.push((Entry { id: m.id, record }, m.payload));
                    if rows >= BATCH_ROWS {
                        break;
                    }
                }
                Err(e) => {
                    // only once everything before it is written, so that the order of the removals is the outbox's
                    if out.is_empty() {
                        self.reject(m.id, &format!("unreadable record: {e}"), &m.payload);
                        self.remove(&[m.id]);
                    } else {
                        break;
                    }
                }
            }
        }
        out
    }

    /// Write one batch. `Err`: the destination is unavailable.
    async fn drain_once(&self, sink: &mut dyn Sink, batch: Vec<(Entry, Vec<u8>)>) -> Result<(), String> {
        let entries: Vec<Entry> = batch.iter().map(|(e, _)| e.clone()).collect();
        let Some(writer) = self.writer() else { return Err("the outbox file cannot be read yet".into()) };
        match sink.write(&writer, &entries).await {
            Ok(()) => {
                self.remove(&entries.iter().map(|e| e.id).collect::<Vec<_>>());
                self.succeeded(&entries);
                Ok(())
            }
            Err(SinkError::Unavailable(m)) => Err(m),
            Err(SinkError::Rejected(_)) => {
                // one at a time, to find the ones it refuses
                for (entry, payload) in batch {
                    let one = std::slice::from_ref(&entry);
                    match sink.write(&writer, one).await {
                        Ok(()) => self.succeeded(one),
                        Err(SinkError::Rejected(m)) => self.reject(entry.id, &m, &payload),
                        Err(SinkError::Unavailable(m)) => return Err(m),
                    }
                    self.remove(&[entry.id]);
                }
                Ok(())
            }
        }
    }

    /// Drain until `stop`. A write in progress is finished first.
    pub async fn run(self: Arc<Self>, mut sink: Box<dyn Sink>, backoff: Backoff, stop: CancellationToken) {
        let mut wait = backoff.first;
        let mut last_idle = std::time::Instant::now();
        while !stop.is_cancelled() {
            let batch = self.next_batch();
            if batch.is_empty() {
                // a paused or unavailable outbox has nothing to wake this loop: look again every second
                let idle = self.idle_every();
                let (nap, quiet) = if lock(&self.outbox).needs_attention() { (RECHECK, true) } else { (idle, false) };
                // a destination that gets a row every second never sleeps the whole nap: housekeeping (pruning, the
                // age of a file) is also due by the clock
                if !quiet && last_idle.elapsed() >= idle {
                    last_idle = std::time::Instant::now();
                    if let Err(e) = sink.idle().await {
                        self.failed(&e.to_string());
                    }
                }
                tokio::select! {
                    () = stop.cancelled() => break,
                    () = self.wake.notified() => {}
                    () = tokio::time::sleep(nap) => {
                        if quiet {
                            continue;
                        }
                        last_idle = std::time::Instant::now();
                        if let Err(e) = sink.idle().await {
                            self.failed(&e.to_string());
                        }
                    }
                }
                continue;
            }
            match self.drain_once(sink.as_mut(), batch).await {
                Ok(()) => wait = backoff.first,
                Err(message) => {
                    self.failed(&message);
                    tokio::select! {
                        () = stop.cancelled() => break,
                        () = tokio::time::sleep(wait) => {}
                    }
                    wait = (wait * 2).min(backoff.most);
                }
            }
        }
    }
}
