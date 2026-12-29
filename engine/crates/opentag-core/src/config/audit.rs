//! The audit log (G7, RFC 0002 §11): one JSON line per entry, append-only, fsynced. Configuration changes and PLC
//! writes share the file. Shape of a line: `ts`, `who`, `role`, `via`, `action`, `target`, then optionally `revision`,
//! `files`, `changes`, `detail`. A configuration change that is refused is not logged (nothing changed). A write request
//! that reaches the write pipeline is logged, accepted or refused; one that the API turns away before that (an account
//! without the role, a malformed request) is not.
//!
//! **Hash chain.** Every line also carries `seq` (1, 2, 3, ...) and `prev`: the SHA-256, in hex, of the
//! previous line's bytes (without the newline); the first line of a log has the all-zero `prev`. A line
//! that was edited, removed or inserted breaks the chain at the next line, and [`AuditLog::verify`]
//! finds it. Lines written before the chain existed have neither field; the first chained line's
//! `prev` is the hash of the last of them. The chain cannot show that the *last* line was removed or
//! altered (nothing follows it): [`AuditLog::head`] gives `(seq, hash)` to keep elsewhere.
//!
//! **Whole lines only.** A full disk or a loss of power can leave the beginning of a line. It belongs to an entry that was never
//! reported as written, and the next line would run on from it: it is cut off at once, or else before the next entry.
//!
//! **Rotation without loss.** At [`MAX_BYTES`] the file is renamed to `<name>.<UTC time>` and a new one
//! starts; an existing file is never overwritten. A rotated file is deleted only by [`AuditLog::prune`],
//! and only when its newest line is older than `retention_days` (default [`DEFAULT_RETENTION_DAYS`]).
//! Reads cover the current file and every rotated one, newest first. (RFC 0002 §11 also wants the
//! rotated files compressed; that needs a compression crate and its licence review, not done here.)

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::sync::lock;
use crate::text::hex;
use crate::time::{days, Digits, Timestamp};
use serde_json::{json, Map, Value};
use tracing::warn;

pub const MAX_BYTES: u64 = 16 * 1024 * 1024;
/// RFC 0002 §11: at least one year.
pub const DEFAULT_RETENTION_DAYS: u64 = 365;
/// `prev` of the first line of a log.
pub const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Who made a change: the name and role of the account, and `via` (`api`, `ui`, or `cli` for the command line).
#[derive(Debug, Clone)]
pub struct Actor {
    pub who: String,
    pub role: String,
    pub via: String,
}

/// The facts of one change beyond who and when.
#[derive(Debug, Clone, Default)]
pub struct Change {
    pub action: String,
    pub target: String,
    pub revision: Option<String>,
    pub files: Option<Vec<String>>,
    pub changes: Option<Vec<Value>>,
    pub detail: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct AuditFilter {
    /// A prefix: `device` matches `device.update`.
    pub action: Option<String>,
    pub who: Option<String>,
    /// A substring of the target.
    pub target: Option<String>,
    /// Prefixes of the actions that whoever asks may not see. They are left out before the entries are counted.
    pub hidden: &'static [&'static str],
}

impl AuditFilter {
    fn matches(&self, entry: &Value) -> bool {
        let of = |key: &str| entry.get(key).and_then(Value::as_str).unwrap_or("");
        self.action.as_deref().is_none_or(|prefix| of("action").starts_with(prefix))
            && self.who.as_deref().is_none_or(|who| of("who") == who)
            && self.target.as_deref().is_none_or(|part| of("target").contains(part))
            && !self.hidden.iter().any(|prefix| of("action").starts_with(prefix))
    }
}

/// Where [`AuditLog::verify`] found the chain broken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Break {
    pub file: String,
    /// 1-based line number in that file.
    pub line: usize,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VerifyReport {
    pub files: usize,
    pub lines: usize,
    /// Lines that carry `seq` and `prev`.
    pub chained: usize,
    pub broken: Option<Break>,
}

impl VerifyReport {
    pub fn ok(&self) -> bool {
        self.broken.is_none()
    }
}

/// The last line written: its `seq` (0 for a line without one) and the hash of its bytes.
#[derive(Debug, Clone)]
struct Head {
    seq: u64,
    hash: String,
}

struct State {
    head: Option<Option<Head>>, // None: not read yet; Some(None): the log is empty
    end: End,
}

/// How the current file ends.
#[derive(Clone, Copy)]
enum End {
    /// Nobody has looked yet.
    Unknown,
    WholeLine,
    /// Behind this length is what is left of an entry that failed.
    Rest(u64),
}

pub struct AuditLog {
    path: Option<PathBuf>,
    max_bytes: u64,
    retention_days: u64,
    /// Puts a line into the file. A test has one that a full disk stops.
    write: fn(&mut File, &[u8]) -> io::Result<()>,
    state: Mutex<State>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

impl AuditLog {
    /// `None`: nothing is kept (entries are still built and returned).
    pub fn new(path: Option<PathBuf>) -> Self {
        Self::with_limits(path, MAX_BYTES, DEFAULT_RETENTION_DAYS)
    }

    /// `max_bytes` is when the file rotates; `retention_days` is how long a rotated file is kept.
    pub fn with_limits(path: Option<PathBuf>, max_bytes: u64, retention_days: u64) -> Self {
        let state = Mutex::new(State { head: None, end: End::Unknown });
        Self { path, max_bytes, retention_days, write: |file, line| file.write_all(line), state }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Rotated files, oldest first (a pre-chain `<name>.1` first, then by time).
    fn rotated_files(&self) -> Vec<PathBuf> {
        let Some(path) = &self.path else { return Vec::new() };
        let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
            return Vec::new();
        };
        let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
        let prefix = format!("{name}.");
        let mut found: Vec<(bool, String, PathBuf)> = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let file = e.file_name().to_string_lossy().into_owned();
                let suffix = file.strip_prefix(&prefix)?.to_string();
                (!suffix.is_empty()).then(|| (suffix != "1", suffix, e.path()))
            })
            .collect();
        found.sort();
        found.into_iter().map(|(_, _, p)| p).collect()
    }

    /// Every file, oldest first, the current one last.
    fn all_files(&self) -> Vec<PathBuf> {
        let mut files = self.rotated_files();
        if let Some(p) = &self.path {
            files.push(p.clone());
        }
        files
    }

    fn head_from_disk(&self) -> Option<Head> {
        for file in self.all_files().into_iter().rev() {
            if let Some(line) = lines_reversed(&file).into_iter().next() {
                let seq = serde_json::from_str::<Value>(&line)
                    .ok()
                    .and_then(|v| v.get("seq").and_then(Value::as_u64))
                    .unwrap_or(0);
                return Some(Head { seq, hash: sha256_hex(line.as_bytes()) });
            }
        }
        None
    }

    /// `(seq, hash of the last line)`: keep it elsewhere to detect a removed last line. `None`: empty log.
    pub fn head(&self) -> Option<(u64, String)> {
        self.path.as_ref()?;
        let mut st = lock(&self.state);
        let head = st.head.get_or_insert_with(|| self.head_from_disk());
        head.as_ref().map(|h| (h.seq, h.hash.clone()))
    }

    /// Can a line be appended? This opens the file and writes nothing, so only [`Self::record`] finds out that the disk is full.
    pub fn check(&self) -> io::Result<()> {
        let Some(path) = &self.path else { return Ok(()) };
        // not while the file is moved aside
        let _st = lock(&self.state);
        open(path).map(drop)
    }

    /// Append one line and return it. An error means the line is not on disk: the caller must
    /// not report the change as done.
    pub fn record(&self, actor: &Actor, c: &Change) -> io::Result<Value> {
        let mut e = Map::new();
        e.insert("ts".into(), Timestamp::now().rfc3339(Digits::Millis).into());
        e.insert("who".into(), actor.who.clone().into());
        e.insert("role".into(), actor.role.clone().into());
        e.insert("via".into(), actor.via.clone().into());
        e.insert("action".into(), c.action.clone().into());
        e.insert("target".into(), c.target.clone().into());
        if let Some(r) = &c.revision {
            e.insert("revision".into(), r.clone().into());
        }
        if let Some(f) = &c.files {
            e.insert("files".into(), json!(f));
        }
        if let Some(ch) = &c.changes {
            e.insert("changes".into(), json!(ch));
        }
        if let Some(d) = &c.detail {
            e.insert("detail".into(), d.clone());
        }
        let Some(path) = &self.path else { return Ok(Value::Object(e)) };
        let mut st = lock(&self.state);
        match st.end {
            End::WholeLine => {}
            End::Unknown => cut_what_is_unfinished(path)?,
            End::Rest(length) => cut(path, length)?,
        }
        st.end = End::WholeLine;
        let head = st.head.get_or_insert_with(|| self.head_from_disk()).clone();
        let (seq, prev) = match &head {
            Some(h) => (h.seq + 1, h.hash.clone()),
            None => (1, GENESIS.to_string()),
        };
        e.insert("seq".into(), seq.into());
        e.insert("prev".into(), prev.into());
        let entry = Value::Object(e);
        let text = entry.to_string();
        if fs::metadata(path).is_ok_and(|m| m.len() + text.len() as u64 + 1 > self.max_bytes) {
            self.rotate(path)?;
        }
        let mut file = open(path)?;
        let length = file.metadata()?.len();
        if let Err(e) = (self.write)(&mut file, format!("{text}\n").as_bytes()).and_then(|()| file.sync_all()) {
            if cut(path, length).is_err() {
                st.end = End::Rest(length);
            }
            return Err(e);
        }
        st.head = Some(Some(Head { seq, hash: sha256_hex(text.as_bytes()) }));
        Ok(entry)
    }

    /// Move the current file aside under a name that does not exist yet, then prune.
    fn rotate(&self, path: &Path) -> io::Result<()> {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("audit.jsonl");
        let now = Timestamp::now();
        let stamp = format!("{}.{:03}Z", now.compact(), now.nanos() / 1_000_000);
        let mut target = path.with_file_name(format!("{name}.{stamp}"));
        let mut n = 1;
        while target.exists() {
            target = path.with_file_name(format!("{name}.{stamp}-{n}"));
            n += 1;
        }
        fs::rename(path, &target)?;
        self.prune_at(Timestamp::now());
        Ok(())
    }

    /// Delete the rotated files whose newest line is older than the retention. Returns how many.
    pub fn prune(&self) -> usize {
        self.prune_at(Timestamp::now())
    }

    fn prune_at(&self, now: Timestamp) -> usize {
        let keep = days(i64::try_from(self.retention_days).unwrap_or(i64::MAX / 86_400_000));
        let mut deleted = 0;
        for file in self.rotated_files() {
            let newest = lines_reversed(&file)
                .into_iter()
                .next()
                .and_then(|l| serde_json::from_str::<Value>(&l).ok())
                .and_then(|v| v.get("ts").and_then(Value::as_str).and_then(|t| Timestamp::parse(t).ok()));
            if newest.is_some_and(|t| now - t > keep) && fs::remove_file(&file).is_ok() {
                deleted += 1;
            }
        }
        deleted
    }

    /// Newest first.
    pub fn tail(&self, limit: usize, offset: usize, filter: &AuditFilter) -> Vec<Value> {
        let mut out = Vec::new();
        let mut skipped = 0;
        for p in self.all_files().into_iter().rev() {
            for line in lines_reversed(&p) {
                let Ok(e) = serde_json::from_str::<Value>(&line) else { continue };
                if !filter.matches(&e) {
                    continue;
                }
                if skipped < offset {
                    skipped += 1;
                    continue;
                }
                out.push(e);
                if out.len() >= limit {
                    return out;
                }
            }
        }
        out
    }

    /// Walk every file from the oldest line and check the chain: `prev` equals the hash of the line
    /// before, `seq` goes up by one, and no unchained line follows a chained one. The oldest line of
    /// what is left is not checked against anything (older files may have been pruned).
    pub fn verify(&self) -> VerifyReport {
        let mut report = VerifyReport::default();
        let mut prev_hash: Option<String> = None;
        let mut last_seq: Option<u64> = None;
        for file in self.all_files() {
            let Ok(text) = fs::read_to_string(&file) else { continue };
            report.files += 1;
            let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            for (i, line) in text.lines().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                report.lines += 1;
                let broken = |reason: &str| Break { file: name.clone(), line: i + 1, reason: reason.to_string() };
                let Ok(v) = serde_json::from_str::<Value>(line) else {
                    report.broken = Some(broken("the line is not JSON"));
                    return report;
                };
                match v.get("seq").and_then(Value::as_u64) {
                    Some(seq) => {
                        report.chained += 1;
                        let prev = v.get("prev").and_then(Value::as_str).unwrap_or("");
                        if let Some(expected) = &prev_hash {
                            if prev != expected {
                                report.broken = Some(broken(
                                    "prev is not the hash of the line before: a line was changed, removed or inserted",
                                ));
                                return report;
                            }
                        } else if seq == 1 && prev != GENESIS {
                            report.broken =
                                Some(broken("the first line of the log has a prev that is not the genesis value"));
                            return report;
                        }
                        if let Some(last) = last_seq {
                            if seq != last + 1 {
                                report.broken = Some(broken("seq does not follow the line before"));
                                return report;
                            }
                        }
                        last_seq = Some(seq);
                    }
                    None if last_seq.is_some() => {
                        report.broken = Some(broken("a line without seq follows chained lines"));
                        return report;
                    }
                    None => {}
                }
                prev_hash = Some(sha256_hex(line.as_bytes()));
            }
        }
        report
    }
}

/// The file to append to. It is made when there is none, and so is its folder.
fn open(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

/// Where the last line begins, if it is not a whole one. A whole one may lack its newline.
fn unfinished(text: &[u8]) -> Option<usize> {
    let start = text.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1);
    let last = &text[start..];
    (!last.is_empty() && serde_json::from_slice::<Map<String, Value>>(last).is_err()).then_some(start)
}

/// Makes the file end with a whole line and its newline.
fn cut_what_is_unfinished(path: &Path) -> io::Result<()> {
    let text = match fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        text => text?,
    };
    if let Some(start) = unfinished(&text) {
        cut(path, start as u64)?;
        let rest = String::from_utf8_lossy(&text[start..]);
        warn!(file = %path.display(), rest = %rest, "audit.unfinished_line_removed");
    } else if !text.is_empty() && !text.ends_with(b"\n") {
        let mut file = OpenOptions::new().append(true).open(path)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    Ok(())
}

/// Takes away what is behind `length`. It opens the file again, since Windows cuts none that is open to append only.
fn cut(path: &Path, length: u64) -> io::Result<()> {
    let file = match OpenOptions::new().write(true).open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        file => file?,
    };
    if file.metadata()?.len() > length {
        file.set_len(length)?;
        file.sync_all()?;
    }
    Ok(())
}

/// The file's non-empty lines, last first. One that is not finished is none.
fn lines_reversed(path: &Path) -> Vec<String> {
    let Ok(mut buf) = fs::read(path) else { return Vec::new() };
    buf.truncate(unfinished(&buf).unwrap_or(buf.len()));
    buf.split(|b| *b == b'\n')
        .rev()
        .filter(|l| !l.iter().all(u8::is_ascii_whitespace))
        .map(|l| String::from_utf8_lossy(l).into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actor(who: &str) -> Actor {
        Actor { who: who.into(), role: "admin".into(), via: "api".into() }
    }

    fn change(action: &str, target: &str) -> Change {
        Change { action: action.into(), target: target.into(), ..Default::default() }
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("opentag-audit-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn lines_are_appended_and_read_newest_first_with_filters_and_paging() {
        let d = dir("tail");
        let log = AuditLog::new(Some(d.join("data/audit.jsonl")));
        let mut c = change("device.update", "Site 001/PUMP");
        c.revision = Some("abc".into());
        c.files = Some(vec!["devices.json".into()]);
        log.record(&actor("alice"), &c).unwrap();
        log.record(&actor("bob"), &change("channel.create", "Site 002")).unwrap();
        log.record(&actor("alice"), &change("device.delete", "Site 001/OLD")).unwrap();
        let all = log.tail(10, 0, &AuditFilter::default());
        let actions: Vec<_> = all.iter().map(|e| e["action"].as_str().unwrap()).collect();
        assert_eq!(actions, ["device.delete", "channel.create", "device.update"]);
        assert_eq!(all[2]["revision"], "abc");
        assert_eq!(all[2]["files"][0], "devices.json");
        let dev = log.tail(10, 0, &AuditFilter { action: Some("device".into()), ..Default::default() });
        assert_eq!(dev.len(), 2);
        let by = log.tail(10, 0, &AuditFilter { who: Some("bob".into()), ..Default::default() });
        assert_eq!(by[0]["target"], "Site 002");
        let tg = log.tail(10, 0, &AuditFilter { target: Some("OLD".into()), ..Default::default() });
        assert_eq!(tg.len(), 1);
        let page = log.tail(1, 1, &AuditFilter::default());
        assert_eq!(page[0]["action"], "channel.create");

        // what is hidden is not counted either: a page is as long as it says
        let hidden = AuditFilter { hidden: &["channel.", "session."], ..Default::default() };
        let page = log.tail(1, 1, &hidden);
        assert_eq!((page.len(), &page[0]["action"]), (1, &json!("device.update")));
        let asked = AuditFilter { action: Some("channel".into()), ..hidden };
        assert!(log.tail(10, 0, &asked).is_empty());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn whether_a_line_can_be_written_is_told_without_one() {
        let d = dir("check");
        let path = d.join("data/audit.jsonl");
        let log = AuditLog::new(Some(path.clone()));
        log.check().unwrap();
        assert_eq!((fs::read_to_string(&path).unwrap().as_str(), log.head()), ("", None));
        log.record(&actor("alice"), &change("device.update", "Site 001/PUMP")).unwrap();
        log.check().unwrap();
        assert!(log.verify().ok() && log.head().is_some_and(|(seq, _)| seq == 1));
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(log.check().is_err());
        assert!(AuditLog::new(None).check().is_ok(), "a node without an audit log records nothing");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn lines_are_chained_and_a_change_is_found() {
        let d = dir("chain");
        let p = d.join("audit.jsonl");
        let log = AuditLog::new(Some(p.clone()));
        for i in 0..5 {
            let e = log.record(&actor("a"), &change("x.y", &format!("t{i}"))).unwrap();
            assert_eq!(e["seq"], i + 1);
        }
        let first = log.tail(10, 0, &AuditFilter::default());
        assert_eq!(first[4]["prev"], GENESIS);
        let r = log.verify();
        assert_eq!((r.ok(), r.lines, r.chained, r.files), (true, 5, 5, 1), "{r:?}");
        // a second AuditLog on the same file continues the chain (the head is read from disk)
        let again = AuditLog::new(Some(p.clone()));
        assert_eq!(again.record(&actor("a"), &change("x.y", "t5")).unwrap()["seq"], 6);
        assert!(again.verify().ok());
        let text = fs::read_to_string(&p).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        // edit the 2nd line: the 3rd line's prev no longer matches
        let edited = text.replacen("t1", "tX", 1);
        fs::write(&p, &edited).unwrap();
        let r = log.verify();
        assert_eq!(r.broken.as_ref().map(|b| b.line), Some(3), "{r:?}");
        // remove the 3rd line
        let removed: Vec<&str> = lines.iter().enumerate().filter(|(i, _)| *i != 2).map(|(_, l)| *l).collect();
        fs::write(&p, removed.join("\n") + "\n").unwrap();
        let r = log.verify();
        assert_eq!(r.broken.as_ref().map(|b| b.line), Some(3), "{r:?}");
        assert!(r.broken.unwrap().reason.contains("prev"));
        // insert a forged line
        let mut forged = lines.clone();
        forged.insert(2, lines[1]);
        fs::write(&p, forged.join("\n") + "\n").unwrap();
        assert!(!log.verify().ok());
        // a line without seq after chained ones
        fs::write(&p, format!("{text}{{\"action\":\"legacy\"}}\n")).unwrap();
        assert!(log.verify().broken.unwrap().reason.contains("without seq"));
        // the head of an intact log
        fs::write(&p, &text).unwrap();
        let (seq, hash) = AuditLog::new(Some(p.clone())).head().unwrap();
        assert_eq!((seq, hash.len()), (6, 64));
        fs::remove_dir_all(&d).unwrap();
    }

    /// As a disk that has room for half of the line.
    fn half(file: &mut File, line: &[u8]) -> io::Result<()> {
        file.write_all(&line[..line.len() / 2])?;
        Err(io::ErrorKind::StorageFull.into())
    }

    /// As one that says only at the end that it could not keep it.
    fn whole_and_failed(file: &mut File, line: &[u8]) -> io::Result<()> {
        file.write_all(line)?;
        Err(io::ErrorKind::StorageFull.into())
    }

    #[test]
    fn an_entry_that_could_not_be_written_leaves_nothing_behind_that_spoils_the_next() {
        let d = dir("full");
        let p = d.join("audit.jsonl");
        let mut log = AuditLog::new(Some(p.clone()));
        let write = log.write;
        for (n, fails) in [half as fn(&mut File, &[u8]) -> io::Result<()>, whole_and_failed].into_iter().enumerate() {
            log.record(&actor("a"), &change("before", "t")).unwrap();
            let before = fs::read(&p).unwrap();
            log.write = fails;
            for _ in 0..2 {
                let refused = log.record(&actor("a"), &change("refused", "t")).unwrap_err();
                assert_eq!(refused.kind(), io::ErrorKind::StorageFull);
                assert_eq!(fs::read(&p).unwrap(), before);
            }
            log.write = write;
            assert_eq!(log.record(&actor("a"), &change("after", "t")).unwrap()["seq"], 2 * n + 2);
        }
        let refused = AuditFilter { action: Some("refused".into()), ..Default::default() };
        assert_eq!((log.tail(9, 0, &refused).len(), log.tail(9, 0, &AuditFilter::default()).len()), (0, 4));

        // what could not be cut off then is cut off now, also a line that looks whole
        let length = fs::metadata(&p).unwrap().len();
        whole_and_failed(&mut OpenOptions::new().append(true).open(&p).unwrap(), b"{\"seq\":5}\n").unwrap_err();
        lock(&log.state).end = End::Rest(length);
        assert_eq!(log.record(&actor("a"), &change("last", "t")).unwrap()["seq"], 5);
        let r = log.verify();
        assert_eq!((r.ok(), r.lines), (true, 5), "{r:?}");
        fs::remove_dir_all(&d).unwrap();
    }

    /// The computer lost its power in the middle of an entry.
    #[test]
    fn half_a_line_of_before_the_start_is_no_entry_and_the_chain_goes_on() {
        let d = dir("torn");
        let p = d.join("audit.jsonl");
        let first = AuditLog::new(Some(p.clone()));
        first.record(&actor("a"), &change("one", "t")).unwrap();
        first.record(&actor("a"), &change("two", "t")).unwrap();
        let text = fs::read_to_string(&p).unwrap();
        let begins = |n: usize| text.lines().nth(1).unwrap()[..n].to_string();
        for rest in [begins(40), "{".into(), " ".into(), String::new()] {
            fs::write(&p, format!("{text}{rest}")).unwrap();
            let log = AuditLog::new(Some(p.clone()));
            assert_eq!((log.head(), log.tail(9, 0, &AuditFilter::default()).len()), (first.head(), 2), "{rest:?}");
            assert_eq!(log.record(&actor("a"), &change("next", "t")).unwrap()["seq"], 3, "{rest:?}");
            let r = log.verify();
            assert_eq!((r.ok(), r.lines), (true, 3), "{rest:?}: {r:?}");
        }
        // only the newline is missing: the entry is there
        fs::write(&p, text.trim_end()).unwrap();
        let log = AuditLog::new(Some(p.clone()));
        assert_eq!(log.record(&actor("a"), &change("next", "t")).unwrap()["seq"], 3);
        assert!(log.verify().ok());
        // nothing but half a line: the log begins anew
        fs::write(&p, begins(40)).unwrap();
        let log = AuditLog::new(Some(p.clone()));
        assert_eq!(
            (log.head(), log.record(&actor("a"), &change("next", "t")).unwrap()["seq"].clone()),
            (None, json!(1))
        );
        assert!(log.verify().ok());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_log_that_started_before_the_chain_is_continued_not_broken() {
        let d = dir("legacy");
        fs::create_dir_all(&d).unwrap();
        let p = d.join("audit.jsonl");
        fs::write(&p, "{\"action\":\"old.1\",\"ts\":\"2026-01-01T00:00:00.000Z\"}\n{\"action\":\"old.2\"}\n").unwrap();
        let log = AuditLog::new(Some(p.clone()));
        let e = log.record(&actor("a"), &change("new", "t")).unwrap();
        assert_eq!(e["seq"], 1);
        assert_eq!(e["prev"], sha256_hex(b"{\"action\":\"old.2\"}"), "linked to the last old line");
        let r = log.verify();
        assert_eq!((r.ok(), r.lines, r.chained), (true, 3, 1), "{r:?}");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn rotation_keeps_every_file_the_chain_runs_across_them_and_reads_cover_all() {
        let d = dir("rot");
        let p = d.join("audit.jsonl");
        let log = AuditLog::with_limits(Some(p.clone()), 700, DEFAULT_RETENTION_DAYS);
        for i in 0..12 {
            log.record(&actor("a"), &change("x.y", &format!("target-{i}"))).unwrap();
        }
        let rotated = log.rotated_files();
        assert!(rotated.len() >= 2, "{rotated:?}");
        assert!(rotated.iter().all(|f| f.exists()));
        let r = log.verify();
        assert_eq!((r.ok(), r.lines, r.chained), (true, 12, 12), "{r:?}");
        assert!(r.files >= 3);
        let all = log.tail(100, 0, &AuditFilter::default());
        let targets: Vec<_> = all.iter().map(|e| e["target"].as_str().unwrap().to_string()).collect();
        assert_eq!(targets.first().map(String::as_str), Some("target-11"));
        assert_eq!(targets.last().map(String::as_str), Some("target-0"), "the oldest line is still readable");
        assert_eq!(targets.len(), 12);
        // a fresh log object picks the chain up from the newest file
        let again = AuditLog::with_limits(Some(p.clone()), 700, DEFAULT_RETENTION_DAYS);
        assert_eq!(again.record(&actor("a"), &change("x.y", "next")).unwrap()["seq"], 13);
        assert!(again.verify().ok());
        // a rotated file with the same timestamp name is never overwritten
        let before = again.rotated_files().len();
        for i in 0..6 {
            again.record(&actor("a"), &change("x.y", &format!("more-{i}"))).unwrap();
        }
        assert!(again.rotated_files().len() > before);
        assert!(again.verify().ok());
        // the old, pre-chain `.1` file is still read
        fs::write(d.join("audit.jsonl.1"), "{\"action\":\"ancient\",\"target\":\"t\"}\n").unwrap();
        assert_eq!(again.tail(1000, 0, &AuditFilter { action: Some("ancient".into()), ..Default::default() }).len(), 1);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn prune_deletes_only_rotated_files_older_than_the_retention() {
        let d = dir("prune");
        fs::create_dir_all(&d).unwrap();
        let p = d.join("audit.jsonl");
        let line =
            |ts: &str, seq: u64| format!("{{\"ts\":\"{ts}\",\"action\":\"a\",\"seq\":{seq},\"prev\":\"{GENESIS}\"}}\n");
        fs::write(d.join("audit.jsonl.20240101T000000.000Z"), line("2024-01-01T00:00:00.000Z", 1)).unwrap();
        let recent = (Timestamp::now() - days(10)).rfc3339(Digits::Millis);
        fs::write(d.join("audit.jsonl.20251101T000000.000Z"), line(&recent, 2)).unwrap();
        fs::write(d.join("audit.jsonl.20251201T000000.000Z"), "not a json line\n").unwrap();
        fs::write(&p, line("2020-01-01T00:00:00.000Z", 3)).unwrap();
        let log = AuditLog::new(Some(p.clone()));
        assert_eq!(log.prune(), 1, "only the old rotated file with a readable time goes");
        assert!(!d.join("audit.jsonl.20240101T000000.000Z").exists());
        assert!(d.join("audit.jsonl.20251101T000000.000Z").exists(), "inside the retention");
        assert!(d.join("audit.jsonl.20251201T000000.000Z").exists(), "an unreadable file is kept");
        assert!(p.exists(), "the current file is never pruned, however old");
        let short = AuditLog::with_limits(Some(p), MAX_BYTES, 1);
        assert_eq!(short.prune(), 1, "a one-day retention drops the ten-day-old file too");
        fs::remove_dir_all(&d).unwrap();
    }
}
