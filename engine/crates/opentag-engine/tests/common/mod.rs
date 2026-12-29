//! Shared by the end-to-end tests: a real `opentag-engine run` on a project written to a temp directory, with an admin `ada`,
//! operators `olga` and `omar` and a viewer `vera`, driven over plain HTTP. Each signs in at their first request and keeps the session
//! until the engine starts again.
#![allow(dead_code, unused_imports)] // each test file uses part of it

pub mod brokers;
pub mod minibroker;
pub mod modbus;
#[cfg(unix)]
pub mod mosquitto;
#[cfg(unix)]
pub mod opcua;
pub mod pair;
pub mod stream_tables;

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use opentag_core::accounts::{Accounts, By, Cost, NewAccount, Place, USERS_FILE};
use opentag_core::config::{ManageUsers, Role};
use opentag_core::time::Timestamp;
use serde_json::{json, Value};

pub use opentag_testkit::wait::until;

pub const ENGINE: &str = env!("CARGO_BIN_EXE_opentag-engine");

/// Give the node this `project.json` or `node.yaml`: the file while it has files, a new version once it has its database.
pub fn put(dir: &Path, name: &str, text: impl AsRef<str>) {
    use opentag_core::config::store;
    if store::is_there(dir) {
        drop(store::import(dir, name, text.as_ref(), &store::system("test")).unwrap());
    } else {
        std::fs::write(dir.join(name), text.as_ref()).unwrap();
    }
}

/// A port for a program that is started in a moment: free over TCP and UDP (a node of a pair listens on one number over both), and given
/// to nobody else in this process. It is below the numbers that a system chooses by itself, from 32768 on Linux and from 49152 on
/// Windows: one of those goes now and then to another socket before the program has it, or is held by a connection that has ended.
pub fn free_port() -> u16 {
    const NUMBERS: Range<u32> = 21_000..32_000;
    static GIVEN: AtomicU32 = AtomicU32::new(0);
    // the tests of two files that run at the same time begin at different places
    let first = std::process::id() % 220 * 50;
    let is_free =
        |port: &u16| TcpListener::bind(("127.0.0.1", *port)).is_ok() && UdpSocket::bind(("127.0.0.1", *port)).is_ok();
    let next = || (first + GIVEN.fetch_add(1, Ordering::Relaxed)) % NUMBERS.len() as u32 + NUMBERS.start;
    (0..NUMBERS.len()).map(|_| next() as u16).find(is_free).expect("a free port")
}

pub struct Node {
    pub dir: PathBuf,
    pub port: u16,
    pub child: Option<Child>,
    name: String,
    /// environment variables the engine is started with
    env: Vec<(String, String)>,
    /// what starts the engine, before its path: `taskset -c 0,1`
    launcher: Vec<String>,
    /// who is signed in, and their session
    sessions: Mutex<HashMap<String, String>>,
}

/// The password of anybody here.
pub fn password(name: &str) -> String {
    format!("secret-of-{name}")
}

/// Puts the four people into `users.json` of this directory. Their passwords are hashed cheaply: the engine takes the cost of a hash
/// out of the hash.
pub fn make_people(cfg: &Path) {
    static USERS: OnceLock<String> = OnceLock::new();
    let users = USERS.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("opentag-e2e-people-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let accounts = Accounts::open(Place::new(&dir, None), ManageUsers::Api, Cost::FOR_TESTS);
        for (name, role) in
            [("ada", Role::Admin), ("olga", Role::Operator), ("omar", Role::Operator), ("vera", Role::Viewer)]
        {
            let new = NewAccount { name: name.into(), role, password: password(name), change_password: Some(false) };
            accounts.create(&By::Desktop { via: "test" }, &new, &|_, _| Ok(())).unwrap();
        }
        let users = std::fs::read_to_string(dir.join(USERS_FILE)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        users
    });
    std::fs::write(cfg.join(USERS_FILE), users).unwrap();
}

impl Node {
    /// The directory, config and accounts, without starting the engine.
    pub fn prepare(name: &str, project: Value, writes_enabled: bool) -> Node {
        let dir = std::env::temp_dir().join(format!("opentag-e2e-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("cfg")).unwrap();
        std::fs::write(dir.join("cfg/project.json"), project.to_string()).unwrap();
        let port = free_port();
        let audit = dir.join("audit.jsonl");
        let instance = format!("e2e-{}-{name}", std::process::id());
        std::fs::write(
            dir.join("cfg/node.yaml"),
            format!(
                "instance: {instance}\nmqtt: {{host: 127.0.0.1, port: 1, client_id: e2e}}\nsaf: {{path: {saf}}}\napi:\n  bind: 127.0.0.1\n  port: {port}\n  audit_log: {audit}\nwrites:\n  enabled: {writes_enabled}\n  interfaces: [rest]\n",
                saf = dir.join("saf.sqlite").display(),
                audit = audit.display()
            ),
        )
        .unwrap();
        make_people(&dir.join("cfg"));
        Node {
            dir,
            port,
            child: None,
            name: name.to_string(),
            env: Vec::new(),
            launcher: Vec::new(),
            sessions: Mutex::default(),
        }
    }

    /// A node with these channels as its project and a `node.yaml` that says nothing about writes. Not started.
    pub fn prepare_channels(name: &str, channels: Value) -> Node {
        let project = json!({"version": 2, "revision": 1, "name": "x", "channels": channels});
        let n = Node::prepare(name, project, false);
        n.cut_yaml("writes");
        n
    }

    /// A node whose configuration was made by `opentag-engine init` (a project v2 without channels), with the test's
    /// API settings in `node.yaml` and its people. Not started.
    pub fn from_init(name: &str) -> Node {
        let n = Node::prepare(name, json!({}), false);
        let cfg = n.dir.join("cfg");
        let node_yaml = opentag_core::config::store::text(&cfg, "node.yaml").unwrap();
        std::fs::remove_file(cfg.join("project.json")).unwrap();
        std::fs::remove_file(cfg.join("node.yaml")).unwrap();
        let out = Command::new(ENGINE)
            .args(["init", "--config"])
            .arg(&cfg)
            .args(["--instance", &format!("e2e-{}-{name}", std::process::id())])
            .output()
            .unwrap();
        assert!(out.status.success(), "init: {}", String::from_utf8_lossy(&out.stderr));
        // what init wrote is what the engine runs on; only the test's API settings replace its node.yaml
        assert!(opentag_core::config::store::text(&cfg, "node.yaml").unwrap().contains("audit_log: data/audit.jsonl"));
        put(&cfg, "node.yaml", node_yaml);
        n
    }

    /// The versions of the configuration, the newest first.
    pub fn versions(&self) -> Vec<opentag_core::config::store::Version> {
        opentag_core::config::store::versions(&self.dir.join("cfg"), None, 100).unwrap()
    }

    /// Change the text of `node.yaml`: before [`Node::start`], or before a reload.
    pub fn edit_yaml(&self, edit: impl FnOnce(String) -> String) {
        let cfg = self.dir.join("cfg");
        put(&cfg, "node.yaml", edit(opentag_core::config::store::text(&cfg, "node.yaml").unwrap()));
    }

    /// Put these sections at the end of `node.yaml`.
    pub fn add_yaml(&self, sections: &str) {
        self.edit_yaml(|text| text + sections);
    }

    /// Put `new` in the place of `old`, which has to be in `node.yaml`.
    pub fn change_yaml(&self, old: &str, new: &str) {
        self.edit_yaml(|text| {
            assert!(text.contains(old), "{old:?} is not in node.yaml: {text}");
            text.replace(old, new)
        });
    }

    /// Take the section out of `node.yaml` with everything after it (`writes` is the last one that [`Node::prepare`] makes).
    pub fn cut_yaml(&self, section: &str) {
        let start = format!("{section}:");
        self.edit_yaml(|text| text.lines().take_while(|l| !l.starts_with(&start)).map(|l| format!("{l}\n")).collect());
    }

    /// An environment variable for the engine (a secret a device names, D-360); set before [`Node::start`].
    pub fn set_env(&mut self, name: &str, value: &str) {
        self.env.push((name.to_string(), value.to_string()));
    }

    /// Start the engine through this program, which has to end up as the engine (`exec`); set before [`Node::start`].
    pub fn start_through(&mut self, launcher: &[&str]) {
        self.launcher = launcher.iter().map(|s| s.to_string()).collect();
    }

    /// [`Node::prepare`] and start it.
    pub fn with_project(name: &str, project: Value, writes_enabled: bool) -> Node {
        let mut n = Node::prepare(name, project, writes_enabled);
        n.start();
        n
    }

    /// Start the engine and wait until it answers `/health/ready`. The API port was free a moment ago, but another test process
    /// on the machine may have taken it since: an engine that exits at once (the port is in use, D-079) is started again on
    /// a new port, so a busy machine cannot make a test talk to somebody else's engine or fail on a lost race.
    pub fn start(&mut self) {
        self.sessions.lock().unwrap().clear();
        let said = self.dir.join("stderr.txt");
        for attempt in 0..6 {
            let mut command = match self.launcher.split_first() {
                Some((program, args)) => {
                    let mut command = Command::new(program);
                    command.args(args).arg(ENGINE);
                    command
                }
                None => Command::new(ENGINE),
            };
            let mut child = command
                .args(["run", "--config"])
                .arg(self.dir.join("cfg"))
                .arg("--log-file")
                .arg(self.dir.join("engine.log"))
                .current_dir(&self.dir)
                .envs(self.env.iter().map(|(k, v)| (k, v)))
                .stdout(Stdio::null())
                // OPENTAG_E2E_STDERR=1 shows what an engine says that does not come as far as its log
                .stderr(if std::env::var_os("OPENTAG_E2E_STDERR").is_some() {
                    Stdio::inherit()
                } else {
                    File::create(&said).unwrap().into()
                })
                .spawn()
                .expect("start opentag-engine");
            let t0 = Instant::now();
            loop {
                if child.try_wait().ok().flatten().is_some() {
                    break; // it exited: the port was taken
                }
                // ready, and ours: the `instance` of /health is unique to this node (another engine that has the port is not)
                if let Ok((200, _)) = self.try_http("GET", "/health/ready", None, &[], None) {
                    if self.health()["instance"] == format!("e2e-{}-{}", std::process::id(), self.name) {
                        self.child = Some(child);
                        return;
                    }
                }
                assert!(t0.elapsed() < Duration::from_secs(90), "the engine did not become ready");
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(
                attempt < 5,
                "the engine keeps exiting at start-up: {}",
                std::fs::read_to_string(&said).unwrap_or_default().lines().last().unwrap_or_default()
            );
            self.new_port();
        }
    }

    /// Give the API another free port (written into `node.yaml`).
    fn new_port(&mut self) {
        let old = format!("  port: {}\n", self.port);
        self.port = free_port();
        self.change_yaml(&old, &format!("  port: {}\n", self.port));
    }

    /// Kill it: a crash.
    pub fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// Send the engine a signal (`STOP`, `CONT`).
    #[cfg(unix)]
    pub fn signal(&self, signal: &str) {
        let pid = self.child.as_ref().expect("a running node").id();
        assert!(Command::new("kill").args([&format!("-{signal}"), &pid.to_string()]).status().unwrap().success());
    }

    /// SIGTERM, as a service manager stops the engine, and wait for it to be gone.
    #[cfg(unix)]
    pub fn terminate(&mut self) {
        self.signal("TERM");
        let mut child = self.child.take().expect("a running node");
        until("the engine to stop on SIGTERM", 30, || child.try_wait().unwrap().is_some());
    }

    /// `opentag-engine ARGS --config` with this node's configuration: its exit code and all it said.
    pub fn cli(&self, args: &[&str]) -> (i32, String) {
        let out = Command::new(ENGINE)
            .args(args)
            .arg("--config")
            .arg(self.dir.join("cfg"))
            .current_dir(&self.dir)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .output()
            .unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        (out.status.code().expect("it ended by itself"), text)
    }

    /// The session of `who`, who is signed in now if they were not yet.
    pub fn session(&self, who: &str) -> std::io::Result<String> {
        let known = self.sessions.lock().unwrap().get(who).cloned();
        if let Some(session) = known {
            return Ok(session);
        }
        let login = json!({"name": who, "password": password(who)});
        let (code, signed_in) = self.try_http("POST", "/api/v1/login", None, &[], Some(&login))?;
        assert_eq!(code, 200, "{who} cannot sign in: {signed_in}");
        let session = signed_in["session"].as_str().expect("a session").to_string();
        self.sessions.lock().unwrap().insert(who.to_string(), session.clone());
        Ok(session)
    }

    /// The next request of `who` signs in again.
    pub fn forget_session(&self, who: &str) {
        self.sessions.lock().unwrap().remove(who);
    }

    pub fn try_http(
        &self,
        method: &str,
        path: &str,
        who: Option<&str>,
        headers: &[(&str, String)],
        body: Option<&Value>,
    ) -> std::io::Result<(u16, Value)> {
        let (status, text) = self.try_text(method, path, who, headers, body)?;
        // a chunked body: take the JSON between the first '{' or '[' and the last '}' or ']'
        let start = text.find(['{', '[']).unwrap_or(0);
        let end = text.rfind(['}', ']']).map_or(text.len(), |e| e + 1);
        Ok((status, serde_json::from_str(&text[start..end]).unwrap_or(Value::Null)))
    }

    /// The body as it came: with the lengths of its chunks when it is chunked.
    fn try_text(
        &self,
        method: &str,
        path: &str,
        who: Option<&str>,
        headers: &[(&str, String)],
        body: Option<&Value>,
    ) -> std::io::Result<(u16, String)> {
        let session = who.map(|who| self.session(who)).transpose()?;
        let mut s = TcpStream::connect(("127.0.0.1", self.port))?;
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
        if let Some(session) = session {
            req.push_str(&format!("X-OpenTag-Session: {session}\r\n"));
        }
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()));
        s.write_all(req.as_bytes())?;
        let mut raw = String::new();
        s.read_to_string(&mut raw)?;
        let status = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
        Ok((status, raw.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default()))
    }

    pub fn http(&self, method: &str, path: &str, who: &str, body: Option<&Value>) -> (u16, Value) {
        self.try_http(method, path, Some(who), &[], body).expect("http")
    }

    /// Try the connection `name` as it is saved: does it work, and what does the node say of it?
    pub fn try_connection(&self, name: &str) -> (bool, String) {
        let saved = self.http("GET", &format!("/api/v1/connections/{name}"), "ada", None).1;
        let mut body = saved["settings"].clone();
        body["name"] = json!(name);
        let (code, answer) = self.http("POST", "/api/v1/connections/_test", "ada", Some(&body));
        assert_eq!(code, 200, "{body}: {answer}");
        (answer["ok"] == json!(true), answer["message"].as_str().unwrap().to_string())
    }

    /// What a viewer reads there; the test fails when it is refused.
    pub fn get(&self, path: &str) -> Value {
        let (code, body) = self.http("GET", path, "vera", None);
        assert_eq!(code, 200, "{path}: {body}");
        body
    }

    /// `GET /health`; null while the node does not answer.
    pub fn health(&self) -> Value {
        self.try_http("GET", "/health", None, &[], None).map(|(_, v)| v).unwrap_or(Value::Null)
    }

    /// `GET /metrics`.
    pub fn metrics(&self) -> String {
        self.try_text("GET", "/metrics", Some("vera"), &[], None).expect("http").1
    }

    /// The last 500 entries of the event log.
    pub fn events(&self) -> Vec<Value> {
        self.get("/api/v1/events?limit=500")["items"].as_array().cloned().unwrap_or_default()
    }

    /// The revision a change of the project is made against.
    pub fn revision(&self) -> String {
        self.get("/api/v1/project/status")["revision"].as_str().expect("a revision").to_string()
    }

    /// A change of the project by the admin, made against the revision it has now.
    pub fn change(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        self.change_from(&self.revision(), method, path, body)
    }

    /// A change of the project by the admin, made against this revision.
    pub fn change_from(&self, revision: &str, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        self.try_http(method, path, Some("ada"), &[("If-Match", format!("\"{revision}\""))], body).expect("http")
    }

    /// A write request with a fresh Idempotency-Key and the current Date.
    pub fn request(&self, who: &str, key: &str, device: &str, tag: &str, value: Value) -> (u16, Value) {
        let date = Timestamp::now().strftime("%a, %d %b %Y %H:%M:%S GMT").unwrap();
        self.try_http(
            "POST",
            "/api/v1/writes/request",
            Some(who),
            &[("Idempotency-Key", key.to_string()), ("Date", date)],
            Some(&json!({"device": device, "tag": tag, "value": value})),
        )
        .expect("http")
    }

    pub fn value(&self, device: &str, tag: &str) -> Value {
        let path = format!("/api/v1/devices/{}/values", device.replace(' ', "%20").replace('/', "%2F"));
        self.http("GET", &path, "vera", None).1[tag]["value"].clone()
    }

    /// All that is in the engine's log.
    pub fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("engine.log")).unwrap_or_default()
    }

    /// The lines of the engine's log with this event.
    pub fn logged(&self, event: &str) -> Vec<Value> {
        let log = self.log();
        let lines = log.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok());
        lines.filter(|line| line["event"] == event).collect()
    }

    /// The entries of the audit log, but not the sign-ins, which are in there whenever somebody asks for something first.
    pub fn audit_lines(&self) -> Vec<Value> {
        self.all_audit_lines().into_iter().filter(|line| line["action"] != "session.login").collect()
    }

    pub fn all_audit_lines(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.join("audit.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    pub fn audit_verify(&self) -> bool {
        Command::new(ENGINE)
            .args(["audit-verify", "--file"])
            .arg(self.dir.join("audit.jsonl"))
            .status()
            .unwrap()
            .success()
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
