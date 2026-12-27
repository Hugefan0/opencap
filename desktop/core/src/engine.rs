//! The engine that comes with the app: started, watched, started again after a crash, and stopped with the app.
//!
//! One thread decides everything ([`Supervisor`]). It sleeps until somebody asks for something, the engine says something or
//! a time is over, so a running engine costs the app nothing. Everybody else reads a copy of the [`Status`].
//!
//! - **Its folder** (`config/`, `data/`, `logs/`) is in the person's own data, not where the app is installed: an upgrade keeps
//!   it. The engine makes the project itself (`init`) the first time; the app never writes into it.
//! - **Its address** is 127.0.0.1 and the port it had last time, or a free one when another program took that.
//! - **Its secret** signs the app and its windows in as `desktop` (RFC 0005 section 9). It is made anew each time the app starts and
//!   is only in the memory of the two. An engine that is started again gets the same one, so its windows go on.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use opentag_shared::child::{self, Failed, Line, News, Reason, Spec};
use opentag_shared::log;
use opentag_shared::sync::lock;
use serde::Serialize;

use crate::settings::Settings;
use crate::store::Store;
use crate::{platform, Changed};

/// How long an engine may take until it is ready: a large project takes many seconds on a slow computer.
const START_LIMIT: Duration = Duration::from_secs(120);
/// How long after a crash it is started again: the first time, the second time, and every time after that.
const RETRY: [Duration; 3] = [Duration::from_secs(1), Duration::from_secs(5), Duration::from_secs(30)];
/// An engine that ran for this long starts the count of [`RETRY`] anew when it crashes.
const STEADY: Duration = Duration::from_secs(60);
/// How much of the end of the log is shown.
const LOG_END: u64 = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Stopped,
    Starting,
    Running,
    Stopping,
    /// It ended by itself and is started again soon.
    Waiting,
    /// It cannot run as things are. The person has to do something.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    pub phase: Phase,
    /// The phase in words, with the reason when there is one.
    pub text: String,
    /// While it runs.
    pub address: Option<String>,
    /// Its last lines, when they may say why it ended.
    pub log_end: Option<String>,
    /// The folder with its project.
    pub config: PathBuf,
    pub log: PathBuf,
}

/// The engine as the app sees it.
pub struct Engine {
    pub secret: String,
    ask: Sender<Event>,
    status: Arc<Watched>,
}

/// The status, and who waits for another one.
struct Watched {
    status: Mutex<Status>,
    other: Condvar,
}

enum Event {
    /// Answered when the engine is being started.
    Start(Sender<()>),
    Stop(Sender<()>),
    News(News),
}

impl Engine {
    /// The engine `program` with its files in `folder`. It does not run yet.
    pub fn new(
        program: PathBuf,
        folder: PathBuf,
        settings: Arc<Store<Settings>>,
        changed: Changed,
    ) -> Result<Self, String> {
        let secret = child::new_secret().map_err(|e| format!("There are no random numbers for the secret ({e})."))?;
        let status = Status {
            phase: Phase::Stopped,
            text: "Stopped".into(),
            address: None,
            log_end: None,
            config: folder.join("config"),
            log: folder.join("logs").join("engine.log"),
        };
        let status = Arc::new(Watched { status: Mutex::new(status), other: Condvar::new() });
        let (ask, events) = channel();
        let supervisor = Supervisor {
            program,
            folder,
            secret: secret.clone(),
            settings,
            changed,
            status: status.clone(),
            news: ask.clone(),
            engine: None,
            wanted: false,
            port: None,
            taken: None,
            why: None,
            until: None,
            ready_at: None,
            failures: 0,
        };
        thread::spawn(move || supervisor.run(&events));
        Ok(Self { secret, ask, status })
    }

    pub fn status(&self) -> Status {
        lock(&self.status.status).clone()
    }

    /// Start it, unless it runs. It returns when the engine is being started.
    pub fn start(&self) {
        self.ask(Event::Start);
    }

    /// Stop it, whatever it is doing. It returns when the engine is being stopped.
    pub fn stop(&self) {
        self.ask(Event::Stop);
    }

    fn ask(&self, what: impl FnOnce(Sender<()>) -> Event) {
        let (done, wait) = channel();
        let _ = self.ask.send(what(done));
        let _ = wait.recv();
    }

    /// Stop it and wait for its end.
    pub fn quit(&self) {
        self.stop();
        // it is killed after `STOP_LIMIT`; the rest is for the news of that
        self.when_settled(child::STOP_LIMIT + Duration::from_secs(5));
    }

    /// The address of the engine, started if it does not run. It waits until the engine is ready.
    pub fn address(&self) -> Result<String, String> {
        self.start();
        let status = self.when_settled(START_LIMIT + child::STOP_LIMIT);
        status.address.ok_or_else(|| format!("The engine does not run. {}", status.text))
    }

    fn when_settled(&self, limit: Duration) -> Status {
        let moving = |status: &mut Status| matches!(status.phase, Phase::Starting | Phase::Stopping);
        let waited = self.status.other.wait_timeout_while(lock(&self.status.status), limit, moving);
        waited.unwrap_or_else(PoisonError::into_inner).0.clone()
    }
}

struct Supervisor {
    program: PathBuf,
    folder: PathBuf,
    secret: String,
    settings: Arc<Store<Settings>>,
    changed: Changed,
    status: Arc<Watched>,
    /// Where the engine's news go: to [`Supervisor::run`].
    news: Sender<Event>,
    /// From its start until the news that it has ended.
    engine: Option<child::Engine>,
    /// The person, or the app for them, wants it to run.
    wanted: bool,
    /// The port of the next start; none is the one in the settings of the node.
    port: Option<u16>,
    /// The port it had to leave to another program.
    taken: Option<u16>,
    /// Why it is about to end, when that is known.
    why: Option<Failed>,
    /// When the phase has lasted too long, or long enough.
    until: Option<Instant>,
    ready_at: Option<Instant>,
    failures: usize,
}

impl Supervisor {
    fn run(mut self, events: &Receiver<Event>) {
        loop {
            let event = match self.until {
                Some(until) => events.recv_timeout(until.saturating_duration_since(Instant::now())),
                None => events.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match event {
                Ok(Event::Start(done)) => {
                    self.start();
                    let _ = done.send(());
                }
                Ok(Event::Stop(done)) => {
                    self.stop();
                    let _ = done.send(());
                }
                Ok(Event::News(News::Said(Line::Ready { port, version }))) => self.ready(port, &version),
                Ok(Event::News(News::Said(Line::Failed(why)))) => self.why = Some(why),
                Ok(Event::News(News::Ended(end))) => self.ended(&end.text),
                Err(RecvTimeoutError::Timeout) => self.time_is_over(),
                // it holds a sender itself, so this does not happen
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn start(&mut self) {
        let running = self.wanted && self.engine.is_some();
        self.wanted = true;
        if !running {
            self.failures = 0;
        }
        // one that is being stopped is started again when it has ended
        if self.engine.is_none() {
            self.port = self.settings.get().engine_port;
            self.launch();
        }
    }

    fn stop(&mut self) {
        self.wanted = false;
        match &mut self.engine {
            Some(engine) => {
                engine.ask_to_stop();
                if lock(&self.status.status).phase != Phase::Stopping {
                    self.until = Some(Instant::now() + child::STOP_LIMIT);
                    self.show(Phase::Stopping, "Stopping…".into());
                }
            }
            None => {
                self.until = None;
                self.show(Phase::Stopped, "Stopped".into());
            }
        }
    }

    fn launch(&mut self) {
        self.show(Phase::Starting, "Starting…".into());
        self.until = Some(Instant::now() + START_LIMIT);
        let (config, log) = (self.folder.join("config"), self.folder.join("logs").join("engine.log"));
        let news = self.news.clone();
        let launched = prepare(&self.program, &self.folder, &config).and_then(|made| {
            // a new project says 8080, which is for an engine that is installed as a service
            let port = self.port.or(made.then_some(0));
            let (program, folder, log, secret) = (&*self.program, &*self.folder, &*log, &*self.secret);
            let spec = Spec { program, config: &config, folder, log, port, secret };
            child::launch(spec, move |n| drop(news.send(Event::News(n))))
        });
        match launched {
            Ok(engine) => self.engine = Some(engine),
            Err(why) => self.failed(why),
        }
    }

    fn ready(&mut self, port: u16, version: &str) {
        if !self.wanted {
            return; // it was asked to stop meanwhile
        }
        self.until = None;
        self.ready_at = Some(Instant::now());
        self.port = Some(port);
        let mut settings = self.settings.edit();
        settings.engine_port = Some(port);
        let _ = settings.save(); // it is only that the address may be another one next time
        drop(settings);
        let moved = self.taken.take().map(|port| format!(". Another program has port {port}")).unwrap_or_default();
        self.set(|status| {
            status.phase = Phase::Running;
            status.text = format!("Running: version {version} on http://127.0.0.1:{port}{moved}");
            status.address = Some(format!("http://127.0.0.1:{port}"));
            status.log_end = None;
        });
    }

    fn ended(&mut self, how: &str) {
        self.engine = None;
        self.until = None;
        if self.ready_at.take().is_some_and(|at| at.elapsed() > STEADY) {
            self.failures = 0;
        }
        let why = self.why.take();
        if !self.wanted {
            return self.show(Phase::Stopped, "Stopped".into());
        }
        if lock(&self.status.status).phase == Phase::Stopping {
            return self.launch(); // it was wanted again before it had stopped
        }
        self.failed(why.unwrap_or_else(|| Failed::new(Reason::Ended, format!("The engine ended: {how}"))));
    }

    /// The engine is wanted and there is none.
    fn failed(&mut self, why: Failed) {
        self.until = None;
        match why.reason {
            // Windows also keeps ranges of ports for itself, from one start to the next
            Reason::InUse | Reason::PermissionDenied if self.port != Some(0) => {
                self.taken = self.port.replace(0);
                self.launch();
            }
            // trying again changes nothing
            Reason::Config | Reason::NotStarted => self.show(Phase::Failed, why.message),
            _ => {
                let wait = RETRY[self.failures.min(RETRY.len() - 1)];
                self.failures += 1;
                self.until = Some(Instant::now() + wait);
                let end = log::tail(&lock(&self.status.status).log, LOG_END);
                self.set(|status| {
                    status.phase = Phase::Waiting;
                    status.text = format!("{} It is started again after {} s.", sentence(&why.message), wait.as_secs());
                    status.address = None;
                    status.log_end = Some(end).filter(|end| !end.is_empty());
                });
            }
        }
    }

    fn time_is_over(&mut self) {
        self.until = None;
        let Some(engine) = &self.engine else { return self.launch() }; // it has waited after a crash
        if self.wanted {
            let limit = START_LIMIT.as_secs();
            self.why = Some(Failed::new(Reason::Silent, format!("The engine was not ready within {limit} s.")));
        }
        engine.kill(); // its end is news
    }

    fn show(&self, phase: Phase, text: String) {
        self.set(|status| *status = Status { phase, text, address: None, log_end: None, ..status.clone() });
    }

    fn set(&self, change: impl FnOnce(&mut Status)) {
        change(&mut lock(&self.status.status));
        self.status.other.notify_all();
        (self.changed)();
    }
}

fn sentence(text: &str) -> String {
    let text = text.trim_end();
    if text.ends_with(['.', '!', '?']) {
        text.to_owned()
    } else {
        format!("{text}.")
    }
}

/// Have the engine make a project in `config` unless something is there. True when it did.
fn prepare(program: &Path, folder: &Path, config: &Path) -> Result<bool, Failed> {
    if fs::read_dir(config).is_ok_and(|mut files| files.next().is_some()) {
        return Ok(false);
    }
    let failed = |e: std::io::Error| Failed::new(Reason::NotStarted, format!("Cannot begin a project: {e}"));
    fs::create_dir_all(folder).map_err(failed)?;
    // the name of a node is also its name at the broker, where two of the same name throw each other out
    let instance = format!("opentag-{}", platform::computer_name());
    let mut init = child::command(program);
    init.args(["init", "--instance", &instance, "--config"]).arg(config).current_dir(folder);
    let done = init.output().map_err(failed)?;
    if !done.status.success() {
        let said = String::from_utf8_lossy(&done.stderr);
        return Err(Failed::new(Reason::Config, format!("Cannot begin a project: {}", said.trim())));
    }
    Ok(true)
}
