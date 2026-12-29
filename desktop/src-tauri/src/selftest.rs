//! `--self-test REPORT` starts the app as a person would, on folders of its own: the launcher, the engine that came with the
//! app, and the web UI of that engine. It writes into the file whether that works and how long each step took, and ends with 0
//! or 1. The installers are tested with it once they are installed (`.github/workflows/desktop.yml`).

use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};
use std::{env, fs, process, thread};

use opentag_desktop_core::engine::Phase;
use opentag_desktop_core::instance::{claim, Claim};
use opentag_desktop_core::secrets::Memory;
use opentag_desktop_core::{Action, Paths, BUNDLED};
use serde_json::json;
use tauri::{AppHandle, WebviewWindow};

use crate::shell::{Shell, Start};
use crate::HasShell;

pub const FLAG: &str = "--self-test";
/// All of it, on the slowest computer that builds the installers.
const LIMIT: Duration = Duration::from_secs(90);

/// Pages that are ready: the launcher has drawn a state, and the web UI is signed in and has the project.
const LAUNCHER_READY: &str = "document.getElementById('foot').textContent !== ''";
const WEB_UI_READY: &str = "location.pathname === '/ui/' && !!sessionStorage.getItem('opentag.session') && \
                            !document.querySelector('dialog[open]') && document.body.innerText.includes('Connectivity')";
/// The web UI is a page from elsewhere: it asks for a command of the launcher, and Tauri has to refuse (D-786).
const COMMAND_REFUSED: &str =
    "(window.opentagAsked || (window.opentagAsked = window.__TAURI_INTERNALS__.invoke('state').then(\
     function () { window.opentagAnswer = 'answered'; }, function (e) { window.opentagAnswer = String(e); }))) && \
     /not allowed/.test(window.opentagAnswer)";

pub fn start(report: PathBuf) -> Result<Start, String> {
    let folder = env::temp_dir().join(format!("opentag-self-test-{}", process::id()));
    let mut paths = Paths::of_this_person()?;
    paths.config = folder.join("config");
    paths.data = folder.join("data");
    paths.config_home = folder.clone();
    let Claim::First(first) = claim(&paths.config, false).map_err(|e| e.to_string())? else {
        return Err(format!("somebody uses {}", folder.display()));
    };
    let begun = move |handle: AppHandle| {
        thread::spawn(move || {
            let (done, end) = channel();
            let tested = handle.clone();
            thread::spawn(move || done.send(test(&tested)));
            let answer = end.recv_timeout(LIMIT).unwrap_or(Err(format!("it took more than {} s", LIMIT.as_secs())));
            let ok = answer.is_ok();
            let version = env!("CARGO_PKG_VERSION");
            let text = match answer {
                Ok(ms) => json!({ "ok": true, "version": version, "ms": ms }),
                Err(problem) => json!({ "ok": false, "version": version, "problem": problem }),
            };
            println!("{text:#}");
            let written = fs::write(&report, format!("{text:#}\n"));
            handle.shell().app.quit();
            let _ = fs::remove_dir_all(&folder);
            process::exit(i32::from(!ok || written.is_err()));
        });
    };
    Ok(Start {
        paths,
        secrets: Box::new(Memory::default()),
        front: first.listen(),
        minimized: false,
        begun: Box::new(begun),
    })
}

/// What each step took, in milliseconds.
fn test(handle: &AppHandle) -> Result<serde_json::Value, String> {
    let shell = handle.shell();
    let launcher = timed("the launcher", || until_ready(|| shell.windows.launcher(), LAUNCHER_READY))?;
    let engine = timed("the engine", || shell.open(BUNDLED))?;
    let web_ui = timed("the web UI", || until_ready(|| shell.windows.engine(BUNDLED), WEB_UI_READY))?;
    let refused = timed("a command for the web UI", || until_ready(|| shell.windows.engine(BUNDLED), COMMAND_REFUSED))?;
    let stop = timed("stopping the engine", || stop(shell))?;
    Ok(json!({ "launcher": launcher, "engine": engine, "web_ui": web_ui, "refused": refused, "stop": stop }))
}

fn timed(what: &str, step: impl FnOnce() -> Result<(), String>) -> Result<u64, String> {
    let since = Instant::now();
    step().map_err(|problem| format!("{what}: {problem}"))?;
    Ok(since.elapsed().as_millis() as u64)
}

/// Ask a page until it says yes.
fn until_ready(window: impl Fn() -> Option<WebviewWindow>, ready: &str) -> Result<(), String> {
    let since = Instant::now();
    let question = format!("(function () {{ try {{ return {ready}; }} catch (e) {{ return String(e); }} }}())");
    let mut last = String::from("there is no window");
    while since.elapsed() < LIMIT / 3 {
        if let Some(window) = window() {
            let (tell, told) = channel();
            window.eval_with_callback(&question, move |answer| drop(tell.send(answer))).map_err(|e| e.to_string())?;
            last = told.recv_timeout(Duration::from_secs(1)).unwrap_or("the page does not answer".into());
            if last == "true" {
                return Ok(());
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(format!("the page is not ready ({last})"))
}

fn stop(shell: &Shell) -> Result<(), String> {
    shell.act(Action::StopEngine)?;
    let phase = || shell.app.state().engine.map(|engine| engine.phase);
    while phase() != Some(Phase::Stopped) {
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}
