//! Project synchronisation of a pair (RFC 0003 §8, phase R3): the standby **pulls** the project of the active node.
//!
//! What is copied is the **project** and nothing a node owns: `project.json` and the files it names (`scripts/`). Never
//! `node.yaml` (hosts, secrets, outbox paths, the pair's own settings differ by design). A bundle is checked before it is
//! written: it is staged next to this node's own `node.yaml` and loaded by the ordinary loader, so a project that does
//! not load here never replaces the one that runs.
//!
//! Over the wire (TCP, the redundancy port): a signed request (HMAC-SHA256 under the pair's secret, a nonce), and a
//! signed answer with the same nonce: `u32` length, JSON `{nonce, revision, files: {path: base64}}`, a newline, the hex
//! MAC. Only the active node answers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{info, warn};

use crate::witness::{sign, verify};

const PROJECT: &str = "project.json";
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
        files.insert(PROJECT.to_string(), read(&dir.join(PROJECT))?);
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

    /// 16 hex digits over every path and byte: two nodes with the same project have the same revision.
    pub fn revision(&self) -> String {
        let mut h = Sha256::new();
        for (p, b) in &self.files {
            h.update((p.len() as u64).to_be_bytes());
            h.update(p.as_bytes());
            h.update((b.len() as u64).to_be_bytes());
            h.update(b);
        }
        h.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect()
    }

    /// Stage the bundle beside this node's own `node.yaml` and load it with the ordinary loader.
    pub fn validate(&self, config_dir: &Path) -> Result<(), String> {
        self.check_size()?;
        let stage =
            std::env::temp_dir().join(format!("opencap-projsync-{}-{}", std::process::id(), rand::random::<u32>()));
        let result = (|| {
            std::fs::create_dir_all(&stage).map_err(|e| e.to_string())?;
            let node = config_dir.join("node.yaml");
            std::fs::copy(&node, stage.join("node.yaml")).map_err(|e| format!("{}: {e}", node.display()))?;
            self.write_into(&stage)?;
            opencap_core::config::load_config(&stage).map(|_| ()).map_err(|e| e.to_string())
        })();
        let _ = std::fs::remove_dir_all(&stage);
        result
    }

    fn write_into(&self, dir: &Path) -> Result<(), String> {
        for (rel, bytes) in &self.files {
            let path = dir.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
            }
            let tmp = path.with_extension(format!("sync-{}", std::process::id()));
            std::fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
            std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        Ok(())
    }

    /// Replace this node's project with the bundle: the previous `project.json` is kept as `project.json.pre-sync`, a
    /// script the active node no longer has is removed. Validate first.
    pub fn apply(&self, dir: &Path) -> Result<(), String> {
        let current = dir.join(PROJECT);
        if let Ok(old) = std::fs::read(&current) {
            if self.files.get(PROJECT) != Some(&old) {
                let _ = std::fs::write(dir.join("project.json.pre-sync"), old);
            }
        }
        self.write_into(dir)?;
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

/// Path, modification time and size of each file of a project.
type Stamp = Vec<(PathBuf, SystemTime, u64)>;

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
        out
    }

    /// `None` when the directory holds no project.
    pub fn revision(&self, dir: &Path) -> Option<String> {
        let stamp = Self::stamp(dir);
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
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

// ----------------------------------------------------------------------------------------------------- the wire

#[derive(Serialize, Deserialize)]
struct Request {
    v: u8,
    pair: String,
    node: String,
    nonce: u64,
    /// `project` (the default) or `alarms` (the alarm state, RFC 0003 phase R5).
    #[serde(default)]
    what: String,
}

#[derive(Serialize, Deserialize)]
struct AlarmAnswer {
    nonce: u64,
    revision: String,
    records: Vec<serde_json::Value>,
}

/// The alarm state of the active node, or `None` while this node is not the active one.
pub type AlarmProvider = Arc<dyn Fn() -> Option<Vec<serde_json::Value>> + Send + Sync>;

/// A revision of an alarm state: 16 hex digits over the records in the order of their keys.
pub fn alarm_revision(records: &[serde_json::Value]) -> String {
    let mut keyed: Vec<(&str, String)> =
        records.iter().map(|r| (r["key"].as_str().unwrap_or(""), r.to_string())).collect();
    keyed.sort();
    let mut h = Sha256::new();
    for (_, text) in keyed {
        h.update((text.len() as u64).to_be_bytes());
        h.update(text.as_bytes());
    }
    h.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect()
}

#[derive(Serialize, Deserialize)]
struct Answer {
    nonce: u64,
    revision: String,
    files: BTreeMap<String, String>,
}

async fn read_frame(s: &mut TcpStream, max: usize) -> Result<Vec<u8>, String> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len).await.map_err(|e| e.to_string())?;
    let n = u32::from_be_bytes(len) as usize;
    if n > max {
        return Err(format!("a frame of {n} bytes, more than {max}"));
    }
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf).await.map_err(|e| e.to_string())?;
    Ok(buf)
}

async fn write_frame(s: &mut TcpStream, body: &[u8]) -> Result<(), String> {
    s.write_all(&(body.len() as u32).to_be_bytes()).await.map_err(|e| e.to_string())?;
    s.write_all(body).await.map_err(|e| e.to_string())?;
    s.flush().await.map_err(|e| e.to_string())
}

/// What the active node serves: the project, or `None` while this node is not the active one.
pub type Provider = Arc<dyn Fn() -> Option<Bundle> + Send + Sync>;

/// Answer the standby's requests on `listener` until the task is dropped.
pub async fn serve(
    listener: TcpListener,
    secret: Vec<u8>,
    pair: String,
    provider: Provider,
    alarms: Option<AlarmProvider>,
) {
    loop {
        let Ok((mut s, from)) = listener.accept().await else { return };
        let (secret, pair, provider, alarms) = (secret.clone(), pair.clone(), provider.clone(), alarms.clone());
        tokio::spawn(async move {
            let work = async {
                let frame = read_frame(&mut s, REQUEST_MAX).await?;
                let body = verify(&frame, &secret).ok_or("a request that is not signed with the pair's secret")?;
                let req: Request = serde_json::from_slice(body).map_err(|e| e.to_string())?;
                if req.v != 1 || req.pair != pair {
                    return Err("another pair".to_string());
                }
                if req.what == "alarms" {
                    let Some(records) = alarms.as_ref().and_then(|a| a()) else {
                        return Err("this node is not the active one".to_string());
                    };
                    let answer = AlarmAnswer { nonce: req.nonce, revision: alarm_revision(&records), records };
                    let out = sign(&serde_json::to_vec(&answer).map_err(|e| e.to_string())?, &secret);
                    write_frame(&mut s, &out).await?;
                    return Ok(());
                }
                let Some(bundle) = provider() else {
                    return Err("this node is not the active one".to_string());
                };
                let answer = Answer {
                    nonce: req.nonce,
                    revision: bundle.revision(),
                    files: bundle
                        .files
                        .iter()
                        .map(|(p, b)| (p.clone(), base64::engine::general_purpose::STANDARD.encode(b)))
                        .collect(),
                };
                let out = sign(&serde_json::to_vec(&answer).map_err(|e| e.to_string())?, &secret);
                write_frame(&mut s, &out).await?;
                info!(to = %req.node, revision = %answer.revision, files = answer.files.len(), "pair.project_served");
                Ok::<(), String>(())
            };
            if let Err(e) = tokio::time::timeout(Duration::from_secs(60), work).await.unwrap_or(Err("timed out".into()))
            {
                warn!(from = %from, error = %e, "pair.project_request_refused");
            }
        });
    }
}

/// Fetch the project of the active node at `peer`.
pub async fn pull(
    peer: std::net::SocketAddr,
    secret: &[u8],
    pair: &str,
    node: &str,
) -> Result<(String, Bundle), String> {
    let work = async {
        let mut s = TcpStream::connect(peer).await.map_err(|e| format!("connect {peer}: {e}"))?;
        let nonce: u64 = rand::random();
        let req = Request { v: 1, pair: pair.into(), node: node.into(), nonce, what: String::new() };
        write_frame(&mut s, &sign(&serde_json::to_vec(&req).map_err(|e| e.to_string())?, secret)).await?;
        // a refusal is a closed connection: the read fails
        let frame =
            read_frame(&mut s, MAX_TOTAL_BYTES * 2).await.map_err(|e| format!("no project from {peer}: {e}"))?;
        let body = verify(&frame, secret).ok_or("an answer that is not signed with the pair's secret")?;
        let answer: Answer = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        if answer.nonce != nonce {
            return Err("an answer to another request".to_string());
        }
        let mut files = BTreeMap::new();
        for (p, b64) in answer.files {
            let bytes = base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| format!("{p}: {e}"))?;
            files.insert(p, bytes);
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

/// Fetch the alarm state of the active node at `peer`.
pub async fn pull_alarms(
    peer: std::net::SocketAddr,
    secret: &[u8],
    pair: &str,
    node: &str,
) -> Result<(String, Vec<serde_json::Value>), String> {
    let work = async {
        let mut s = TcpStream::connect(peer).await.map_err(|e| format!("connect {peer}: {e}"))?;
        let nonce: u64 = rand::random();
        let req = Request { v: 1, pair: pair.into(), node: node.into(), nonce, what: "alarms".into() };
        write_frame(&mut s, &sign(&serde_json::to_vec(&req).map_err(|e| e.to_string())?, secret)).await?;
        let frame =
            read_frame(&mut s, MAX_TOTAL_BYTES).await.map_err(|e| format!("no alarm state from {peer}: {e}"))?;
        let body = verify(&frame, secret).ok_or("an answer that is not signed with the pair's secret")?;
        let answer: AlarmAnswer = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        if answer.nonce != nonce {
            return Err("an answer to another request".to_string());
        }
        if alarm_revision(&answer.records) != answer.revision {
            return Err("the revision of the alarm state does not match its records".to_string());
        }
        Ok((answer.revision, answer.records))
    };
    tokio::time::timeout(Duration::from_secs(30), work).await.unwrap_or(Err("the transfer timed out".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("opencap-projsync-test-{}-{tag}", std::process::id()));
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
        assert_eq!(std::fs::read_to_string(node.join("project.json")).unwrap(), PROJECT_OK);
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
        assert_eq!(std::fs::read_to_string(node.join("project.json")).unwrap(), new_project);
        assert_eq!(std::fs::read_to_string(node.join("project.json.pre-sync")).unwrap(), PROJECT_OK);
        assert!(!node.join("scripts/old.js").exists());
        assert_eq!(std::fs::read_to_string(node.join("scripts/keep.js")).unwrap(), "kept, changed");
        assert!(node.join("scripts/new.js").exists());
        assert!(node.join("node.yaml").exists(), "the node's own file is never touched");
        assert_eq!(Bundle::collect(&node).unwrap(), b);
    }

    #[tokio::test]
    async fn the_standby_pulls_the_project_only_from_an_active_node_and_only_with_the_pairs_secret() {
        let active = project_dir("wire", PROJECT_OK);
        std::fs::create_dir_all(active.join("scripts")).unwrap();
        std::fs::write(active.join("scripts/s.js"), "export default () => 1").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let is_active = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (flag, d) = (is_active.clone(), active.clone());
        let provider: Provider =
            Arc::new(move || flag.load(std::sync::atomic::Ordering::SeqCst).then(|| Bundle::collect(&d).unwrap()));
        let records =
            vec![serde_json::json!({"key": "a:hi", "state": "acknowledged"}), serde_json::json!({"key": "b:lo"})];
        let alarms: AlarmProvider = {
            let (flag, records) = (is_active.clone(), records.clone());
            Arc::new(move || flag.load(std::sync::atomic::Ordering::SeqCst).then(|| records.clone()))
        };
        let server = tokio::spawn(serve(listener, b"secret".to_vec(), "p".into(), provider, Some(alarms)));
        let (rev, bundle) = pull(addr, b"secret", "p", "b").await.unwrap();
        assert_eq!(bundle, Bundle::collect(&active).unwrap());
        assert_eq!(rev, bundle.revision());
        // the wrong secret, the wrong pair, and a node that is not active get nothing
        assert!(pull(addr, b"other", "p", "b").await.is_err());
        assert!(pull(addr, b"secret", "q", "b").await.is_err());
        // the alarm state: the same rules, and a revision that does not depend on the order of the records
        let (rev, got) = pull_alarms(addr, b"secret", "p", "b").await.unwrap();
        assert_eq!(got, records);
        let mut reversed = records.clone();
        reversed.reverse();
        assert_eq!(rev, alarm_revision(&reversed));
        assert_ne!(rev, alarm_revision(&records[..1]));
        assert!(pull_alarms(addr, b"other", "p", "b").await.is_err());
        is_active.store(false, std::sync::atomic::Ordering::SeqCst);
        let e = pull(addr, b"secret", "p", "b").await.unwrap_err();
        assert!(e.contains("no project"), "{e}");
        assert!(pull_alarms(addr, b"secret", "p", "b").await.unwrap_err().contains("no alarm state"));
        server.abort();
    }
}
