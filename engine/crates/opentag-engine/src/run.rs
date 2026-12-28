//! `opentag-engine run`: load the project, poll, publish and serve the API until something says stop.
//!
//! Three callers: the command line, the Windows service (`winsvc`) and, with `--child`, a program that started the engine and
//! ends it again, the desktop app. That one gets one line on the standard output, that the engine is ready or why it is not
//! ([`opentag_shared::child`] has both ends of it).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use opentag_api::{ApiOptions, EngineView};
use opentag_core::accounts::Accounts;
use opentag_core::config::audit::{AuditLog, DEFAULT_RETENTION_DAYS, MAX_BYTES};
use opentag_core::config::loader::load_node;
use opentag_core::config::models::ApiCfg;
use opentag_core::config::{read_config, store, PollerConfig};
use opentag_core::metrics::METRICS;
use opentag_shared::child::{self, Failed, Line, Reason};
use opentag_shared::lock::FileLock;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tracing::{error, info, warn};

use crate::accounts;
use crate::logging::{self, To};
use crate::runtime::Poller;

#[derive(clap::Args, Default)]
pub struct Args {
    /// The folder of the project
    #[arg(short, long, default_value = "config")]
    pub config: PathBuf,
    /// Poll only this channel/site (repeatable); for per-site cut-over
    #[arg(long)]
    pub site: Vec<String>,
    /// Serve the API on this port instead of `api.port`; 0 takes one that is free
    #[arg(long, value_name = "PORT")]
    pub api_port: Option<u16>,
    /// Write the log to this file. At 10 MB it becomes `<FILE>.1` and a new one begins
    #[arg(long, value_name = "FILE")]
    pub log_file: Option<PathBuf>,
    /// For a program that starts the engine, such as the desktop app: say on the standard output when it is ready, listen on
    /// 127.0.0.1 only, and stop when the standard input closes. Needs the secret that program signs in with in OPENTAG_APP_SECRET
    #[arg(long)]
    pub child: bool,
    /// What was in [`child::SECRET_ENV`]: `main` takes it out of the environment, where a setting of the project could name it.
    #[arg(skip)]
    pub secret: Option<String>,
}

/// The runtime `run` works on: as many threads as the node's setting says (D-782). Without it tokio takes
/// `TOKIO_WORKER_THREADS`, else the CPUs the process may use (affinity and, on Linux, the cgroup quota). The settings
/// are read here once, before there is a runtime; what is wrong with them `run` says.
pub fn runtime(config: &Path) -> std::io::Result<tokio::runtime::Runtime> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    if let Some(n) = load_node(config).ok().and_then(|node| node.runtime.worker_threads) {
        builder.worker_threads(n);
    }
    builder.build()
}

/// `run` as a command.
pub async fn command(args: Args) -> Result<i32> {
    if args.child {
        return Ok(as_child(&args).await);
    }
    let ready = |_port| {
        #[cfg(unix)]
        crate::sdnotify::notify("READY=1\nSTATUS=running");
    };
    run(&args, signal(), ready).await?;
    Ok(0)
}

async fn as_child(args: &Args) -> i32 {
    let (left, parent) = oneshot::channel();
    child::when_parent_leaves(move || {
        let _ = left.send(());
        // there may be nobody left to end an engine that hangs
        thread::sleep(child::STOP_LIMIT);
        process::exit(1);
    });
    let stop = async {
        tokio::select! {
            _ = parent => "parent",
            signal = signal() => signal,
        }
    };
    // a parent that does not listen any more is one that has left: that stops the engine
    let ready = |port| drop(child::say(&Line::Ready { port, version: env!("CARGO_PKG_VERSION").into() }));
    match run(args, stop, ready).await {
        Ok(()) => 0,
        Err(failed) => {
            let _ = child::say(&Line::Failed(failed));
            1
        }
    }
}

/// Run until `stop` resolves; it names what stopped the engine. `ready` is called with the port of the API once the
/// configuration is loaded, the devices are polled and the API listens.
pub async fn run(args: &Args, stop: impl Future<Output = &'static str>, ready: impl FnOnce(u16)) -> Result<(), Failed> {
    let moved = store::move_in(&args.config);
    let read = read_config(&args.config).await;
    let (revision, loaded) = read.map_err(|e| Failed::new(Reason::Config, e.to_string()))?;
    let known = |site: &&String| loaded.channels.iter().any(|c| c.name == **site);
    let unknown: Vec<&str> = args.site.iter().filter(|site| !known(site)).map(String::as_str).collect();
    if !unknown.is_empty() {
        return Err(Failed::new(Reason::Config, format!("unknown site(s): {}", unknown.join(", "))));
    }
    let to = match &args.log_file {
        Some(file) => To::File(file),
        None if args.child => To::Stderr,
        None => To::Stdout,
    };
    logging::configure(&loaded.poller.log_level, Some(&loaded.poller.instance), to);
    logging::log_panics();
    match moved {
        Ok(files) if !files.is_empty() => info!(?files, database = store::DB_FILE, "config.moved_in"),
        Ok(_) => {}
        // a read-only volume: it runs with the files, and nothing can be changed there
        Err(e) => {
            warn!(error = %e, detail = "the configuration stays in its files and cannot be changed here", "config.not_moved_in")
        }
    }

    let threads = tokio::runtime::Handle::current().metrics().num_workers();
    METRICS.engine_worker_threads.set(threads.try_into().unwrap_or(i64::MAX));
    let _outbox = hold_outbox(Path::new(&loaded.poller.saf.path), args.child)?;
    let node = loaded.poller.clone();
    let secret = secret_of_the_parent(args)?;
    // The process does not run without its API: every way the API cannot start is one `api.bind_failed` line (D-079).
    let listener = open_api(&node.api, args).await.inspect_err(|failed| {
        let port = args.api_port.map_or(node.api.port, i64::from);
        error!(bind = %node.api.bind, port, reason = failed.reason.name(), error = %failed, "api.bind_failed");
    })?;
    let address = listener.local_addr().map_err(|e| Failed::new(Reason::Io, e.to_string()))?;
    let accounts = accounts::open(&args.config, &node.api);
    let auth = accounts::auth(&accounts, address, secret);

    let only = Some(args.site.clone()).filter(|sites| !sites.is_empty());
    let poller = Poller::new(args.config.clone(), (revision, loaded), only, opentag_drivers::default_factory());
    poller.start().await.map_err(|e| Failed::new(Reason::Other, format!("{e:#}")))?;
    poller.spawn_supervisor();
    #[cfg(unix)]
    let watchdog = watchdog(&poller);

    let options = api_options(args, &node, &poller, &accounts);
    let audit = options.audit_log.clone().expect("api_options makes one");
    if !args.child {
        accounts::make_those_of_the_start(&accounts, &node.api, &audit).await;
        accounts::warn_when_locked(&accounts, &auth, &audit, address, &args.config);
    }
    let (close, closed) = oneshot::channel::<()>();
    let until_closed = async move { drop(closed.await) };
    let api = tokio::spawn(opentag_api::serve(
        listener,
        opentag_api::router(poller.clone() as Arc<dyn EngineView>, auth.clone(), options),
        until_closed,
    ));
    let (health, open_mode, people) = (poller.health(), auth.is_open(), accounts.overview().accounts);
    info!(bind = %address.ip(), port = address.port(), open_mode, accounts = people, health = %health["status"], "api_started");
    let accounts_watched = accounts::watch(auth, audit, args.config.clone());
    ready(address.port());

    let signal = until(stop, &poller).await;
    info!(signal, "poller_stopping");
    // before the API gets the time to end its requests: nothing goes out to the network of the plant in these seconds
    poller.close_discovery().await;
    #[cfg(unix)]
    {
        crate::sdnotify::notify("STOPPING=1");
        if let Some(watchdog) = watchdog {
            watchdog.abort();
        }
    }
    accounts_watched.abort();
    let _ = close.send(());
    let _ = tokio::time::timeout(Duration::from_secs(5), api).await;
    poller.stop().await;
    Ok(())
}

/// Two engines on one outbox send its messages twice, and on one audit log they break its chain. Another one that was started on
/// purpose, for other sites of the project, is only warned about; a child is started by a program that then has two of them.
fn hold_outbox(outbox: &Path, child: bool) -> Result<Option<FileLock>, Failed> {
    let mut path = outbox.as_os_str().to_owned();
    path.push(".lock");
    let path = PathBuf::from(path);
    match FileLock::take(&path) {
        Ok(None) if child => Err(Failed::new(
            Reason::FolderInUse,
            format!("another opentag engine uses {}: stop it first", outbox.display()),
        )),
        Ok(None) => {
            warn!(path = %outbox.display(), detail = "another engine uses this outbox; give each its own saf.path", "outbox.shared");
            Ok(None)
        }
        Ok(held) => Ok(held),
        // the outbox itself says what is wrong with its folder
        Err(e) => {
            warn!(path = %path.display(), error = %e, "outbox.not_locked");
            Ok(None)
        }
    }
}

/// What the program that started the engine signs in with, `None` without such a program.
fn secret_of_the_parent(args: &Args) -> Result<Option<&str>, Failed> {
    if !args.child {
        return Ok(None);
    }
    let secret = args.secret.as_deref().filter(|secret| !secret.is_empty());
    let missing = || Failed::new(Reason::Config, format!("--child needs a secret in {}", child::SECRET_ENV));
    secret.map(Some).ok_or_else(missing)
}

/// The socket of the API.
async fn open_api(cfg: &ApiCfg, args: &Args) -> Result<TcpListener, Failed> {
    let bind = if args.child { "127.0.0.1" } else { &*cfg.bind };
    let port = args.api_port.map_or_else(|| u16::try_from(cfg.port), Ok);
    let port = port.map_err(|_| Failed::new(Reason::Config, "api.port out of range"))?;
    opentag_api::bind_api(bind, port).await
}

/// What the API needs of this node. One audit log for the changes of the configuration and of the accounts and for the PLC writes:
/// the chain of its lines has one end.
#[cfg_attr(not(feature = "writes"), allow(unused_variables))]
fn api_options(args: &Args, node: &PollerConfig, poller: &Arc<Poller>, accounts: &Arc<Accounts>) -> ApiOptions {
    // relative to the working directory; empty keeps none
    let audit_path = Some(node.api.audit_log.as_str()).filter(|path| !path.is_empty()).map(PathBuf::from);
    let retention = audit_retention_days(node.writes.audit_retention_days);
    let audit_log = Arc::new(AuditLog::with_limits(audit_path.clone(), MAX_BYTES, retention));
    #[cfg(feature = "writes")]
    let write_service = {
        let people = accounts::people(accounts.clone(), args.child);
        write_service(&args.config, poller, people, &audit_log, audit_path.is_some())
    };
    ApiOptions {
        config_dir: Some(args.config.clone()),
        #[cfg(feature = "writes")]
        writes: Some(write_service),
        audit_path,
        audit_log: Some(audit_log),
        cors_origins: node.api.cors_origins.clone(),
        import_max_bytes: usize::try_from(node.api.max_import_bytes).ok(),
        ..ApiOptions::default()
    }
}

/// The retention of rotated audit files: the node's setting, never below the year RFC 0002 §11 asks for.
fn audit_retention_days(configured: i64) -> u64 {
    u64::try_from(configured).unwrap_or(0).max(DEFAULT_RETENTION_DAYS)
}

/// The write path (RFC 0002), and what the node says about it when it starts.
#[cfg(feature = "writes")]
fn write_service(
    config: &Path,
    poller: &Arc<Poller>,
    people: opentag_core::writes::service::People,
    audit_log: &Arc<AuditLog>,
    has_audit: bool,
) -> Arc<opentag_core::writes::service::WriteService> {
    use opentag_core::writes::service::WriteService;
    let kill_file = config.join("writes.disabled");
    let writes = WriteService::new(poller.clone(), people, audit_log.clone(), poller.writes_cfg(), kill_file, None);
    poller.set_write_service(writes.clone());
    let status = writes.status();
    if status["enabled"] != true {
        info!(detail = "this build has the write path and writes.enabled is false: nothing can write", "writes.built");
    } else {
        info!(
            interfaces = %status["interfaces"],
            kill_switch = %status["kill_switch"],
            audit = has_audit,
            detail = "this node can write to PLCs where a tag grants it (RFC 0002)",
            "writes.enabled"
        );
        if !has_audit {
            error!(
                reason = "invalid",
                "writes.enabled but api.audit_log is empty: every write is refused until the node keeps an audit log"
            );
        }
    }
    writes.audit_node_state("start");
    writes
}

/// Tell systemd that the engine is alive, as often as the unit asks for: the runtime runs this task and the poller still
/// answers. A lock that is held for ever or a runtime that hangs stops the messages, and systemd starts the unit again.
#[cfg(unix)]
fn watchdog(poller: &Arc<Poller>) -> Option<tokio::task::JoinHandle<()>> {
    let every = crate::sdnotify::watchdog_interval()?;
    info!(interval_s = every.as_secs_f64(), "watchdog_started");
    let poller = poller.clone();
    Some(tokio::spawn(async move {
        loop {
            let asked = poller.clone();
            let answer = tokio::task::spawn_blocking(move || EngineView::health(&*asked));
            match tokio::time::timeout(Duration::from_secs(10), answer).await {
                Ok(Ok(_)) => crate::sdnotify::notify("WATCHDOG=1"),
                _ => error!("watchdog.no_answer"),
            }
            tokio::time::sleep(every).await;
        }
    }))
}

/// Wait for `stop`; SIGHUP reloads the configuration meanwhile.
#[cfg(unix)]
async fn until(stop: impl Future<Output = &'static str>, poller: &Arc<Poller>) -> &'static str {
    use crate::sdnotify::notify;
    use tokio::signal::unix::{signal, SignalKind};
    let mut hup = signal(SignalKind::hangup()).expect("SIGHUP handler");
    tokio::pin!(stop);
    loop {
        tokio::select! {
            why = &mut stop => return why,
            _ = hup.recv() => {
                notify("RELOADING=1\nSTATUS=reloading the config");
                let _ = poller.reload().await;
                notify("READY=1\nSTATUS=running");
            }
        }
    }
}

#[cfg(not(unix))]
async fn until(stop: impl Future<Output = &'static str>, _: &Arc<Poller>) -> &'static str {
    stop.await
}

/// Ctrl+C, and on Unix SIGTERM.
async fn signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
        tokio::select! {
            _ = term.recv() => "SIGTERM",
            _ = int.recv() => "SIGINT",
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "ctrl-c"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_configured_audit_retention_is_honoured_and_never_below_a_year() {
        assert_eq!(audit_retention_days(730), 730);
        assert_eq!(audit_retention_days(365), 365);
        assert_eq!(audit_retention_days(30), 365);
        assert_eq!(audit_retention_days(-1), 365);
    }

    /// The process does not run without its API (D-079): each of these ends `run` before anything is started.
    #[tokio::test]
    async fn run_fails_with_a_reason_when_the_api_cannot_start() {
        let dir = std::env::temp_dir().join(format!("opentag-bindfail-{}", process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("project.json"), r#"{"version": 2, "channels": []}"#).unwrap();
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = taken.local_addr().unwrap().port();
        let saf = dir.join("saf.sqlite");
        for (api, reason) in [
            (format!("{{bind: 127.0.0.1, port: {port}}}"), Reason::InUse),
            ("{bind: no-such-name.invalid, port: 0}".to_string(), Reason::BadAddress),
            ("{bind: 127.0.0.1, port: 70000}".to_string(), Reason::Config),
        ] {
            let node = format!("api: {api}\nsaf: {{path: '{}'}}\n", saf.display());
            drop(store::import(&dir, "node.yaml", &node, &store::system("test")).unwrap());
            let args = Args { config: dir.clone(), ..Args::default() };
            let failed = run(&args, std::future::pending(), |_| panic!("must not become ready: {api}")).await;
            assert_eq!(failed.unwrap_err().reason, reason, "{api}");
        }
        let args = Args { config: dir.clone(), child: true, ..Args::default() };
        let failed = run(&args, std::future::pending(), |_| panic!("must not become ready")).await.unwrap_err();
        assert_eq!(failed, Failed::new(Reason::Config, "--child needs a secret in OPENTAG_APP_SECRET"));
        let args = Args { config: dir.clone(), site: vec!["Nowhere".into()], ..Args::default() };
        let failed = run(&args, std::future::pending(), |_| panic!("must not become ready")).await.unwrap_err();
        assert_eq!(failed, Failed::new(Reason::Config, "unknown site(s): Nowhere"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
