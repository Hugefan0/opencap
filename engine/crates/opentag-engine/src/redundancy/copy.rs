//! What a standby copies of the active node (RFC 0003 §8): the project (phase R3) and the alarm state (phase R5), so that a
//! takeover goes on with the same tags and what was acknowledged stays acknowledged. The standby **pulls** when the heartbeat
//! of the active node names another revision than its own ([`Mirror`]).
//!
//! Of the project it copies what the **project** owns and nothing a node owns: `project.json` and the files it names
//! (`scripts/`). Never `node.yaml` (hosts, secrets, outbox paths, the pair's own settings differ by design). A bundle is
//! checked before it is written: it is staged next to this node's own `node.yaml` and loaded by the ordinary loader, so a
//! project that does not load here never replaces the one that runs.
//!
//! Over the wire (TCP, the redundancy port): one request and one answer with the same nonce, each a `u32` length and a signed
//! message ([`super::wire`]). Only the active node answers. With `redundancy.tls` all of it goes over TLS ([`super::link`]).

use std::collections::BTreeMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tracing::{info, warn};

use opentag_core::config::store::{self, Document, Note};
use opentag_core::files;
use opentag_core::sync::lock;
use opentag_core::text::hex;

use super::link::{read_frame, write_frame, Broken, Stream, Tls};
use super::machine::Role;
use super::wire::{self, open, seal, Member};
use super::RoleInfo;

/// The state of every alarm condition, as JSON (`Record::to_state`).
pub type AlarmRecords = Vec<serde_json::Value>;

/// Check, write and load a project that came from the active node.
pub type ApplyProject = Arc<dyn Fn(Bundle) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;

/// The alarm state of this node, and what to do with the active node's.
#[derive(Clone)]
pub struct AlarmHooks {
    pub snapshot: Arc<dyn Fn() -> AlarmRecords + Send + Sync>,
    /// Take the records of the active node as this node's own state.
    pub apply: Arc<dyn Fn(AlarmRecords) -> Result<(), String> + Send + Sync>,
}

/// What the pair needs of the node to copy.
#[derive(Clone)]
pub struct SyncHooks {
    /// The configuration directory (`project.json`, `scripts/`).
    pub dir: PathBuf,
    pub apply: ApplyProject,
    /// `None`: the alarm state is not copied (alarms are not available on this node).
    pub alarms: Option<AlarmHooks>,
}

/// This node's copy of something the active node has, known by its revision.
pub struct Mirror {
    /// The revision this node has.
    pub ours: Option<String>,
    fetching: Option<String>,
    /// A revision that could not be taken, and when: it is not tried again at once.
    refused: Option<(String, Instant)>,
    retry_after: Duration,
}

impl Mirror {
    pub fn new(retry_after: Duration) -> Mirror {
        Mirror { ours: None, fetching: None, refused: None, retry_after }
    }

    /// Whether to fetch the revision `theirs` now. If so it counts as being fetched until [`Mirror::end`].
    pub fn begin(&mut self, theirs: Option<&str>, now: Instant) -> bool {
        let Some(theirs) = theirs else { return false };
        let refused = self
            .refused
            .as_ref()
            .is_some_and(|(revision, at)| revision == theirs && now.duration_since(*at) <= self.retry_after);
        if self.fetching.is_some() || self.ours.as_deref() == Some(theirs) || refused {
            return false;
        }
        self.fetching = Some(theirs.to_string());
        true
    }

    /// The copy has ended, with the revision this node has now or the reason it has not.
    pub fn end(&mut self, result: &Result<String, String>, now: Instant) {
        let fetched = self.fetching.take();
        match result {
            Ok(revision) => self.ours = Some(revision.clone()),
            Err(_) => self.refused = fetched.map(|revision| (revision, now)),
        }
    }
}

// -------------------------------------------------------------------------------------------------- the project

const PROJECT: &str = "project.json";
const NODE: &str = "node.yaml";
const SCRIPTS: &str = "scripts";
pub const MAX_FILES: usize = 256;
pub const MAX_FILE_BYTES: usize = 8 << 20;
pub const MAX_TOTAL_BYTES: usize = 32 << 20;
const REQUEST_MAX: usize = 4096;

/// The files of a project, by their path relative to the configuration directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bundle {
    pub files: BTreeMap<String, Vec<u8>>,
}

/// A relative path that stays inside the configuration directory, in the places a project owns.
pub fn is_project_path(rel: &str) -> bool {
    if rel == PROJECT {
        return true;
    }
    let Some(rest) = rel.strip_prefix("scripts/") else { return false };
    !rest.is_empty()
        && rel.len() <= 200
        && !rel.contains(['\0', '\\', ':'])
        && rest.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != ".." && !seg.starts_with('.'))
}

impl Bundle {
    /// The project in `dir`: `project.json` and every file below `scripts/`.
    pub fn collect(dir: &Path) -> Result<Bundle, String> {
        let mut files = BTreeMap::new();
        let read = |p: &Path| std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
        files.insert(PROJECT.to_string(), store::text(dir, PROJECT).map_err(|e| e.to_string())?.into_bytes());
        let mut stack = vec![(dir.join(SCRIPTS), SCRIPTS.to_string())];
        while let Some((path, rel)) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&path) else { continue };
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let rel = format!("{rel}/{name}");
                let Ok(kind) = e.file_type() else { continue };
                // a link is not followed: it could point out of the directory
                if kind.is_dir() {
                    stack.push((e.path(), rel));
                } else if kind.is_file() && is_project_path(&rel) {
                    files.insert(rel, read(&e.path())?);
                }
            }
        }
        let b = Bundle { files };
        b.check_size()?;
        Ok(b)
    }

    pub fn check_size(&self) -> Result<(), String> {
        if self.files.len() > MAX_FILES {
            return Err(format!("the project has {} files, more than {MAX_FILES}", self.files.len()));
        }
        let mut total = 0usize;
        for (p, b) in &self.files {
            if !is_project_path(p) {
                return Err(format!("{p:?} is not a file of a project"));
            }
            if b.len() > MAX_FILE_BYTES {
                return Err(format!("{p}: {} bytes, more than {MAX_FILE_BYTES}", b.len()));
            }
            total += b.len();
        }
        if total > MAX_TOTAL_BYTES {
            return Err(format!("the project is {total} bytes, more than {MAX_TOTAL_BYTES}"));
        }
        if !self.files.contains_key(PROJECT) {
            return Err("the bundle has no project.json".into());
        }
        Ok(())
    }

    /// Over every path and byte: two nodes with the same project have the same revision.
    pub fn revision(&self) -> String {
        revision_of(self.files.iter().flat_map(|(path, bytes)| [path.as_bytes(), bytes.as_slice()]))
    }

    /// Does `dir` have this project, whatever the spaces and lines of its text?
    pub fn is_in(&self, dir: &Path) -> bool {
        let Ok(there) = Self::collect(dir) else { return false };
        let json =
            |b: &Self| b.files.get(PROJECT).and_then(|text| serde_json::from_slice::<serde_json::Value>(text).ok());
        let scripts = |b: &Self| {
            b.files.iter().filter(|(rel, _)| *rel != PROJECT).map(|(r, b)| (r.clone(), b.clone())).collect::<Vec<_>>()
        };
        json(self).is_some() && json(self) == json(&there) && scripts(self) == scripts(&there)
    }

    /// Stage the bundle beside this node's own `node.yaml` and load it with the ordinary loader.
    pub fn validate(&self, config_dir: &Path) -> Result<(), String> {
        self.check_size()?;
        let stage =
            std::env::temp_dir().join(format!("opentag-projsync-{}-{}", std::process::id(), rand::random::<u32>()));
        let result = (|| {
            std::fs::create_dir_all(&stage).map_err(|e| e.to_string())?;
            let node = store::node_text(config_dir).map_err(|e| format!("the settings of this node: {e}"))?;
            std::fs::write(stage.join(NODE), node).map_err(|e| e.to_string())?;
            self.write_into(&stage)?;
            opentag_core::config::load_config(&stage).map(|_| ()).map_err(|e| e.to_string())
        })();
        let _ = std::fs::remove_dir_all(&stage);
        result
    }

    fn write_into(&self, dir: &Path) -> Result<(), String> {
        self.files.iter().try_for_each(|(rel, bytes)| write_file(dir, rel, bytes))
    }

    /// Replace this node's project with the bundle: a new version in its database, and the scripts, of which those go that the
    /// active node no longer has. Validate first.
    pub fn apply(&self, dir: &Path) -> Result<(), String> {
        for (rel, bytes) in self.files.iter().filter(|(rel, _)| *rel != PROJECT) {
            write_file(dir, rel, bytes)?;
        }
        let project = self.files.get(PROJECT).map(Vec::as_slice).unwrap_or_default();
        let project = serde_json::from_slice(project).map_err(|e| format!("{PROJECT}: {e}"))?;
        let note = Note { actor: &store::system("pair"), action: "pair.project_synced", target: "the active node" };
        // it cannot be Stale: a standby takes no other changes, and what the active node has is what counts
        store::save(dir, vec![Document::Project(project)], None, &note).map(drop).map_err(|e| e.to_string())?;
        let mut stack = vec![(dir.join(SCRIPTS), SCRIPTS.to_string())];
        while let Some((path, rel)) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&path) else { continue };
            for e in entries.flatten() {
                let rel = format!("{rel}/{}", e.file_name().to_string_lossy());
                let Ok(kind) = e.file_type() else { continue };
                if kind.is_dir() {
                    stack.push((e.path(), rel));
                } else if kind.is_file() && is_project_path(&rel) && !self.files.contains_key(&rel) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        Ok(())
    }
}

fn write_file(dir: &Path, rel: &str, bytes: &[u8]) -> Result<(), String> {
    let path = dir.join(rel);
    files::replace(&path, bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// The version in force in the database, and path, modification time and size of each file of a project.
type Stamp = (Option<i64>, Vec<(PathBuf, SystemTime, u64)>);

/// The revision of the project in a directory, without reading it again while no file changed.
#[derive(Default)]
pub struct RevisionCache {
    inner: Mutex<Option<(Stamp, String)>>,
}

impl RevisionCache {
    fn stamp(dir: &Path) -> Stamp {
        let mut out = Vec::new();
        let mut stack = vec![dir.join(SCRIPTS)];
        let mut add = |p: PathBuf| {
            if let Ok(m) = std::fs::metadata(&p) {
                out.push((p, m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()));
            }
        };
        add(dir.join(PROJECT));
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                match e.file_type() {
                    Ok(k) if k.is_dir() => stack.push(e.path()),
                    Ok(k) if k.is_file() => add(e.path()),
                    _ => {}
                }
            }
        }
        out.sort();
        (store::current(dir).ok().map(|version| version.id), out)
    }

    /// `None` when the directory holds no project.
    pub fn revision(&self, dir: &Path) -> Option<String> {
        let stamp = Self::stamp(dir);
        let mut g = lock(&self.inner);
        if let Some((s, rev)) = g.as_ref() {
            if *s == stamp {
                return Some(rev.clone());
            }
        }
        let rev = Bundle::collect(dir).ok()?.revision();
        *g = Some((stamp, rev.clone()));
        Some(rev)
    }
}

/// The first 16 hexadecimal digits over the parts, each with its length before it.
fn revision_of<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    hex(&hash.finalize()[..8])
}

/// The revision of an alarm state, whatever the order of its records.
pub fn alarm_revision(records: &[serde_json::Value]) -> String {
    let mut keyed: Vec<(&str, String)> =
        records.iter().map(|r| (r["key"].as_str().unwrap_or(""), r.to_string())).collect();
    keyed.sort();
    revision_of(keyed.iter().map(|(_, text)| text.as_bytes()))
}

// ----------------------------------------------------------------------------------------------------- the wire

const ALARMS: &str = "alarms";
/// Nothing is asked for: whether a connection can be made.
const NOTHING: &str = "nothing";
const NOT_ACTIVE: &str = "this node is not the active one";
/// The pause after an accept that failed (too many open files, say).
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

#[derive(Serialize, Deserialize)]
struct Request {
    v: u8,
    pair: String,
    node: String,
    nonce: u64,
    /// The project unless it says `alarms` or, with TLS only, `nothing`.
    #[serde(default)]
    what: String,
}

#[derive(Serialize, Deserialize)]
struct Answer<T> {
    nonce: u64,
    revision: String,
    #[serde(flatten)]
    body: T,
}

/// The files of the project by path, base64.
#[derive(Serialize, Deserialize)]
struct Files {
    files: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
struct Records {
    records: AlarmRecords,
}

#[derive(Serialize, Deserialize)]
struct Nothing {}

/// Answer the standby's requests on `listener` until the task is dropped; `role` says whether this node is the active one. Each
/// connection has a task of its own, so one that stands still holds nobody up.
pub async fn serve(
    listener: TcpListener,
    me: Member,
    tls: Option<Tls>,
    hooks: SyncHooks,
    role: watch::Receiver<RoleInfo>,
) {
    loop {
        let (stream, from) = match listener.accept().await {
            Ok(got) => got,
            Err(e) => {
                warn!(error = %e, "pair.accept_failed");
                tokio::time::sleep(ACCEPT_RETRY).await;
                continue;
            }
        };
        let (me, tls, hooks, role) = (me.clone(), tls.clone(), hooks.clone(), role.clone());
        tokio::spawn(async move {
            let done = match tls {
                None => answer_in_time(stream, &me, &hooks, &role).await,
                Some(tls) => match tls.accept(stream).await {
                    Ok(stream) => answer_in_time(stream, &me, &hooks, &role).await,
                    Err(e) => return warn!(from = %from, error = %e, "pair.tls_refused"),
                },
            };
            if let Err(e) = done {
                warn!(from = %from, error = %e, "pair.project_request_refused");
            }
        });
    }
}

async fn answer_in_time(
    mut stream: impl Stream,
    me: &Member,
    hooks: &SyncHooks,
    role: &watch::Receiver<RoleInfo>,
) -> Result<(), String> {
    let work = answer(&mut stream, me, hooks, role);
    let done = tokio::time::timeout(Duration::from_secs(60), work).await.unwrap_or(Err("timed out".into()));
    // the end of a TLS connection is a message of its own
    let _ = tokio::time::timeout(Duration::from_secs(1), stream.shutdown()).await;
    done
}

async fn answer(
    stream: &mut impl Stream,
    me: &Member,
    hooks: &SyncHooks,
    role: &watch::Receiver<RoleInfo>,
) -> Result<(), String> {
    let frame = read_frame(stream, REQUEST_MAX).await.map_err(|e| e.why)?;
    let req: Request = open(&frame, &me.secret).map_err(|e| e.of("a request"))?;
    if req.v != wire::VERSION || req.pair != me.pair {
        return Err("another pair".to_string());
    }
    if role.borrow().role != Role::Active {
        return Err(NOT_ACTIVE.to_string());
    }
    if req.what == ALARMS {
        let records = (hooks.alarms.as_ref().ok_or("this node has no alarms")?.snapshot)();
        let answer = Answer { nonce: req.nonce, revision: alarm_revision(&records), body: Records { records } };
        return write_frame(stream, &seal(&answer, &me.secret)).await.map_err(|e| e.why);
    }
    if req.what == NOTHING {
        let answer = Answer { nonce: req.nonce, revision: String::new(), body: Nothing {} };
        return write_frame(stream, &seal(&answer, &me.secret)).await.map_err(|e| e.why);
    }
    let bundle = Bundle::collect(&hooks.dir)?;
    let (revision, count) = (bundle.revision(), bundle.files.len());
    let files = bundle.files.into_iter().map(|(path, bytes)| (path, BASE64.encode(bytes))).collect();
    let answer = Answer { nonce: req.nonce, revision, body: Files { files } };
    write_frame(stream, &seal(&answer, &me.secret)).await.map_err(|e| e.why)?;
    info!(to = %req.node, revision = %answer.revision, files = count, "pair.project_served");
    Ok(())
}

/// Where a standby copies from, and how.
#[derive(Clone)]
pub struct Source {
    pub addr: SocketAddr,
    pub me: Member,
    pub tls: Option<Tls>,
}

impl Source {
    /// Ask the active node for `what`; the answer has at most `max` bytes.
    async fn ask<T: DeserializeOwned>(&self, what: &str, max: usize) -> Result<Answer<T>, String> {
        let (peer, me, begun) = (self.addr, &self.me, Instant::now());
        let stream = TcpStream::connect(peer).await.map_err(|e| format!("connect {peer}: {e}"))?;
        let nonce: u64 = rand::random();
        let (pair, node, what) = (me.pair.clone(), me.node.clone(), what.to_string());
        let wanted = match &*what {
            ALARMS => "alarm state",
            NOTHING => "answer",
            _ => "project",
        };
        let request = seal(&Request { v: wire::VERSION, pair, node, nonce, what }, &me.secret);
        let frame = match &self.tls {
            None => exchange(stream, &request, max).await,
            Some(tls) => {
                let frame = exchange(tls.connect(begun, stream).await?, &request, max).await;
                tls.ended(begun, &frame);
                frame
            }
        };
        // a refusal is a closed connection: the read fails
        let frame = frame.map_err(|e| format!("no {wanted} from {peer}: {}", e.why))?;
        let answer: Answer<T> = open(&frame, &me.secret).map_err(|e| e.of("an answer"))?;
        if answer.nonce != nonce {
            return Err("an answer to another request".to_string());
        }
        Ok(answer)
    }

    /// Whether the active node lets this one in: a connection over which nothing is copied.
    pub async fn try_out(&self) -> Result<(), String> {
        let work = self.ask::<Nothing>(NOTHING, REQUEST_MAX);
        tokio::time::timeout(Duration::from_secs(30), work).await.unwrap_or(Err("no answer in time".into())).map(drop)
    }

    /// Fetch the project of the active node, with its revision.
    pub async fn project(&self) -> Result<(String, Bundle), String> {
        let work = async {
            let answer: Answer<Files> = self.ask("", MAX_TOTAL_BYTES * 2).await?;
            let mut files = BTreeMap::new();
            for (path, text) in answer.body.files {
                let bytes = BASE64.decode(text).map_err(|e| format!("{path}: {e}"))?;
                files.insert(path, bytes);
            }
            let bundle = Bundle { files };
            bundle.check_size()?;
            if bundle.revision() != answer.revision {
                return Err("the revision of the project does not match its files".into());
            }
            Ok((answer.revision, bundle))
        };
        tokio::time::timeout(Duration::from_secs(60), work).await.unwrap_or(Err("the transfer timed out".into()))
    }

    /// Fetch the alarm state of the active node, with its revision.
    pub async fn alarms(&self) -> Result<(String, AlarmRecords), String> {
        let work = async {
            let answer: Answer<Records> = self.ask(ALARMS, MAX_TOTAL_BYTES).await?;
            if alarm_revision(&answer.body.records) != answer.revision {
                return Err("the revision of the alarm state does not match its records".to_string());
            }
            Ok((answer.revision, answer.body.records))
        };
        tokio::time::timeout(Duration::from_secs(30), work).await.unwrap_or(Err("the transfer timed out".into()))
    }
}

/// One request and its answer.
async fn exchange(mut stream: impl Stream, request: &[u8], max: usize) -> Result<Vec<u8>, Broken> {
    write_frame(&mut stream, request).await?;
    read_frame(&mut stream, max).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("opentag-projsync-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    const NODE: &str = "instance: n1\nmqtt: {host: 127.0.0.1, port: 1}\n";
    const PROJECT_OK: &str = r#"{"version":2,"revision":1,"name":"p","channels":[{"name":"S","devices":[{"id":"S/D","channel":"S","name":"D","driver":"simulator","host":"sim","port":0,"scan_ms":100,"min_scan_ms":100,"tags":[{"name":"N","address":"COUNTER","dtype":"int32"}]}]}]}"#;

    fn project_dir(tag: &str, project: &str) -> PathBuf {
        let d = dir(tag);
        std::fs::write(d.join("node.yaml"), NODE).unwrap();
        std::fs::write(d.join("project.json"), project).unwrap();
        d
    }

    #[test]
    fn only_the_files_of_a_project_inside_the_directory_are_copied() {
        for ok in ["project.json", "scripts/a.js", "scripts/sub/b.js"] {
            assert!(is_project_path(ok), "{ok}");
        }
        for bad in [
            "node.yaml",
            "../project.json",
            "scripts/../node.yaml",
            "scripts/",
            "/etc/passwd",
            "scripts//a.js",
            "scripts/.hidden",
            "audit.jsonl",
            "data/saf.sqlite",
            "scripts/a\\b",
            "scripts/C:x",
        ] {
            assert!(!is_project_path(bad), "{bad}");
        }
    }

    #[test]
    fn the_revision_follows_the_project_and_not_the_node() {
        let a = project_dir("rev-a", PROJECT_OK);
        let b = project_dir("rev-b", PROJECT_OK);
        std::fs::write(b.join("node.yaml"), "instance: other\nmqtt: {host: 192.0.2.1, port: 1}\n").unwrap();
        let (ba, bb) = (Bundle::collect(&a).unwrap(), Bundle::collect(&b).unwrap());
        assert_eq!(ba.revision(), bb.revision(), "node.yaml is not part of the project");
        std::fs::create_dir_all(b.join("scripts")).unwrap();
        std::fs::write(b.join("scripts/x.js"), "export default () => null").unwrap();
        let bc = Bundle::collect(&b).unwrap();
        assert_ne!(ba.revision(), bc.revision(), "a script is");
        assert_eq!(bc.files.keys().collect::<Vec<_>>(), ["project.json", "scripts/x.js"]);
        let cache = RevisionCache::default();
        assert_eq!(cache.revision(&b), Some(bc.revision()));
        std::fs::write(b.join("scripts/x.js"), "export default () => 1").unwrap();
        assert_ne!(cache.revision(&b), Some(bc.revision()), "the cache sees a changed file");
        assert_eq!(cache.revision(&dir("rev-empty")), None);
    }

    #[test]
    fn a_bundle_is_validated_with_this_nodes_own_files_and_a_bad_one_is_refused_before_it_is_written() {
        let node = project_dir("val", PROJECT_OK);
        let good = Bundle::collect(&project_dir("val-src", &PROJECT_OK.replace("\"N\"", "\"M\""))).unwrap();
        assert!(good.validate(&node).is_ok());
        let bad = Bundle {
            files: BTreeMap::from([("project.json".to_string(), b"{\"version\":2,\"channels\":\"no\"}".to_vec())]),
        };
        let e = bad.validate(&node).unwrap_err();
        assert!(e.contains("project.json"), "{e}");
        // the running project was not touched by a refused bundle
        assert_eq!(opentag_core::config::store::text(&node, "project.json").unwrap(), PROJECT_OK);
        // a path that leaves the directory is refused outright
        let evil = Bundle {
            files: BTreeMap::from([
                ("project.json".to_string(), PROJECT_OK.as_bytes().to_vec()),
                ("../node.yaml".to_string(), b"x".to_vec()),
            ]),
        };
        assert!(evil.validate(&node).unwrap_err().contains("not a file of a project"));
    }

    #[test]
    fn applying_replaces_the_project_keeps_the_old_one_and_removes_scripts_the_active_node_dropped() {
        let node = project_dir("apply", PROJECT_OK);
        std::fs::create_dir_all(node.join("scripts")).unwrap();
        std::fs::write(node.join("scripts/old.js"), "old").unwrap();
        std::fs::write(node.join("scripts/keep.js"), "keep").unwrap();
        let new_project = PROJECT_OK.replace("\"N\"", "\"M\"");
        let b = Bundle {
            files: BTreeMap::from([
                ("project.json".to_string(), new_project.clone().into_bytes()),
                ("scripts/keep.js".to_string(), b"kept, changed".to_vec()),
                ("scripts/new.js".to_string(), b"new".to_vec()),
            ]),
        };
        b.apply(&node).unwrap();
        let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        assert_eq!(store::project(&node).unwrap(), json(&new_project));
        let before = store::versions(&node, None, 10).unwrap()[1].id;
        assert_eq!(store::documents(&node, before).unwrap().1.project, Some(json(PROJECT_OK)), "it can be had back");
        assert!(!node.join("scripts/old.js").exists());
        assert_eq!(std::fs::read_to_string(node.join("scripts/keep.js")).unwrap(), "kept, changed");
        assert!(node.join("scripts/new.js").exists());
        assert_eq!(store::node_text(&node).unwrap(), NODE, "the node's own settings are never touched");
        let now = Bundle::collect(&node).unwrap();
        assert_eq!(now.files.keys().collect::<Vec<_>>(), ["project.json", "scripts/keep.js", "scripts/new.js"]);
    }

    fn member(secret: &str, pair: &str, node: &str) -> Member {
        Member { pair: pair.into(), node: node.into(), secret: secret.as_bytes().to_vec() }
    }

    fn from(addr: SocketAddr, me: Member) -> Source {
        Source { addr, me, tls: None }
    }

    fn of_the_active_node(dir: &Path) -> SyncHooks {
        let apply: ApplyProject = Arc::new(|_| Box::pin(async { Err("only the standby copies".to_string()) }));
        SyncHooks { dir: dir.to_path_buf(), apply, alarms: None }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_accept_that_failed_does_not_end_the_service() {
        use std::os::fd::AsFd;
        // a socket that does not listen: every accept fails
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let same = std::net::TcpListener::from(socket.as_fd().try_clone_to_owned().unwrap());
        let addr = same.local_addr().unwrap();
        let (_role, now) = watch::channel(RoleInfo { role: Role::Active, epoch: 1 });
        let hooks = of_the_active_node(&project_dir("accept", PROJECT_OK));
        let server =
            tokio::spawn(serve(TcpListener::from_std(same).unwrap(), member("secret", "p", "a"), None, hooks, now));
        let standby = from(addr, member("secret", "p", "b"));
        for _ in 0..2 {
            assert!(standby.project().await.unwrap_err().contains("connect"));
        }
        assert!(!server.is_finished());
        server.abort();
    }

    #[tokio::test]
    async fn the_standby_pulls_the_project_only_from_an_active_node_and_only_with_the_pairs_secret() {
        let active = project_dir("wire", PROJECT_OK);
        std::fs::create_dir_all(active.join("scripts")).unwrap();
        std::fs::write(active.join("scripts/s.js"), "export default () => 1").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (role, now) = watch::channel(RoleInfo { role: Role::Active, epoch: 1 });
        let records =
            vec![serde_json::json!({"key": "a:hi", "state": "acknowledged"}), serde_json::json!({"key": "b:lo"})];
        let snapshot = records.clone();
        let hooks = SyncHooks {
            alarms: Some(AlarmHooks { snapshot: Arc::new(move || snapshot.clone()), apply: Arc::new(|_| Ok(())) }),
            ..of_the_active_node(&active)
        };
        let standby = from(addr, member("secret", "p", "b"));
        let server = tokio::spawn(serve(listener, member("secret", "p", "a"), None, hooks, now));
        let (rev, bundle) = standby.project().await.unwrap();
        assert_eq!(bundle, Bundle::collect(&active).unwrap());
        assert_eq!(rev, bundle.revision());
        // the wrong secret, the wrong pair, and a node that is not active get nothing
        assert!(from(addr, member("other", "p", "b")).project().await.is_err());
        assert!(from(addr, member("secret", "q", "b")).project().await.is_err());
        // the alarm state: the same rules, and a revision that does not depend on the order of the records
        let (rev, got) = standby.alarms().await.unwrap();
        assert_eq!(got, records);
        let mut reversed = records.clone();
        reversed.reverse();
        assert_eq!(rev, alarm_revision(&reversed));
        assert_ne!(rev, alarm_revision(&records[..1]));
        assert!(from(addr, member("other", "p", "b")).alarms().await.is_err());
        role.send(RoleInfo { role: Role::Standby, epoch: 1 }).unwrap();
        let e = standby.project().await.unwrap_err();
        assert!(e.contains("no project"), "{e}");
        assert!(standby.alarms().await.unwrap_err().contains("no alarm state"));
        server.abort();
    }

    #[test]
    fn a_revision_is_fetched_once_and_one_that_was_refused_only_after_a_while() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut mirror = Mirror::new(Duration::from_secs(30));
        assert!(!mirror.begin(None, at(0)), "the active node names no revision");
        assert!(mirror.begin(Some("r1"), at(0)));
        assert!(!mirror.begin(Some("r1"), at(1)), "the copy is under way");
        mirror.end(&Ok("r1".into()), at(2));
        assert_eq!(mirror.ours.as_deref(), Some("r1"));
        assert!(!mirror.begin(Some("r1"), at(3)), "this node has it");
        // a project that does not load here
        assert!(mirror.begin(Some("r2"), at(4)));
        mirror.end(&Err("does not load".into()), at(5));
        assert_eq!(mirror.ours.as_deref(), Some("r1"));
        assert!(!mirror.begin(Some("r2"), at(35)), "not again at once");
        assert!(mirror.begin(Some("r3"), at(35)), "another revision may load");
        mirror.end(&Err("nor does this".into()), at(36));
        assert!(mirror.begin(Some("r3"), at(67)));
    }
}
