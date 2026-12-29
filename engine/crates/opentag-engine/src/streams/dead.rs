//! Dead letters of the output streams (RFC 0006 §7): a message the sink can never send (an invalid topic, a packet
//! over the link's limit) is not retried and does not block its stream. It is kept here, counted, and visible in the
//! API, so an operator can see what was refused and why. One SQLite file for the node, a bounded number of rows per
//! stream (`delivery.dead_max`, oldest first out). If the file cannot be opened the letters are kept in memory.

use std::path::Path;
use std::sync::Mutex;

use opentag_core::time::{Digits, Timestamp};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use opentag_core::sync::lock;

/// How much of a payload the API shows.
const PREVIEW_BYTES: usize = 200;

/// One message the sink could never send.
pub struct Letter<'a> {
    pub stream: &'a str,
    pub at: Timestamp,
    pub topic: &'a str,
    pub payload: &'a [u8],
    pub qos: i64,
    pub retain: bool,
    pub reason: &'a str,
}

pub struct DeadLetters {
    db: Mutex<Connection>,
    /// Where the letters are kept (`None`: in memory only, after the file could not be opened).
    pub path: Option<String>,
}

impl DeadLetters {
    /// Open (or create) `dir/dead.sqlite`; fall back to memory with the reason in the log.
    pub fn open(dir: &Path) -> DeadLetters {
        let path = dir.join("dead.sqlite");
        let opened = std::fs::create_dir_all(dir)
            .map_err(|e| e.to_string())
            .and_then(|()| Connection::open(&path).map_err(|e| e.to_string()).and_then(|c| Self::init(&c).map(|()| c)));
        match opened {
            Ok(c) => DeadLetters { db: Mutex::new(c), path: Some(path.to_string_lossy().into_owned()) },
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "stream.dead_letters_in_memory");
                DeadLetters::in_memory()
            }
        }
    }

    pub fn in_memory() -> DeadLetters {
        let c = Connection::open_in_memory().expect("an in-memory SQLite database");
        Self::init(&c).expect("the dead-letter table");
        DeadLetters { db: Mutex::new(c), path: None }
    }

    fn init(c: &Connection) -> Result<(), String> {
        c.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS dead(
                 id INTEGER PRIMARY KEY AUTOINCREMENT, stream TEXT NOT NULL, at TEXT NOT NULL, topic TEXT NOT NULL,
                 qos INTEGER NOT NULL, retain INTEGER NOT NULL, reason TEXT NOT NULL, bytes INTEGER NOT NULL,
                 payload BLOB NOT NULL);
             CREATE INDEX IF NOT EXISTS dead_stream ON dead(stream, id);",
        )
        .map_err(|e| e.to_string())
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        lock(&self.db)
    }

    /// Keep one dead letter, then trim its stream to the newest `keep` rows. `keep` 0 keeps none.
    pub fn add(&self, letter: &Letter<'_>, keep: i64) {
        let c = self.conn();
        if keep > 0 {
            let at = letter.at.rfc3339(Digits::Millis);
            if let Err(e) = c.execute(
                "INSERT INTO dead(stream, at, topic, qos, retain, reason, bytes, payload) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    letter.stream,
                    at,
                    letter.topic,
                    letter.qos,
                    letter.retain,
                    letter.reason,
                    letter.payload.len() as i64,
                    letter.payload
                ],
            ) {
                tracing::warn!(stream = letter.stream, error = %e, "stream.dead_letter_not_kept");
                return;
            }
        }
        let _ = c.execute(
            "DELETE FROM dead WHERE stream = ?1 AND id NOT IN (SELECT id FROM dead WHERE stream = ?1 ORDER BY id DESC LIMIT ?2)",
            params![letter.stream, keep.max(0)],
        );
    }

    /// Rows kept for `stream`.
    pub fn count(&self, stream: &str) -> u64 {
        self.conn()
            .query_row("SELECT COUNT(*) FROM dead WHERE stream = ?1", params![stream], |r| r.get::<_, i64>(0))
            .map(|n| n.max(0) as u64)
            .unwrap_or(0)
    }

    /// The newest `limit` rows of `stream`, newest first, payloads cut to a preview.
    pub fn list(&self, stream: &str, limit: usize) -> Vec<Value> {
        let c = self.conn();
        let Ok(mut st) = c.prepare(
            "SELECT id, at, topic, qos, retain, reason, bytes, substr(payload, 1, ?3) FROM dead
             WHERE stream = ?1 ORDER BY id DESC LIMIT ?2",
        ) else {
            return Vec::new();
        };
        let rows = st.query_map(params![stream, limit as i64, PREVIEW_BYTES as i64], |r| {
            let (bytes, cut): (i64, Vec<u8>) = (r.get(6)?, r.get(7)?);
            Ok(json!({"id": r.get::<_, i64>(0)?, "at": r.get::<_, String>(1)?, "topic": r.get::<_, String>(2)?,
                      "qos": r.get::<_, i64>(3)?, "retain": r.get::<_, bool>(4)?, "reason": r.get::<_, String>(5)?,
                      "bytes": bytes, "payload": String::from_utf8_lossy(&cut),
                      "truncated": bytes > PREVIEW_BYTES as i64}))
        });
        rows.map(|it| it.flatten().collect()).unwrap_or_default()
    }

    /// Delete the dead letters of `stream`; the number deleted.
    pub fn clear(&self, stream: &str) -> u64 {
        self.conn().execute("DELETE FROM dead WHERE stream = ?1", params![stream]).map(|n| n as u64).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_newest_rows_per_stream_and_clears_one_stream() {
        let d = DeadLetters::in_memory();
        let now = Timestamp::now();
        for i in 0..5 {
            d.add(
                &Letter {
                    stream: "a",
                    at: now,
                    topic: "t/a",
                    payload: format!("payload {i}").as_bytes(),
                    qos: 1,
                    retain: false,
                    reason: "bad topic",
                },
                3,
            );
        }
        d.add(
            &Letter { stream: "b", at: now, topic: "t/b", payload: b"x", qos: 0, retain: true, reason: "too large" },
            3,
        );
        assert_eq!((d.count("a"), d.count("b")), (3, 1));
        let rows = d.list("a", 10);
        assert_eq!(rows[0]["payload"], "payload 4");
        assert_eq!(rows[2]["payload"], "payload 2");
        assert_eq!(rows[0]["reason"], "bad topic");
        assert_eq!(d.clear("a"), 3);
        assert_eq!((d.count("a"), d.count("b")), (0, 1));
    }

    #[test]
    fn a_keep_of_zero_counts_nothing_and_keeps_nothing() {
        let d = DeadLetters::in_memory();
        d.add(
            &Letter {
                stream: "a",
                at: Timestamp::now(),
                topic: "t",
                payload: b"x",
                qos: 1,
                retain: false,
                reason: "r",
            },
            0,
        );
        assert_eq!(d.count("a"), 0);
    }

    #[test]
    fn a_long_payload_is_cut_in_the_list() {
        let d = DeadLetters::in_memory();
        d.add(
            &Letter {
                stream: "a",
                at: Timestamp::now(),
                topic: "t",
                payload: &[b'x'; 1000],
                qos: 1,
                retain: false,
                reason: "r",
            },
            5,
        );
        let row = &d.list("a", 1)[0];
        assert_eq!((row["bytes"].clone(), row["truncated"].clone()), (json!(1000), json!(true)));
        assert_eq!(row["payload"].as_str().unwrap().len(), PREVIEW_BYTES);
    }
}
