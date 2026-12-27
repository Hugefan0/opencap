//! Stands for the engine in the tests of the supervisor: it says and does what an engine can, on demand.
//!
//! `init` makes a project. `run` does what the next line of `behave`, beside the project, says; the last line goes for every
//! start after it. Each start adds a line with its port to `starts`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::time::Duration;
use std::{env, fs, thread};

use opentag_shared::child::{say, Failed, Line, Reason, SECRET_ENV};

fn main() {
    let args: Vec<String> = env::args().collect();
    let option = |name: &str| args.iter().position(|a| a == name).map(|i| args[i + 1].clone());
    let config = PathBuf::from(option("--config").expect("--config"));
    if args[1] == "init" {
        fs::create_dir_all(&config).unwrap();
        fs::write(config.join("opentag.db"), option("--instance").unwrap()).unwrap();
        return;
    }
    assert!(args[1] == "run" && args.iter().any(|a| a == "--child"), "{args:?}");
    let asked = option("--api-port").unwrap_or_else(|| "none".into());
    let folder = config.parent().unwrap();
    let starts = fs::read_to_string(folder.join("starts")).unwrap_or_default();
    fs::write(folder.join("starts"), format!("{starts}{asked}\n")).unwrap();
    let log = PathBuf::from(option("--log-file").unwrap());
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(log, "the last line of the log\n").unwrap();

    // a free port has the number 4000 here
    let port = asked.parse().ok().filter(|port| *port != 0).unwrap_or(4000);
    let ready = || say(&Line::Ready { port, version: env::var(SECRET_ENV).unwrap() }).unwrap();
    let refuse = |reason: Reason| {
        say(&Line::Failed(Failed::new(reason, format!("the {} of the test", reason.name())))).unwrap();
        exit(1)
    };
    match next(folder).as_str() {
        "good" => {
            ready();
            until_told();
        }
        "crash" => {
            ready();
            exit(3);
        }
        "slow" => until_told(), // to stop, before it was ready
        "last words" => {
            ready();
            until_told();
            thread::sleep(Duration::from_millis(300));
        }
        "taken" if asked != "0" => refuse(Reason::InUse),
        "taken" => {
            ready();
            until_told();
        }
        "config" => refuse(Reason::Config),
        "folder" => refuse(Reason::FolderInUse),
        other => panic!("no such engine: {other}"),
    }
}

fn next(folder: &Path) -> String {
    let file = folder.join("behave");
    let text = fs::read_to_string(&file).unwrap_or_else(|_| "good".into());
    match text.split_once('\n') {
        Some((now, later)) => {
            fs::write(file, later).unwrap();
            now.into()
        }
        None => text,
    }
}

fn until_told() {
    let _ = std::io::stdin().read_to_end(&mut Vec::new());
}
