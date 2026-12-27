//! `opentag-engine run --child`: what a program that starts the engine can rely on (ADR-0023). The real engine, started
//! with the real parent's end of it.

use opentag_core::config::store;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use opentag_shared::child::{self, End, Engine, Failed, Line, News, Reason, Spec};
use opentag_testkit::wait::until;

const ENGINE: &str = env!("CARGO_BIN_EXE_opentag-engine");
const SECRET: &str = "a secret of this test";
const LIMIT: Duration = Duration::from_secs(60);

/// A folder of its own: the project in `config`, everything else beside it.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("opentag-run-child-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let made = Command::new(ENGINE).args(["init", "--config", "config"]).current_dir(&dir).output().unwrap();
        assert!(made.status.success(), "{made:?}");
        Self(dir)
    }

    /// An engine in this folder, once it is ready; port 0 is one that is free.
    fn start(&self, port: u16) -> Result<Running, Failed> {
        let (program, config, log) = (Path::new(ENGINE), self.0.join("config"), self.0.join("logs/engine.log"));
        let (tell, news) = channel();
        let spec = Spec { program, config: &config, folder: &self.0, log: &log, port: Some(port), secret: SECRET };
        let engine = child::launch(spec, move |n| drop(tell.send(n)))?;
        match news.recv_timeout(LIMIT).expect("a word of the engine") {
            News::Said(Line::Ready { port, version }) => Ok(Running { engine, news, port, version }),
            News::Said(Line::Failed(failed)) => Err(failed),
            News::Ended(end) => panic!("it ended without a word: {end:?}"),
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(self.0.join("logs/engine.log")).unwrap_or_default()
    }

    fn node(&self, text: &str) {
        let dir = self.0.join("config");
        let node = store::node_text(&dir).unwrap() + text + "\n";
        drop(store::import(&dir, "node.yaml", &node, &store::system("test")).unwrap());
    }
}

struct Running {
    engine: Engine,
    news: Receiver<News>,
    port: u16,
    version: String,
}

impl Running {
    fn stop(mut self) -> End {
        self.engine.ask_to_stop();
        self.end()
    }

    fn end(&self) -> End {
        match self.news.recv_timeout(LIMIT) {
            Ok(News::Ended(end)) => end,
            other => panic!("it should have ended: {other:?}"),
        }
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The status line and the body of `GET path`.
fn get(port: u16, path: &str, session: Option<&str>) -> std::io::Result<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    let auth = session.map(|s| format!("X-OpenTag-Session: {s}\r\n")).unwrap_or_default();
    write!(stream, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Connection: close\r\n\r\n")?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    Ok(answer)
}

#[test]
fn it_says_when_it_is_ready_answers_its_parent_and_stops_when_asked() {
    let folder = Folder::new("good");
    let engine = folder.start(0).unwrap();
    assert_eq!(engine.version, env!("CARGO_PKG_VERSION"));
    assert!(get(engine.port, "/health/live", None).unwrap().starts_with("HTTP/1.1 200"));
    let who = get(engine.port, "/api/v1/whoami", Some(SECRET)).unwrap();
    assert!(who.contains(r#""name":"desktop""#) && who.contains(r#""role":"admin""#), "{who}");
    assert!(get(engine.port, "/api/v1/whoami", None).unwrap().starts_with("HTTP/1.1 401"));

    let port = engine.port;
    let end = engine.stop();
    assert!(end.clean, "{end:?}");
    assert!(get(port, "/health/live", None).is_err(), "nobody listens any more");
    let log = folder.log();
    assert!(log.contains("\"event\":\"api_started\"") && log.contains("\"signal\":\"parent\""), "{log}");
}

#[test]
fn the_port_it_is_given_goes_before_the_one_of_the_project() {
    let folder = Folder::new("port");
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    let failed = folder.start(port).err().expect("the port is taken");
    assert_eq!(failed.reason, Reason::InUse, "{failed}");
    assert!(failed.message.contains(&port.to_string()), "{failed}");
    drop(free);
    assert_eq!(folder.start(port).unwrap().port, port);
}

#[test]
fn a_project_that_does_not_load_is_a_reason_of_its_own() {
    let folder = Folder::new("config");
    folder.node("no_such_setting: 1");
    let failed = folder.start(0).err().expect("the project does not load");
    assert_eq!(failed.reason, Reason::Config, "{failed}");
    assert!(failed.message.contains("no_such_setting"), "{failed}");
}

#[test]
fn one_engine_works_in_a_folder() {
    let folder = Folder::new("folder");
    let first = folder.start(0).unwrap();
    let failed = folder.start(0).err().expect("another one is there");
    assert_eq!(failed.reason, Reason::FolderInUse, "{failed}");
    // the lock goes with the engine that has it
    assert!(first.stop().clean);
    assert!(folder.start(0).unwrap().stop().clean);
}

#[test]
fn it_listens_on_this_computer_only_and_wants_a_secret() {
    let folder = Folder::new("bind");
    let config = folder.0.join("config");
    let text = store::node_text(&config).unwrap();
    assert!(text.contains("bind: 127.0.0.1"), "{text}");
    let open = text.replace("bind: 127.0.0.1", "bind: 0.0.0.0");
    drop(store::import(&config, "node.yaml", &open, &store::system("test")).unwrap());
    let engine = folder.start(0).unwrap();
    assert!(folder.log().contains(&format!("\"bind\":\"127.0.0.1\",\"port\":{}", engine.port)), "{}", folder.log());
    assert!(engine.stop().clean);

    let mut command = Command::new(ENGINE);
    command.args(["run", "--child", "--config", "config", "--api-port", "0"]).current_dir(&folder.0);
    let out = command.env_remove(child::SECRET_ENV).stdin(Stdio::piped()).output().unwrap();
    let line = String::from_utf8(out.stdout).unwrap();
    assert!(line.starts_with(r#"{"event":"failed","reason":"config","#) && line.contains(child::SECRET_ENV), "{line}");
    assert_eq!(
        (line.lines().count(), out.status.code()),
        (1, Some(1)),
        "one line, and nothing else, is for the parent"
    );
}

/// The engine counts as one that has accounts, but it makes none: another user of the computer must not get in, and what is in the
/// environment of the parent is not for it.
#[test]
fn nobody_but_its_parent_gets_in() {
    let folder = Folder::new("alone");
    let mut command = Command::new(ENGINE);
    command.args(["run", "--child", "--config", "config", "--api-port", "0"]).current_dir(&folder.0);
    let secrets = [
        (child::SECRET_ENV, SECRET),
        ("OPENTAG_API_TOKEN", "a token of before"),
        ("OPENTAG_ADMIN_PASSWORD", "a password for the admin"),
    ];
    let mut engine =
        command.envs(secrets).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(engine.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let Ok(Line::Ready { port, .. }) = serde_json::from_str(&line) else { panic!("{line}") };

    let reads = get(port, "/api/v1/channels", None).unwrap();
    assert!(reads.starts_with("HTTP/1.1 401") && reads.contains("sign_in"), "{reads}");
    let info = get(port, "/api/v1/auth-info", None).unwrap();
    assert!(info.contains(r#""accounts":true"#) && info.contains(r#""first_login":"no""#), "{info}");
    let users = get(port, "/api/v1/users", Some(SECRET)).unwrap();
    assert!(users.starts_with("HTTP/1.1 200") && users.contains(r#""users":[]"#), "no account was made: {users}");
    assert!(!folder.0.join("config/users.json").exists());

    drop(engine.stdin.take());
    assert!(engine.wait().unwrap().success());
}

/// A setting that names a variable could send it to another computer.
#[test]
fn no_setting_of_the_project_can_name_the_secret() {
    let folder = Folder::new("secret");
    folder.node(&format!(
        "redundancy: {{enabled: true, pair: p, priority: primary, peer: '127.0.0.1:1', listen: '127.0.0.1:2', secret_env: {}, \
         witness: {{kind: none, i_accept_split_brain: true}}}}",
        child::SECRET_ENV
    ));
    let failed = folder.start(0).err().expect("it does not start without the secret of the pair");
    assert!(failed.message.contains("OPENTAG_APP_SECRET is not set"), "{failed}");
    assert!(!folder.log().contains(SECRET));
}

/// The case the whole protocol is for: the parent is gone without a word, and the engine does not poll on alone.
#[test]
fn it_does_not_outlive_its_parent() {
    if let Ok(folder) = std::env::var("OPENTAG_TEST_PARENT_IN") {
        be_the_parent(Path::new(&folder));
    }
    let folder = Folder::new("orphan");
    let mut parent = Command::new(std::env::current_exe().unwrap());
    parent.args(["--exact", "it_does_not_outlive_its_parent", "--nocapture"]).env("OPENTAG_TEST_PARENT_IN", &folder.0);
    let mut parent = parent.stdout(Stdio::piped()).spawn().unwrap();
    let mut lines = BufReader::new(parent.stdout.take().unwrap()).lines().map_while(Result::ok);
    let port = lines.find_map(|l| l.split_once("engine on port ")?.1.parse::<u16>().ok()).expect("the port");
    assert!(get(port, "/health/live", None).is_ok());
    parent.kill().unwrap(); // SIGKILL: it cannot tidy up
    parent.wait().unwrap();
    until("the engine to notice that it is alone", 20, || get(port, "/health/live", None).is_err());
    until("the engine to stop as it should", 20, || folder.log().contains("\"signal\":\"parent\""));
}

fn be_the_parent(folder: &Path) -> ! {
    let folder = std::mem::ManuallyDrop::new(Folder(folder.to_owned()));
    let engine = folder.start(0).unwrap();
    println!("\nengine on port {}", engine.port);
    engine.end();
    std::process::exit(0);
}
