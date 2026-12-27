//! What is read from a config directory again and again (the revision, the parsed project), kept until a file changes.
//!
//! Every API read used to read, hash and parse `project.json` again: 0.7 to 1.9 s a request on a 200,000-tag project (14 to 20 MB),
//! on the threads that also run the pollers (D-655). A [`Fingerprint`] says whether the files are the ones last read: per file its
//! size, modification and change times, inode and device. A file modified less than [`RACY_S`] seconds before it was fingerprinted
//! is not trusted (git's "racy" rule): a second write in the same timestamp tick could leave every field as it was, so such a
//! directory is read and hashed every time until the file has aged. Anything the fingerprint cannot see (a file that cannot be
//! stat'ed) also means "not cacheable".

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use super::writes::WriteFailure;
use super::{store, V2_FILES};
use crate::sync::lock;

/// A file modified this recently is not trusted to be the one read (see the module docs).
pub const RACY_S: u64 = 2;

/// What the files of a config directory look like on disk; equal fingerprints mean the same bytes (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    /// The version in force in the database, which says all there is to say about the documents. `None`: they are files.
    version: Option<(i64, String)>,
    files: Vec<Option<FileId>>,
}

/// What one file looks like on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileId {
    len: u64,
    mtime: Option<Duration>,
    ctime: i128,
    ino: u64,
    dev: u64,
}

impl FileId {
    /// Of the file that is there, `Some(None)` when none is. `None` when that cannot be told or not be trusted: it changed in the
    /// last [`RACY_S`] seconds or in the future.
    pub(crate) fn of(path: &Path, now: SystemTime) -> Option<Option<Self>> {
        let m = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(None),
            Err(_) => return None,
        };
        let modified = m.modified().ok()?;
        if now.duration_since(modified).map_or(true, |age| age < Duration::from_secs(RACY_S)) {
            return None;
        }
        let (ctime, ino, dev) = platform_ids(&m);
        Some(Some(Self { len: m.len(), mtime: modified.duration_since(SystemTime::UNIX_EPOCH).ok(), ctime, ino, dev }))
    }
}

impl Fingerprint {
    /// The fingerprint of `dir`'s config files now, or `None` when it cannot be trusted (a file changed in the last
    /// [`RACY_S`] seconds, a timestamp is missing, a file cannot be stat'ed for another reason than not existing).
    pub fn of(dir: &Path) -> Option<Fingerprint> {
        let now = SystemTime::now();
        let scripts = super::script_files(dir);
        let mut out = Vec::with_capacity(V2_FILES.len() + scripts.len() + 1);
        // the number of script files first: one more or less is a different directory whatever the others look like
        out.push(Some(FileId { len: scripts.len() as u64, mtime: None, ctime: 0, ino: 0, dev: 0 }));
        let version = if store::is_there(dir) {
            let current = store::current(dir).ok()?;
            Some((current.id, current.revision().to_string()))
        } else {
            for name in V2_FILES {
                out.push(FileId::of(&dir.join(name), now)?);
            }
            None
        };
        for name in &scripts {
            out.push(FileId::of(&dir.join(name), now)?);
        }
        Some(Fingerprint { version, files: out })
    }
}

#[cfg(unix)]
fn platform_ids(m: &std::fs::Metadata) -> (i128, u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()), m.ino(), m.dev())
}

#[cfg(not(unix))]
fn platform_ids(m: &std::fs::Metadata) -> (i128, u64, u64) {
    // Windows: no stable inode in std; creation time stands in for ctime (a replace by rename gives a new file).
    let created = m
        .created()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i128);
    (created, 0, 0)
}

/// One value per config directory, kept while its fingerprint holds.
pub struct DirCache<T: Clone> {
    map: Mutex<HashMap<PathBuf, (Fingerprint, Instant, T)>>,
}

impl<T: Clone> Default for DirCache<T> {
    fn default() -> Self {
        Self { map: Mutex::new(HashMap::new()) }
    }
}

impl<T: Clone> DirCache<T> {
    /// The value kept for `dir` when the files are still the ones it was made from, else `make()` (kept when the fingerprint
    /// can be trusted, both before and after making it, so a write while it was made is never kept).
    pub fn get_or<E>(&self, dir: &Path, make: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        self.get_within(dir, None, make)
    }

    /// [`Self::get_or`], and the kept value is made again once it is older than `max_age` (for a value that depends on more
    /// than the config files, such as whether the config loads).
    pub fn get_within<E>(
        &self,
        dir: &Path,
        max_age: Option<Duration>,
        make: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let before = Fingerprint::of(dir);
        if let Some(fp) = &before {
            if let Some((kept, at, v)) = lock(&self.map).get(dir) {
                if kept == fp && max_age.is_none_or(|m| at.elapsed() < m) {
                    return Ok(v.clone());
                }
            }
        }
        let v = make()?;
        let after = Fingerprint::of(dir);
        let mut map = lock(&self.map);
        match (before, after) {
            (Some(b), Some(a)) if a == b => {
                map.insert(dir.to_path_buf(), (a, Instant::now(), v.clone()));
            }
            _ => {
                map.remove(dir);
            }
        }
        Ok(v)
    }
}

/// `project.json` as JSON without its `channels` (the bulk of the file, which these callers never read), shared by the read-only
/// callers of the other sections (alarms, derived tags, log groups, streams, connections); writers read the file themselves.
pub(crate) fn project_sections(dir: &Path) -> Result<std::sync::Arc<serde_json::Value>, WriteFailure> {
    static CACHE: OnceLock<DirCache<std::sync::Arc<serde_json::Value>>> = OnceLock::new();
    CACHE.get_or_init(DirCache::default).get_or(dir, || {
        let doc = store::project_sections(dir).map_err(WriteFailure::from)?;
        Ok(std::sync::Arc::new(doc))
    })
}

/// How long a result of [`super::load_config`] is kept at most: whether a config loads can depend on files the fingerprint
/// does not cover.
pub const LOADED_MAX_AGE: Duration = Duration::from_secs(30);

/// What a read-only answer derives from [`super::load_config`] (`f` of the loaded config, or the error's text), kept while the
/// files are unchanged and at most [`LOADED_MAX_AGE`]. Only `f`'s result is kept, never the whole loaded config. One `cache`
/// per kind of answer.
pub fn from_loaded<T: Clone>(
    cache: &DirCache<Result<T, String>>,
    dir: &Path,
    f: impl FnOnce(&super::LoadedConfig) -> T,
) -> Result<T, String> {
    let Ok(r) = cache.get_within::<std::convert::Infallible>(dir, Some(LOADED_MAX_AGE), || {
        Ok(super::load_config(dir).map(|l| f(&l)).map_err(|e| e.to_string()))
    });
    r
}

/// The process-wide cache of [`super::config_revision`].
pub(super) fn revisions() -> &'static DirCache<String> {
    static CACHE: OnceLock<DirCache<String>> = OnceLock::new();
    CACHE.get_or_init(DirCache::default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tempdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("opentag-cache-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn aged(path: &Path) {
        let old = SystemTime::now() - Duration::from_secs(60);
        fs::File::options().write(true).open(path).unwrap().set_modified(old).unwrap();
    }

    #[test]
    fn kept_while_unchanged_and_dropped_on_any_write() {
        let d = tempdir("kept");
        let p = d.join("project.json");
        fs::write(&p, "{\"a\": 1}").unwrap();
        aged(&p);
        let made = AtomicUsize::new(0);
        let c: DirCache<String> = DirCache::default();
        let get = || {
            c.get_or::<()>(&d, || {
                made.fetch_add(1, Ordering::SeqCst);
                Ok(fs::read_to_string(&p).unwrap())
            })
            .unwrap()
        };
        assert_eq!(get(), "{\"a\": 1}");
        assert_eq!(get(), "{\"a\": 1}");
        assert_eq!(made.load(Ordering::SeqCst), 1, "the second read comes from the cache");
        // a write of the same size, with the old timestamp put back: the change time still differs
        fs::write(&p, "{\"a\": 2}").unwrap();
        aged(&p);
        assert_eq!(get(), "{\"a\": 2}");
        assert_eq!(made.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_fresh_file_is_never_trusted() {
        let d = tempdir("fresh");
        fs::write(d.join("project.json"), "{}").unwrap();
        assert!(Fingerprint::of(&d).is_none(), "modified just now");
        let made = AtomicUsize::new(0);
        let c: DirCache<u8> = DirCache::default();
        for _ in 0..3 {
            c.get_or::<()>(&d, || {
                made.fetch_add(1, Ordering::SeqCst);
                Ok(0)
            })
            .unwrap();
        }
        assert_eq!(made.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_missing_file_is_part_of_the_fingerprint() {
        let d = tempdir("missing");
        let p = d.join("project.json");
        fs::write(&p, "{}").unwrap();
        aged(&p);
        let a = Fingerprint::of(&d).unwrap();
        let y = d.join("node.yaml");
        fs::write(&y, "instance: x\n").unwrap();
        aged(&y);
        assert_ne!(Some(a), Fingerprint::of(&d));
    }
}
