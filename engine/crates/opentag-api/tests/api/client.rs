//! What the tests of the API share: a project in a directory of its own, three people with an account each, and requests put
//! to the router without a socket.
//!
//! ```text
//! let d = Dir::with_project(&project, NODE);
//! let a = Api::of(engine, &d);
//! a.get("/api/v1/channels").await.expect(401);
//! a.post("/api/v1/channels").by(ADMIN).at("old").json(json!({"name": "B"})).await.expect(412);
//! let made = a.edit("POST", "/api/v1/channels", json!({"name": "B"})).await.expect(201);
//! a.get("/api/v1/channels").basic("boss", "wrong").from("192.0.2.7").await.expect(401);
//! ```
//!
//! Somebody named with `by` is signed in at their first request and keeps the session.

use std::collections::HashMap;
use std::future::{Future, IntoFuture};
use std::net::{IpAddr, SocketAddr};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::extract::ConnectInfo;
use axum::http::{request, HeaderMap, Request, StatusCode};
use axum::Router;
use base64::prelude::{Engine as _, BASE64_STANDARD};
use serde_json::{json, Value};
use tower::ServiceExt;

use opentag_api::{router, ApiOptions, Auth, Clock, EngineView, Reach};
use opentag_core::accounts::{Accounts, By, Cost, NewAccount, Place, USERS_FILE};
use opentag_core::config::{ManageUsers, Role};

/// The three of [`people`].
pub const ADMIN: &str = "boss";
pub const OPERATOR: &str = "shift";
pub const VIEWER: &str = "wall";

/// Give the node this `project.json` or `node.yaml`: the file while it has files, a new version once it has its database.
pub fn put_document(dir: &Path, name: &str, text: impl AsRef<str>) {
    use opentag_core::config::store;
    if store::is_there(dir) {
        drop(store::import(dir, name, text.as_ref(), &store::system("test")).unwrap());
    } else {
        std::fs::write(dir.join(name), text.as_ref()).unwrap();
    }
}

/// Of anybody here: long enough to be found in a log that should not have it.
pub fn password(name: &str) -> String {
    format!("secret-of-{name}")
}

/// `boss` is an admin, `shift` an operator, `wall` a viewer, and the file with them is gone.
pub fn people() -> Arc<Auth> {
    people_in(&Dir::new())
}

/// The three of [`people`], in `users.json` of this directory.
pub fn people_in(dir: &Path) -> Arc<Auth> {
    static USERS: OnceLock<String> = OnceLock::new();
    let users = USERS.get_or_init(|| {
        let dir = Dir::new();
        let accounts = accounts_in(&dir);
        for (name, role) in [(ADMIN, Role::Admin), (OPERATOR, Role::Operator), (VIEWER, Role::Viewer)] {
            add(&accounts, name, role);
        }
        dir.text(USERS_FILE)
    });
    std::fs::write(dir.join(USERS_FILE), users).unwrap();
    auth_in(dir)
}

/// The accounts in this directory. Their passwords are hashed cheaply.
pub fn accounts_in(dir: &Path) -> Accounts {
    Accounts::open(Place::new(dir, None), ManageUsers::Api, Cost::FOR_TESTS)
}

/// Makes the account of somebody whose password is the one of [`password`].
pub fn add(accounts: &Accounts, name: &str, role: Role) {
    let new = NewAccount { name: name.into(), role, password: password(name), change_password: Some(false) };
    accounts.create(&By::Desktop { via: "test" }, &new, &|_, _| Ok(())).unwrap();
}

/// Whoever has an account in this directory: nobody in a new one.
pub fn auth_in(dir: &Path) -> Arc<Auth> {
    Arc::new(Auth::new(Arc::new(accounts_in(dir)), Reach::ThisComputer))
}

/// The time of the sessions and of the waiting after wrong passwords. It stands still until it is told.
#[derive(Clone, Default)]
pub struct Time(Arc<Mutex<Duration>>);

impl Time {
    pub fn pass(&self, seconds: u64) {
        *self.0.lock().unwrap() += Duration::from_secs(seconds);
    }

    /// [`auth_in`], by this clock.
    pub fn auth_in(&self, dir: &Path) -> Arc<Auth> {
        let time = self.0.clone();
        let clock: Clock = Arc::new(move || *time.lock().unwrap());
        Arc::new(Auth::with_clock(Arc::new(accounts_in(dir)), Reach::ThisComputer, clock))
    }
}

/// A project without a channel.
pub fn empty_project() -> Value {
    serde_json::json!({"version": 2, "channels": []})
}

/// A directory that is gone when the test is over.
pub struct Dir(PathBuf);

impl Dir {
    pub fn new() -> Self {
        static MADE: AtomicUsize = AtomicUsize::new(0);
        let name = format!("opentag-api-{}-{}", std::process::id(), MADE.fetch_add(1, Ordering::Relaxed));
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    pub fn with_project(project: &Value, node: &str) -> Self {
        let dir = Self::new();
        std::fs::write(dir.join("project.json"), serde_json::to_string_pretty(project).unwrap()).unwrap();
        std::fs::write(dir.join("node.yaml"), node).unwrap();
        opentag_core::config::store::move_in(&dir).unwrap();
        dir
    }

    /// A directory with the files of a version before the projects: they are not read, and nothing is made of them.
    pub fn with_the_old_layout() -> Self {
        let dir = Self::new();
        std::fs::write(dir.join("poller.yaml"), "instance: t\n").unwrap();
        std::fs::write(dir.join("devices.json"), r#"{"version": 1, "channels": []}"#).unwrap();
        dir
    }

    pub fn text(&self, name: &str) -> String {
        opentag_core::config::store::text(self, name).unwrap_or_default()
    }

    /// How many versions of the configuration there are.
    pub fn versions(&self) -> usize {
        opentag_core::config::store::versions(self, None, 100).unwrap().len()
    }

    /// `project.json`.
    pub fn project(&self) -> Value {
        serde_json::from_str(&self.text("project.json")).unwrap()
    }

    /// The entries of the audit log, the oldest first. The sign-ins of [`Ask::by`] are left out.
    pub fn audited(&self) -> Vec<Value> {
        self.all_audited().into_iter().filter(|entry| entry["action"] != "session.login").collect()
    }

    pub fn all_audited(&self) -> Vec<Value> {
        self.text("audit.jsonl").lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    /// What the entries of the audit log are about.
    pub fn actions(&self) -> Vec<String> {
        self.audited().iter().map(|entry| entry["action"].as_str().unwrap().to_string()).collect()
    }
}

impl Deref for Dir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Dir {
    /// Windows does not remove a file that the API has kept open: that is a fault, so the removal has to work.
    fn drop(&mut self) {
        let gone = std::fs::remove_dir_all(&self.0);
        if !std::thread::panicking() {
            gone.unwrap();
        }
    }
}

/// The API under test.
#[derive(Clone)]
pub struct Api {
    router: Router,
    /// Of those who have asked for something, by name.
    sessions: Arc<Mutex<HashMap<String, String>>>,
}

impl Api {
    pub fn new(router: Router) -> Self {
        Self { router, sessions: Arc::default() }
    }

    /// The API of `engine` for [`people`], with the project in `dir` and its audit log in `audit.jsonl` there.
    pub fn of(engine: Arc<dyn EngineView>, dir: &Path) -> Self {
        Self::with(engine, people_in(dir), dir)
    }

    pub fn with(engine: Arc<dyn EngineView>, auth: Arc<Auth>, dir: &Path) -> Self {
        let (config_dir, audit_path) = (Some(dir.to_path_buf()), Some(dir.join("audit.jsonl")));
        Self::new(router(engine, auth, ApiOptions { config_dir, audit_path, ..Default::default() }))
    }

    /// An API without a directory of a configuration.
    pub fn bare(engine: Arc<dyn EngineView>, auth: Arc<Auth>) -> Self {
        Self::new(router(engine, auth, ApiOptions::default()))
    }

    /// The answer to a login.
    pub fn login(&self, name: &str, password: &str) -> Ask {
        self.post("/api/v1/login").json(json!({"name": name, "password": password}))
    }

    /// A session of somebody whose password is the one of [`password`]. It is always the same one.
    pub async fn session(&self, name: &str) -> String {
        if let Some(session) = self.sessions.lock().unwrap().get(name) {
            return session.clone();
        }
        let answer = self.login(name, &password(name)).await.expect(200);
        let session = answer["session"].as_str().unwrap().to_string();
        self.sessions.lock().unwrap().insert(name.to_string(), session.clone());
        session
    }

    pub fn ask(&self, method: &str, path: &str) -> Ask {
        let uri = path.replace(' ', "%20");
        Ask {
            api: self.clone(),
            by: None,
            from: IpAddr::from([127, 0, 0, 1]),
            asked: format!("{method} {path}"),
            host: Some("127.0.0.1:8080".into()),
            request: Request::builder().method(method).uri(uri),
            body: Body::empty(),
        }
    }

    pub fn get(&self, path: &str) -> Ask {
        self.ask("GET", path)
    }

    pub fn post(&self, path: &str) -> Ask {
        self.ask("POST", path)
    }

    pub fn put(&self, path: &str) -> Ask {
        self.ask("PUT", path)
    }

    pub fn patch(&self, path: &str) -> Ask {
        self.ask("PATCH", path)
    }

    pub fn delete(&self, path: &str) -> Ask {
        self.ask("DELETE", path)
    }

    /// What a viewer reads there.
    pub async fn read(&self, path: &str) -> Value {
        self.get(path).by(VIEWER).await.expect(200)
    }

    /// The revision of the project now.
    pub async fn revision(&self) -> String {
        revision(&self.read("/api/v1/project/status").await)
    }

    /// An edit of the project by the admin, with the revision of now.
    pub async fn edit(&self, method: &str, path: &str, body: impl Into<Option<Value>>) -> Answer {
        let ask = self.ask(method, path).by(ADMIN).at(&self.revision().await);
        let ask = match body.into() {
            Some(body) => ask.json(body),
            None => ask,
        };
        let answer = ask.await;
        if answer.status.is_success() {
            // a client sends the revision of the answer with its next edit
            assert_eq!(answer.body["revision"], self.revision().await, "{}", answer.asked);
        }
        answer
    }
}

/// A request that is being put together; `await` sends it.
#[must_use = "a request is sent when it is awaited"]
pub struct Ask {
    api: Api,
    by: Option<String>,
    from: IpAddr,
    asked: String,
    host: Option<String>,
    request: request::Builder,
    body: Body,
}

impl Ask {
    /// In the session of this person, see [`Api::session`]. Without a call of `by` nobody asks.
    pub fn by(mut self, name: &str) -> Self {
        self.by = Some(name.into());
        self
    }

    pub fn in_session(self, session: &str) -> Self {
        self.header("X-OpenTag-Session", session)
    }

    pub fn basic(self, name: &str, password: &str) -> Self {
        let pair = BASE64_STANDARD.encode(format!("{name}:{password}"));
        self.header("Authorization", &format!("Basic {pair}"))
    }

    /// From this address. Otherwise it is this computer.
    pub fn from(mut self, address: &str) -> Self {
        self.from = address.parse().unwrap();
        self
    }

    /// With this revision, or whatever the route compares, in `If-Match`.
    pub fn at(self, seen: &str) -> Self {
        self.header("If-Match", seen)
    }

    pub fn host(mut self, host: &str) -> Self {
        self.host = Some(host.into());
        self
    }

    /// As an HTTP/1.0 client may.
    pub fn without_host(mut self) -> Self {
        self.host = None;
        self
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.request = self.request.header(name, value);
        self
    }

    /// Without a `Content-Type`: only the first login asks for one.
    pub fn json(self, body: Value) -> Self {
        self.body(body.to_string())
    }

    pub fn body(mut self, body: impl Into<Body>) -> Self {
        self.body = body.into();
        self
    }
}

impl IntoFuture for Ask {
    type Output = Answer;
    type IntoFuture = Pin<Box<dyn Future<Output = Answer> + Send>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let session = match &self.by {
                Some(name) => Some(Box::pin(self.api.session(name)).await),
                None => None,
            };
            let request =
                session.iter().fold(self.request, |request, session| request.header("X-OpenTag-Session", session));
            let request = self.host.into_iter().fold(request, |request, host| request.header("Host", host));
            let mut request = request.body(self.body).unwrap();
            request.extensions_mut().insert(ConnectInfo(SocketAddr::from((self.from, 50_000))));
            let (parts, body) = self.api.router.oneshot(request).await.unwrap().into_parts();
            let bytes = to_bytes(body, 8 << 20).await.unwrap();
            let body = serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
            Answer { asked: self.asked, status: parts.status, headers: parts.headers, body }
        })
    }
}

#[must_use = "look at the status with `expect`"]
pub struct Answer {
    /// The method and the path.
    asked: String,
    pub status: StatusCode,
    pub headers: HeaderMap,
    /// The document, or the text when it is none.
    pub body: Value,
}

impl Answer {
    /// The body of an answer that must have this status.
    #[track_caller]
    pub fn expect(self, status: u16) -> Value {
        assert_eq!(self.status, status, "{}: {}", self.asked, self.body);
        self.body
    }

    /// A header, as text; empty when there is none.
    pub fn header(&self, name: &str) -> &str {
        assert!(self.headers.get_all(name).iter().count() <= 1, "{}: {name} is sent twice", self.asked);
        self.headers.get(name).map_or("", |value| value.to_str().unwrap())
    }
}

/// The revision an answer gives.
pub fn revision(body: &Value) -> String {
    body["revision"].as_str().unwrap().to_string()
}

/// The `detail` of a refusal that is a text.
pub fn detail(body: &Value) -> &str {
    body["detail"].as_str().unwrap_or_default()
}
