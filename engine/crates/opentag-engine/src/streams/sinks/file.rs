//! The file sink (RFC 0006 §6): lines appended to a file under the connection's directory, rotated by size or by the hour or
//! day, with the oldest rotated files removed past `max_files`.

use std::fs::{File, Metadata};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use opentag_core::config::streams::{file_path_ok, FileConnection, FileRotate, FileSink, SinkSpec};
use opentag_core::sync::lock;
use opentag_core::time::Timestamp;

use crate::streams::out::{Item, SendError, Sender};

pub struct FileSender {
    dir: PathBuf,
    /// Files written since the last flush.
    dirty: Mutex<Vec<File>>,
}

impl FileSender {
    pub fn new(cfg: &FileConnection) -> FileSender {
        FileSender { dir: PathBuf::from(&cfg.directory), dirty: Mutex::default() }
    }

    /// Append `line` to `live`, which starts anew first when it is due.
    fn append(&self, live: &Path, line: &[u8], sink: &FileSink) -> std::io::Result<()> {
        if let Some(folder) = live.parent() {
            std::fs::create_dir_all(folder)?;
        }
        if let Some(stamp) =
            std::fs::metadata(live).ok().and_then(|m| due(sink.rotate, &m, line.len(), Timestamp::now()))
        {
            // the rename is atomic: a reader sees the whole old file or the new live one
            std::fs::rename(live, rotated_name(live, &stamp))?;
            prune(live, usize::try_from(sink.max_files).unwrap_or(0));
        }
        let mut file = File::options().create(true).append(true).open(live)?;
        if file.metadata()?.len() == 0 {
            if let Some(header) = sink.header.as_ref().filter(|h| !h.is_empty()) {
                file.write_all(format!("{header}\n").as_bytes())?;
            }
        }
        file.write_all(line)?;
        lock(&self.dirty).push(file);
        Ok(())
    }
}

impl Sender for FileSender {
    fn send(&self, item: &Item, sink: &SinkSpec) -> Result<(), SendError> {
        let SinkSpec::File(sink) = sink else { return Err(item.orphaned()) };
        // the path was checked when it was rendered; a row from an older version is not trusted
        if !file_path_ok(&item.target) {
            return Err(SendError::Reject(format!("not a path below the connection's directory: {:?}", item.target)));
        }
        let mut line = item.payload.clone();
        if line.last() != Some(&b'\n') {
            line.push(b'\n');
        }
        let live = self.dir.join(&item.target);
        self.append(&live, &line, sink).map_err(|e| SendError::Retry(format!("{}: {e}", live.display())))
    }

    fn flush(&self) -> Result<(), String> {
        for file in std::mem::take(&mut *lock(&self.dirty)) {
            file.sync_data().map_err(|e| format!("cannot sync a file: {e}"))?;
        }
        Ok(())
    }

    /// Makes the folder when it is not there and a file in it, and takes away what it made.
    fn probe(&self, _limit: Duration) -> Result<String, String> {
        let made: Vec<&Path> =
            self.dir.ancestors().take_while(|dir| !dir.as_os_str().is_empty() && !dir.exists()).collect();
        let file = self.dir.join(format!(".opentag-test-{:016x}", rand::random::<u64>()));
        let written = std::fs::create_dir_all(&self.dir)
            .and_then(|()| File::options().create_new(true).write(true).open(&file))
            .and_then(|mut f| f.write_all(b"opentag\n"));
        let _ = std::fs::remove_file(&file);
        for dir in &made {
            let _ = std::fs::remove_dir(dir); // only when it is empty: a stream may have begun to write
        }
        let dir = self.dir.display();
        match written {
            Ok(()) if made.is_empty() => Ok(format!("the folder {dir} can be written")),
            Ok(()) => Ok(format!("the folder {dir} is not there yet; it can be made and written")),
            Err(e) => Err(format!("the folder {dir} cannot be written: {e}")),
        }
    }
}

/// The stamp that the live file gets when a line of `more` bytes has to start a new one; `None` while it does not.
fn due(rotate: FileRotate, live: &Metadata, more: usize, now: Timestamp) -> Option<String> {
    if live.len() == 0 {
        return None;
    }
    match rotate {
        FileRotate::None => None,
        FileRotate::Size { max_bytes } => {
            let over = live.len() + more as u64 > u64::try_from(max_bytes).unwrap_or(u64::MAX);
            over.then(|| format!("{}{:03}", now.compact(), now.nanos() / 1_000_000))
        }
        // the file belongs to the hour or the day it was last written in
        FileRotate::Hourly | FileRotate::Daily => {
            let written = period(rotate, live.modified().ok()?.into());
            (written != period(rotate, now)).then_some(written)
        }
    }
}

/// The hour or the day of `t`.
fn period(rotate: FileRotate, t: Timestamp) -> String {
    let at = t.civil();
    let day = at.compact_date();
    match rotate {
        FileRotate::Hourly => format!("{day}{:02}", at.hour),
        _ => day,
    }
}

/// `name.ext` -> `name.<stamp>.ext`, one that does not exist yet.
fn rotated_name(live: &Path, stamp: &str) -> PathBuf {
    let stem = live.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = live.extension().and_then(|s| s.to_str());
    let mk = |n: u32| {
        let tail = if n == 0 { String::new() } else { format!("-{n}") };
        let name = match ext {
            Some(e) => format!("{stem}.{stamp}{tail}.{e}"),
            None => format!("{stem}.{stamp}{tail}"),
        };
        live.with_file_name(name)
    };
    (0..).map(mk).find(|p| !p.exists()).expect("a free name")
}

/// `Some((stamp, n))` when `name` is a rotated copy of `<stem>.<ext>`, as [`rotated_name`] makes it:
/// `<stem>.<stamp>[-<n>].<ext>` with a stamp of digits and at most one `T` (`20261201`, `2026120114`,
/// `20261201T101500123`). Anything else in the directory, such as `<stem>.summary.<ext>` of another stream, is not ours to
/// delete. Oldest first is `(stamp, n)` order.
fn rotated_key(name: &str, stem: &str, ext: Option<&str>) -> Option<(String, u64)> {
    let rest = name.strip_prefix(stem).and_then(|r| r.strip_prefix('.'))?;
    let middle = match ext {
        Some(e) => rest.strip_suffix(e).and_then(|r| r.strip_suffix('.'))?,
        None => rest,
    };
    let (stamp, n) = match middle.split_once('-') {
        Some((st, n)) => (st, Some(n)),
        None => (middle, None),
    };
    let stamp_ok = !stamp.is_empty()
        && stamp.bytes().all(|b| b.is_ascii_digit() || b == b'T')
        && stamp.bytes().filter(|b| *b == b'T').count() <= 1
        && stamp.bytes().next().is_some_and(|b| b.is_ascii_digit());
    let n_ok = n.is_none_or(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    (stamp_ok && n_ok).then(|| (stamp.to_string(), n.and_then(|n| n.parse().ok()).unwrap_or(0)))
}

fn prune(live: &Path, max_files: usize) {
    if max_files == 0 {
        return;
    }
    let (Some(dir), Some(stem)) = (live.parent(), live.file_stem().and_then(|s| s.to_str())) else { return };
    let ext = live.extension().and_then(|s| s.to_str());
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut old: Vec<((String, u64), PathBuf)> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p != live)
        .filter_map(|p| rotated_key(p.file_name()?.to_str()?, stem, ext).map(|k| (k, p)))
        .collect();
    old.sort();
    let extra = old.len().saturating_sub(max_files);
    for (_, p) in old.into_iter().take(extra) {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::streams::samples::{folder, read};

    fn sender(sink: serde_json::Value) -> (FileSender, SinkSpec, PathBuf) {
        let dir = folder("file");
        (FileSender::new(&FileConnection { directory: dir.to_string_lossy().into_owned() }), read(sink), dir)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> =
            std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[test]
    fn a_file_gets_a_header_once_and_one_line_per_message() {
        let (s, sink, dir) = sender(json!({"type": "file", "connection": "c", "path": "a/b.csv", "header": "ts,v"}));
        s.send(&Item::sample("a/b.csv", b"1,2"), &sink).unwrap();
        s.send(&Item::sample("a/b.csv", b"3,4\n"), &sink).unwrap();
        s.flush().unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a/b.csv")).unwrap(), "ts,v\n1,2\n3,4\n");
    }

    #[test]
    fn a_file_rotates_by_size_atomically_and_keeps_max_files() {
        let (s, sink, dir) = sender(json!({"type": "file", "connection": "c", "path": "l.log",
                                           "rotate": {"by": "size", "max_bytes": 1024}, "max_files": 2}));
        for _ in 0..16 {
            s.send(&Item::sample("l.log", &[b'x'; 399]), &sink).unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        s.flush().unwrap();
        let names = names(&dir);
        assert_eq!(names.len(), 3, "the live file and two rotated ones: {names:?}");
        assert!(names.contains(&"l.log".to_string()));
        for n in &names {
            let len = std::fs::metadata(dir.join(n)).unwrap().len();
            assert!(len <= 1024, "{n} is {len} bytes");
        }
    }

    #[test]
    fn pruning_removes_only_rotated_copies_of_its_own_file_oldest_first() {
        let dir = folder("prune");
        let touch = |n: &str| std::fs::write(dir.join(n), n).unwrap();
        for n in [
            "level.log",
            "level.20261201.log",
            "level.20261201-1.log",
            "level.20261202.log",
            "level.20261203T101500123.log",
            // not ours: another file and another stream's files that share the prefix
            "level.summary.log",
            "level.20261201.csv",
            "level.2026x.log",
            "levels.20261201.log",
            "level.-1.log",
        ] {
            touch(n);
        }
        prune(&dir.join("level.log"), 2);
        assert_eq!(
            names(&dir),
            [
                "level.-1.log",
                "level.20261201.csv",
                "level.20261202.log",
                "level.20261203T101500123.log",
                "level.2026x.log",
                "level.log",
                "level.summary.log",
                "levels.20261201.log"
            ],
            "the two newest rotated copies stay; -1 of the same day counts as newer than the day itself"
        );
    }

    #[test]
    fn a_file_path_cannot_leave_the_directory() {
        let (s, sink, _dir) = sender(json!({"type": "file", "connection": "c", "path": "a.txt"}));
        for bad in ["../x", "a/../../x", "/etc/passwd", "a//b", "C:/x", "a\\b", ""] {
            assert!(matches!(s.send(&Item::sample(bad, b"x"), &sink), Err(SendError::Reject(_))), "{bad:?}");
        }
    }

    #[test]
    fn a_folder_is_tried_and_left_as_it_was() {
        let dir = folder("probe");
        let probe = |dir: &Path| {
            FileSender::new(&FileConnection { directory: dir.to_string_lossy().into_owned() }).probe(Duration::ZERO)
        };
        assert!(probe(&dir).unwrap().ends_with("can be written"));
        assert!(probe(&dir.join("a/b")).unwrap().contains("not there yet"));
        assert!(names(&dir).is_empty());
        std::fs::write(dir.join("a file"), "x").unwrap();
        for not_a_folder in ["a file", "a file/b"] {
            assert!(probe(&dir.join(not_a_folder)).unwrap_err().contains("cannot be written"));
        }
        assert_eq!(names(&dir), ["a file"]);
    }

    #[test]
    fn a_daily_file_starts_a_new_file_when_the_day_changes() {
        let (s, sink, dir) =
            sender(json!({"type": "file", "connection": "c", "path": "d.log", "rotate": {"by": "daily"}}));
        s.send(&Item::sample("d.log", b"today"), &sink).unwrap();
        s.flush().unwrap();
        // make the live file look like yesterday's
        let f = File::options().write(true).open(dir.join("d.log")).unwrap();
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 86_400)).unwrap();
        drop(f);
        s.send(&Item::sample("d.log", b"new day"), &sink).unwrap();
        s.flush().unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("d.log")).unwrap(), "new day\n");
        let rotated: Vec<_> = names(&dir).into_iter().filter(|n| n != "d.log").collect();
        assert_eq!(rotated.len(), 1, "{rotated:?}");
        assert_eq!(std::fs::read_to_string(dir.join(&rotated[0])).unwrap(), "today\n");
    }
}
