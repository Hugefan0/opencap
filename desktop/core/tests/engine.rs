//! The bundled engine under the hands of the app: `examples/fake_engine.rs` behaves as an engine may. With
//! `OPENTAG_TEST_ENGINE_BIN` the engine proper takes part too, as in CI.

mod common;

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use common::{app_in, fake_engine, port_to_keep, until, Run};
use opentag_desktop_core::check::{Checker, Entry, Health};
use opentag_desktop_core::engine::Phase;
use opentag_desktop_core::{Action, BUNDLED};
use opentag_shared::child::{self, Line, News, Spec};
use opentag_shared::https;
use serde_json::{json, Value};

/// An app whose engine behaves like this, one line for each start.
fn run(behave: &str) -> Run {
    let run = Run::new(Some(fake_engine()));
    fs::create_dir_all(run.dir.path().join("data/engine")).unwrap();
    fs::write(run.dir.path().join("data/engine/behave"), behave).unwrap();
    run
}

impl Run {
    /// The ports the engine was started with.
    fn starts(&self) -> Vec<String> {
        let text = fs::read_to_string(self.dir.path().join("data/engine/starts")).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    fn start(&self) {
        assert_eq!(self.app.act(Action::StartEngine), Ok(None));
    }

    fn stop(&self) {
        assert_eq!(self.app.act(Action::StopEngine), Ok(None));
    }
}

#[test]
fn it_starts_with_a_project_of_its_own_and_keeps_its_port() {
    let run = run("good");
    assert_eq!((run.status().phase, run.starts().len()), (Phase::Stopped, 0));
    run.start();
    assert_ne!(run.status().phase, Phase::Stopped, "at once");
    let status = run.until(Phase::Running);
    assert_eq!(status.address.as_deref(), Some("http://127.0.0.1:4000"));
    let instance = fs::read_to_string(status.config.join("opentag.db")).unwrap();
    assert!(instance.starts_with("opentag-") && instance.len() > 8, "{instance}");
    run.start(); // it runs, so that is all
    run.stop();
    assert_eq!(run.until(Phase::Stopped).address, None);
    run.start();
    run.until(Phase::Running);
    assert_eq!(run.starts(), ["0", "4000"], "a free port, and then the same one");
}

#[test]
fn a_project_of_release_1_0_1_keeps_the_port_that_is_written_in_it() {
    let run = run("good");
    let config = run.dir.path().join("data/engine/config");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("node.yaml"), "as it was").unwrap();
    run.start();
    run.until(Phase::Running);
    assert_eq!(run.starts(), ["none"]);
    assert_eq!(fs::read_to_string(config.join("node.yaml")).unwrap(), "as it was");
}

#[test]
fn it_is_started_again_after_a_crash() {
    let run = run("crash\ngood");
    run.start();
    let status = run.until(Phase::Waiting);
    assert!(status.text.contains("3") && status.text.contains("again after 1 s"), "{}", status.text);
    assert_eq!(status.log_end.as_deref(), Some("the last line of the log\n"));
    let since = Instant::now();
    let status = run.until(Phase::Running);
    assert!(since.elapsed() < Duration::from_secs(5), "NFR-6");
    assert_eq!((status.address.as_deref(), status.log_end), (Some("http://127.0.0.1:4000"), None));
    assert_eq!(run.starts(), ["0", "4000"]);
}

#[test]
fn its_windows_are_still_signed_in_when_it_was_started_again() {
    let run = run("good\ncrash\ngood");
    let page = run.app.open(BUNDLED).unwrap();
    run.stop();
    run.until(Phase::Stopped);
    run.start();
    until("the start after the crash", || (run.starts().len() == 3).then_some(()));
    run.until(Phase::Running);
    assert_eq!(run.app.open(BUNDLED).unwrap(), page);
}

#[test]
fn a_port_that_another_program_took_is_left_to_it() {
    let run = run("good\ntaken");
    run.start();
    run.until(Phase::Running);
    run.stop();
    run.until(Phase::Stopped);
    run.start();
    let status = run.until(Phase::Running);
    assert!(status.text.ends_with("Another program has port 4000"), "{}", status.text);
    assert_eq!(run.starts(), ["0", "4000", "0"]);
}

#[test]
fn a_project_that_does_not_load_is_not_tried_again() {
    let run = run("config\ngood");
    run.start();
    let status = run.until(Phase::Failed);
    assert_eq!(status.text, "the config of the test");
    let refused = run.app.open("nobody").unwrap_err();
    assert!(refused.contains("not in the list"), "{refused}");
    assert_eq!(run.starts().len(), 1);
    // when the person has changed something they start it themselves
    run.start();
    run.until(Phase::Running);
}

#[test]
fn a_folder_that_another_engine_still_uses_is_waited_for() {
    let run = run("folder\ngood");
    run.start();
    assert!(run.until(Phase::Waiting).text.starts_with("the folder_in_use of the test. It is"));
    run.stop();
    assert_eq!(run.status().phase, Phase::Stopped, "there is nothing to wait for");
    run.start();
    run.until(Phase::Running);
}

#[test]
fn one_that_is_not_ready_yet_holds_nobody_up_and_can_be_stopped() {
    let run = run("slow");
    run.start();
    let since = Instant::now();
    assert_eq!(run.status().phase, Phase::Starting);
    assert!(since.elapsed() < Duration::from_millis(10), "{:?}", since.elapsed());
    run.stop();
    run.until(Phase::Stopped);
}

#[test]
fn one_that_is_wanted_again_while_it_stops_comes_back() {
    let run = run("last words\ngood");
    run.start();
    run.until(Phase::Running);
    run.stop();
    assert_eq!(run.status().phase, Phase::Stopping);
    run.start();
    run.until(Phase::Running);
    assert_eq!(run.starts().len(), 2);
}

#[test]
fn opening_it_starts_it_and_says_when_it_cannot() {
    let run = run("good\nconfig");
    let page = run.app.open(BUNDLED).unwrap();
    assert_eq!(page.url(), "http://127.0.0.1:4000/ui/");
    // the fake engine gives the secret it got for its version
    assert!(run.status().text.contains(page.session.as_deref().unwrap()));
    assert_eq!(page.user, "desktop");
    assert_eq!(run.app.open(BUNDLED), Ok(page.clone()), "nothing changed");
    assert_eq!(run.app.renewed(page.clone()), page, "nor for another window");
    assert_eq!(run.app.state().settings.last.unwrap().id, BUNDLED);
    run.stop();
    let refused = run.app.open(BUNDLED).unwrap_err();
    assert_eq!(refused, "The engine does not run. the config of the test");
}

#[test]
fn it_ends_with_the_app() {
    let run = run("last words");
    run.start();
    run.until(Phase::Running);
    run.app.quit();
    assert_eq!(run.status().phase, Phase::Stopped);
}

#[test]
fn a_program_that_is_not_there_is_named() {
    let run = Run::new(Some("/nowhere/opentag-engine".into()));
    run.start();
    assert!(run.until(Phase::Failed).text.contains("Cannot begin a project"));
}

/// The program of the engine proper, if there is one to test with.
fn the_engine_proper() -> Option<PathBuf> {
    let program = std::env::var_os("OPENTAG_TEST_ENGINE_BIN").map(PathBuf::from);
    if program.is_none() {
        eprintln!("skipped: OPENTAG_TEST_ENGINE_BIN names no engine");
    }
    program
}

/// The status of `whoami` and the name in it, for whoever has this session.
fn whoami(address: &str, session: Option<&str>) -> (u16, String) {
    let request = https::agent(address, Duration::from_secs(10), |_| ()).get(format!("{address}/api/v1/whoami"));
    let request = session.iter().fold(request, |ask, session| ask.header("X-OpenTag-Session", *session));
    let mut answer = request.call().unwrap();
    let body: Value = serde_json::from_str(&answer.body_mut().read_to_string().unwrap()).unwrap();
    (answer.status().as_u16(), body["name"].as_str().unwrap_or_default().to_owned())
}

/// The engine proper: a new project, the secret, the port that stays, and the port that was taken.
#[test]
fn the_engine_proper_runs_answers_and_stops() {
    let Some(program) = the_engine_proper() else { return };
    // the port is only the app's to keep while no other program takes it, so not one that the system may give away
    let (dir, port) = (tempfile::tempdir().unwrap(), port_to_keep());
    fs::create_dir_all(dir.path().join("config")).unwrap();
    fs::write(dir.path().join("config/settings.json"), json!({"engine_port": port}).to_string()).unwrap();
    let run = Run { app: app_in(dir.path(), Some(program.clone())), dir };
    let page = run.app.open(BUNDLED).unwrap();
    assert_eq!(page.origin, format!("http://127.0.0.1:{port}"));
    assert_eq!(whoami(&page.origin, page.session.as_deref()), (200, "desktop".into()));
    assert_eq!(whoami(&page.origin, None).0, 401, "other people on this computer read nothing");
    // it stays signed in when the engine is stopped and started again
    run.stop();
    run.until(Phase::Stopped);
    assert_eq!(run.app.open(BUNDLED).unwrap(), page);
    assert_eq!(whoami(&page.origin, page.session.as_deref()), (200, "desktop".into()));
    run.app.quit();
    let gone = Entry { id: "a".into(), address: page.origin.clone(), user: String::new(), password: Ok(None) };
    assert_eq!(Checker::default().check(&gone).0.health, Health::Down);

    // another start of the app: the same address, another secret
    let again = app_in(run.dir.path(), Some(program.clone()));
    let next = again.open(BUNDLED).unwrap();
    assert_eq!(next.origin, page.origin);
    assert_ne!(next.session, page.session);
    assert_eq!(whoami(&page.origin, page.session.as_deref()).0, 401);
    again.quit();

    // and when another program has the port meanwhile
    let taken = std::net::TcpListener::bind(page.origin.strip_prefix("http://").unwrap()).unwrap();
    let elsewhere = app_in(run.dir.path(), Some(program));
    let page = elsewhere.open(BUNDLED).unwrap();
    assert_ne!(page.origin, next.origin);
    let text = elsewhere.state().engine.unwrap().text;
    assert!(text.contains("Another program has port"), "{text}");
    elsewhere.quit();
    drop(taken);
    let log = until("the log", || fs::read_to_string(run.dir.path().join("data/engine/logs/engine.log")).ok());
    assert!(!log.contains(page.session.as_deref().unwrap()), "the secret is in the log");
    assert!(!run.dir.path().join("data/engine/config/users.json").exists(), "it is no account");
}

/// The `node.yaml` that release 1.0.1 made for its engine (`{port}` stands for the free port it chose).
const NODE_OF_1_0_1: &str = "\
# node.yaml for the engine bundled with opencap desktop (#58).
# Edit freely, except: keep the marked `port:` line (the app picks a free port there)
# and keep `bind: 127.0.0.1` (the app passes the API token in OPENCAP_API_TOKEN).
# Full reference: docs/configuration in the opencap repository.

instance: opencap-desktop

mqtt:
  host: localhost
  port: 1883

saf:
  path: data/saf.sqlite

api:
  bind: 127.0.0.1
  port: {port}  # port managed by opencap desktop
  token_env: OPENCAP_API_TOKEN
";

/// The engine proper on the files of release 1.0.1 that a person has copied (README.md, "Coming from release 1.0.1"): it takes them in as
/// they are, and its address stays.
#[test]
fn the_engine_proper_goes_on_with_the_files_of_release_1_0_1() {
    let Some(program) = the_engine_proper() else { return };
    let dir = tempfile::tempdir().unwrap();
    let write = |file: &str, text: &str| {
        let path = dir.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    let port = port_to_keep();
    let node = NODE_OF_1_0_1.replace("{port}", &port.to_string());
    let project = "{\"version\": 2, \"revision\": 1, \"channels\": []}\n";
    write("data/engine/config/node.yaml", &node);
    write("data/engine/config/project.json", project);
    write("config/settings.json", r#"{"keep_in_tray": true, "last_profile": "bundled"}"#);
    let other = r#"{"id": "p1", "name": "Plant A", "base_url": "http://192.0.2.10:8080", "token_origin": "http://192.0.2.10:8080"}"#;
    let own = r#"{"id": "bundled", "name": "Engine on this computer", "base_url": "http://127.0.0.1:20000"}"#;
    write("config/profiles.json", &format!("[{other}, {own}]"));

    let run = Run { app: app_in(dir.path(), Some(program)), dir };
    let page = run.app.open(BUNDLED).unwrap();
    assert_eq!(page.origin, format!("http://127.0.0.1:{port}"));
    assert_eq!(whoami(&page.origin, page.session.as_deref()), (200, "desktop".into()));
    let config = run.status().config;
    // the engine has moved them into its database, and what was there is kept
    assert!(config.join("opentag.db").exists() && !config.join("node.yaml").exists());
    assert_eq!(fs::read_to_string(config.join("node.yaml.imported")).unwrap(), node);
    assert_eq!(fs::read_to_string(config.join("project.json.imported")).unwrap(), project);
    let state = run.app.state();
    assert!(state.settings.keep_in_tray && state.notices.is_empty(), "{:?}", state.notices);
    let others: Vec<_> = state.nodes.iter().map(|node| (&*node.name, &*node.user)).collect();
    assert_eq!(others, [("Plant A", "admin")]);
}

/// The engine proper as somebody else runs it: with accounts, in a folder of its own.
struct Elsewhere {
    dir: tempfile::TempDir,
    program: PathBuf,
}

impl Elsewhere {
    fn new(program: PathBuf) -> Self {
        let elsewhere = Self { dir: tempfile::tempdir().unwrap(), program };
        elsewhere.run(&["init"], "");
        elsewhere
    }

    fn run(&self, args: &[&str], input: &str) {
        let mut command = child::command(&self.program);
        command.args(args).arg("--config").arg(self.dir.path().join("config")).current_dir(self.dir.path());
        let mut started = command.stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
        started.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        assert!(started.wait().unwrap().success(), "{args:?}");
    }

    /// Start it and wait until it is ready. It stops when it is dropped; the news say when it has.
    fn start(&self, port: u16) -> (child::Engine, u16, Receiver<News>) {
        let (folder, secret) = (self.dir.path(), child::new_secret().unwrap());
        let (config, log) = (folder.join("config"), folder.join("engine.log"));
        let spec =
            Spec { program: &self.program, config: &config, folder, log: &log, port: Some(port), secret: &secret };
        let (tell, news) = channel();
        let engine = child::launch(spec, move |n| drop(tell.send(n))).unwrap();
        match news.recv_timeout(Duration::from_secs(60)).unwrap() {
            News::Said(Line::Ready { port, .. }) => (engine, port, news),
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn the_engine_proper_is_signed_in_to_again_after_it_was_restarted() {
    let Some(program) = the_engine_proper() else { return };
    let elsewhere = Elsewhere::new(program);
    elsewhere.run(&["user", "add", "anna", "--role", "admin", "--password-stdin"], "a good password");
    let (engine, port, news) = elsewhere.start(port_to_keep());
    let run = Run::new(None);
    let address = format!("http://127.0.0.1:{port}");
    let id = run.save("Plant A", &address, "Anna", "a good password");
    let first = run.app.open(&id).unwrap();
    assert_eq!(whoami(&address, first.session.as_deref()), (200, "anna".into()));
    let text = run.node(&id).check.text;
    assert!(text.ends_with("signed in as anna (admin)"), "{text}");

    drop(engine);
    while !matches!(news.recv_timeout(Duration::from_secs(60)).unwrap(), News::Ended(_)) {}
    let (engine, _, _news) = elsewhere.start(port);
    assert_eq!(whoami(&address, first.session.as_deref()).0, 401);
    let second = run.app.renewed(first.clone());
    assert_eq!(whoami(&address, second.session.as_deref()), (200, "anna".into()));
    assert!(run.app.open(&id).unwrap() == second && first.is_for_the_same(&second));

    // somebody gives her another password: the session ends, and the old password is of no use
    elsewhere.run(&["user", "password", "anna", "--keep-password", "--password-stdin"], "another password");
    let refused = || Some(run.app.open(&id).unwrap()).filter(|page| page.session.is_none());
    until("the end of the session", refused);
    let text = run.node(&id).check.text;
    assert!(text.contains("does not take this user name and password"), "{text}");
    let node =
        json!({"id": id, "name": "Plant A", "base_url": address, "user": "anna", "password": "another password"});
    run.act(json!({"do": "save", "node": node})).unwrap();
    let third = run.app.open(&id).unwrap();
    assert_eq!(whoami(&address, third.session.as_deref()).0, 200);

    run.app.quit();
    assert_eq!(whoami(&address, third.session.as_deref()).0, 401, "the app has signed out");
    drop(engine);
}
