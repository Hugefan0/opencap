//! An app in a folder of its own.
#![allow(dead_code)] // each test program uses a part of it

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{env, thread};

use opentag_desktop_core::engine::{Phase, Status};
use opentag_desktop_core::secrets::Memory;
use opentag_desktop_core::{App, NodeState, Paths};
use serde_json::{json, Value};

pub struct Run {
    pub app: App,
    pub dir: tempfile::TempDir,
}

/// `cargo test` builds the examples. `cargo test --test <name>` does not. They are in a folder above this program; how far above
/// depends on the version of Cargo.
pub fn fake_engine() -> PathBuf {
    let name = format!("examples/fake_engine{}", env::consts::EXE_SUFFIX);
    let tests = env::current_exe().unwrap();
    let program = tests.ancestors().map(|folder| folder.join(&name)).find(|program| program.is_file());
    program.expect("first: cargo build -p opentag-desktop-core --examples")
}

/// A free port for an engine that is started again at the same port. The system gives a port of its own choice (port 0) to another
/// program, or to another test of this one, as soon as the engine has stopped. These are below the ones that it chooses from, and no two
/// tests get the same.
pub fn port_to_keep() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let first = 20_000 + (std::process::id() % 9_000) as u16;
    let mut ports = std::iter::from_fn(|| Some(first + NEXT.fetch_add(1, Ordering::Relaxed))).take(1_000);
    ports.find(|port| TcpListener::bind(("127.0.0.1", *port)).is_ok()).expect("a free port")
}

pub fn app_in(dir: &Path, engine: Option<PathBuf>) -> App {
    let paths = Paths { config: dir.join("config"), data: dir.join("data"), config_home: dir.join("home"), engine };
    App::new(paths, Box::<Memory>::default(), || ())
}

impl Run {
    pub fn new(engine: Option<PathBuf>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self { app: app_in(dir.path(), engine), dir }
    }

    /// Do what the page asks for, as it sends it.
    pub fn act(&self, action: Value) -> Result<Option<String>, String> {
        act(&self.app, action)
    }

    /// Add an engine and give back its id.
    pub fn save(&self, name: &str, address: &str, user: &str, password: &str) -> String {
        let node = json!({"name": name, "base_url": address, "user": user, "password": password});
        assert_eq!(self.act(json!({"do": "save", "node": node})), Ok(None));
        self.app.state().nodes.into_iter().find(|node| node.name == name).unwrap().id
    }

    pub fn node(&self, id: &str) -> NodeState {
        self.app.state().nodes.into_iter().find(|node| node.id == id).unwrap()
    }

    pub fn status(&self) -> Status {
        self.app.state().engine.unwrap()
    }

    pub fn until(&self, phase: Phase) -> Status {
        until(&format!("{phase:?}"), || Some(self.status()).filter(|status| status.phase == phase))
    }
}

pub fn act(app: &App, action: Value) -> Result<Option<String>, String> {
    app.act(serde_json::from_value(action).unwrap())
}

/// The app goes, and its engine with it.
impl Drop for Run {
    fn drop(&mut self) {
        self.app.quit();
    }
}

/// Wait for something that happens on another thread.
pub fn until<T>(what: &str, look: impl Fn() -> Option<T>) -> T {
    let since = Instant::now();
    loop {
        if let Some(seen) = look() {
            return seen;
        }
        assert!(since.elapsed() < Duration::from_secs(30), "waited too long: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// A small server that answers as an engine does, and notes what it is asked.
#[derive(Clone)]
pub struct Server {
    pub address: String,
    answers: Arc<Mutex<Vec<Answer>>>,
    asked: Arc<Mutex<Vec<String>>>,
    /// The `Retry-After` of every answer with 429.
    pub wait: Arc<AtomicU64>,
    pub connections: Arc<AtomicUsize>,
}

/// What was asked for, the status and the body. A question is the path, or the path, a space and who asks: the session, or for a
/// login `name:password`. The one with who asks goes first; whatever is not in the list is a 401. The status [`SILENT`] is no answer.
type Answer = (String, u16, String);
pub const SILENT: u16 = 0;

pub fn serve(answers: &[(&str, u16, &str)]) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = Server {
        address: format!("http://{}", listener.local_addr().unwrap()),
        answers: Arc::default(),
        asked: Arc::default(),
        wait: Arc::default(),
        connections: Arc::default(),
    };
    for (question, status, body) in answers {
        server.now(question, *status, body);
    }
    let serves = server.clone();
    thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            serves.connections.fetch_add(1, Ordering::SeqCst);
            let server = serves.clone();
            thread::spawn(move || while server.answer(&stream).is_some() {});
        }
    });
    server
}

impl Server {
    /// From now on this is the answer.
    pub fn now(&self, question: &str, status: u16, body: &str) {
        let mut answers = self.answers.lock().unwrap();
        answers.retain(|(known, ..)| known != question);
        answers.push((question.to_owned(), status, body.to_owned()));
    }

    /// What it was asked since the last look.
    pub fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.asked.lock().unwrap())
    }

    /// Who tried to sign in since the last look.
    pub fn logins(&self) -> Vec<String> {
        self.asked().iter().filter_map(|asked| asked.strip_prefix("/api/v1/login ").map(str::to_owned)).collect()
    }

    fn answer(&self, stream: &TcpStream) -> Option<()> {
        let mut reader = BufReader::new(stream);
        let head: Vec<_> = reader.by_ref().lines().map_while(Result::ok).take_while(|line| !line.is_empty()).collect();
        let path = head.first()?.split(' ').nth(1)?.to_owned();
        let header = |name: &str| {
            let mut fields = head.iter().filter_map(|line| line.split_once(": "));
            fields.find(|(known, _)| known.eq_ignore_ascii_case(name)).map(|(_, value)| value.to_owned())
        };
        let length = header("content-length");
        let mut body = vec![0; length.map_or(0, |length| length.parse().unwrap())];
        reader.read_exact(&mut body).ok()?;
        let body: Value = serde_json::from_slice(&body).unwrap_or_default();
        let login = || Some(format!("{}:{}", body["name"].as_str()?, body["password"].as_str()?));
        let question = match login().or_else(|| header("x-opentag-session")) {
            Some(who) => format!("{path} {who}"),
            None => path.clone(),
        };
        self.asked.lock().unwrap().push(question.clone());
        let found = |question: &str| self.answers.lock().unwrap().iter().find(|(known, ..)| known == question).cloned();
        let (_, status, body) = found(&question).or_else(|| found(&path)).unwrap_or((question, 401, "{}".into()));
        if status == SILENT {
            loop {
                thread::park(); // until the test ends
            }
        }
        let wait = if status == 429 {
            format!("Retry-After: {}\r\n", self.wait.load(Ordering::SeqCst))
        } else {
            String::new()
        };
        let length = body.len();
        let head = format!("HTTP/1.1 {status} X\r\nLocation: /health\r\n{wait}Content-Length: {length}\r\n\r\n");
        (&*stream).write_all((head + &body).as_bytes()).ok()
    }
}

pub const FINE: &str =
    r#"{"status":"ok","version":"1.2.0","instance":"plant-a","devices":{"ok":3,"offline":0,"demoted":0}}"#;
/// `auth-info` of an engine with accounts.
pub const ACCOUNTS: &str = r#"{"open":false,"accounts":true,"first_login":"no","problem":null}"#;
pub const ENDED: &str = r#"{"detail":"sign in again","reason":"session_ended"}"#;

/// What a login answers, and with it who somebody is.
pub fn olga(session: &str) -> String {
    json!({"session": session, "name": "olga", "role": "operator", "change_password": false}).to_string()
}

/// An engine with the account `olga`, whose password is `good password` and whose session is `s1`.
pub fn engine_with_olga() -> Server {
    let answers = [("/health", 200, FINE), ("/api/v1/auth-info", 200, ACCOUNTS), ("/api/v1/logout s1", 200, "{}")];
    let server = serve(&answers);
    server.now("/api/v1/login olga:good password", 200, &olga("s1"));
    server.now("/api/v1/whoami s1", 200, &olga("s1"));
    server
}
