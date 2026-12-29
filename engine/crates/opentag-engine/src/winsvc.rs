//! The engine as a native Windows service (#57), without a wrapper such as WinSW:
//!
//! ```text
//! opentag-engine service install [--config DIR] [--account A]  # register: automatic start, restart on failure
//! opentag-engine service uninstall                # stop if running, then remove
//! opentag-engine service start | stop | status    # wait for RUNNING / STOPPED; status exits 0 only when running
//! opentag-engine service prepare [--account A]    # create the ProgramData layout, ACLs and a starter config
//! opentag-engine service run [--config DIR]       # what the service control manager starts
//! ```
//!
//! - **Account:** `LocalService` by default (no password, low privilege; RT-05, RT-08). `--account
//!   NetworkService|LocalSystem|DOMAIN\user` (with `--password`, or `OPENTAG_SERVICE_PASSWORD`) change it.
//! - **ACLs:** `%ProgramData%\opentag` and its `config`, `data` and `logs` folders do not inherit
//!   from ProgramData; only Administrators, SYSTEM and the service account get access (`svcplan.rs`).
//!   The service account may modify `config`, `data` and `logs` but only read the root, where the
//!   secrets file `opentag.env` lives (`KEY=VALUE` lines, loaded before the engine starts).
//! - **Layout:** `%ProgramData%\opentag\` is the working directory, so relative paths in
//!   `node.yaml` (the outbox `data/saf.sqlite`) land there; the config defaults to its
//!   `config\` and the log goes to `logs\opentag-engine.log` (JSON lines, a service has no console).
//! - **Stop and shutdown** become the same clean stop as SIGTERM on Linux: the API stops, the
//!   poller stops, the outbox is kept and the `offline` status is published.
//! - **Recovery:** restart after 5 s, 5 s, then 30 s; the failure count resets after a day, and a
//!   non-zero exit counts as a failure too.
//! - **Event log:** source `opentag-engine` under Application, registered with `reg add` (`EventCreate.exe` as its
//!   message file, which shows the text as written; events go through `Write-EventLog`). It writes "started", "stopped" and the
//!   error that ended a failed run.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};
use clap::Subcommand;
use windows_service::service::{
    ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept, ServiceErrorControl,
    ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState,
    ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use crate::lanes::Runtimes;
use crate::run;
use crate::svcplan::{self, Account};

pub const SERVICE_NAME: &str = "opentag-engine";
const DISPLAY_NAME: &str = "opentag engine";
const DESCRIPTION: &str =
    "opentag PLC connectivity server: reads PLCs and serves their values to SCADA, MQTT, databases and the web";

#[derive(Subcommand)]
pub enum ServiceCmd {
    /// Register the service (automatic start, restart on failure, event log source).
    Install {
        /// Config directory the service reads [default: %ProgramData%\opentag\config]
        #[arg(short, long)]
        config: Option<PathBuf>,
        /// Account the service runs as: LocalService (default), NetworkService, LocalSystem or DOMAIN\user
        #[arg(long, default_value = "LocalService")]
        account: String,
        /// Password of a DOMAIN\user account [env: OPENTAG_SERVICE_PASSWORD]
        #[arg(long)]
        password: Option<String>,
    },
    /// Stop the service if it runs, then remove it and its event log source (the data stays).
    Uninstall,
    /// Start the service and wait until it runs.
    Start,
    /// Stop the service and wait until it has stopped.
    Stop,
    /// Print the service state; exit 0 if it runs, 3 if it is stopped or starting, 4 if it is not installed.
    Status,
    /// Create the ProgramData layout with its ACLs and a starter config if there is none (what the
    /// installers run; `service install` does it too).
    Prepare {
        #[arg(long, default_value = "LocalService")]
        account: String,
    },
    /// Run as the service (the service control manager starts this; not for a console).
    Run {
        #[arg(short, long)]
        config: Option<PathBuf>,
    },
}

/// `%ProgramData%\opentag`.
pub fn program_data() -> PathBuf {
    std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
        .join("opentag")
}

fn config_or_default(config: Option<PathBuf>) -> Result<PathBuf> {
    let dir = config.unwrap_or_else(|| program_data().join("config"));
    // The service starts in another directory: store an absolute path.
    std::path::absolute(&dir).with_context(|| format!("config directory {}", dir.display()))
}

pub fn dispatch(action: ServiceCmd) -> Result<i32> {
    match action {
        ServiceCmd::Install { config, account, password } => {
            let password = password.or_else(|| std::env::var("OPENTAG_SERVICE_PASSWORD").ok());
            install(&config_or_default(config)?, &Account::parse(&account), password).map(|()| 0)
        }
        ServiceCmd::Uninstall => uninstall().map(|()| 0),
        ServiceCmd::Start => start().map(|()| 0),
        ServiceCmd::Stop => stop().map(|()| 0),
        ServiceCmd::Status => status(),
        ServiceCmd::Prepare { account } => {
            prepare_layout(&Account::parse(&account))?;
            println!("prepared {}", program_data().display());
            Ok(0)
        }
        ServiceCmd::Run { config } => {
            let _ = CONFIG.set(config_or_default(config)?);
            service_dispatcher::start(SERVICE_NAME, ffi_service_main)
                .context("not started by the service control manager (use `service install`, then `sc start`)")?;
            Ok(*EXIT_CODE.get().unwrap_or(&0))
        }
    }
}

/// Run a Windows tool and fail with its output if it exits non-zero.
fn run_tool(program: &str, args: &[String]) -> Result<()> {
    use std::os::windows::process::CommandExt as _;
    let out = std::process::Command::new(program)
        .args(args)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .with_context(|| format!("run {program}"))?;
    if !out.status.success() {
        bail!(
            "{program} {} exited {:?}: {}{}",
            args.join(" "),
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// `%ProgramData%\opentag` with `config`, `data` and `logs`, the ACLs of RT-05 and, if the default config
/// directory has no configuration, a starter project v2. Idempotent: run again on an upgrade, it only
/// re-applies the ACLs and never overwrites a file.
fn prepare_layout(account: &Account) -> Result<()> {
    let base = program_data();
    for dir in ["config", "data", "logs"] {
        std::fs::create_dir_all(base.join(dir))?;
    }
    for call in svcplan::icacls_calls(&base.to_string_lossy(), account) {
        run_tool("icacls", &call).context("set the folder permissions")?;
    }
    let config = base.join("config");
    if opentag_core::config::init::existing(&config).is_none() {
        svcplan::make_starter(&config)?;
    }
    Ok(())
}

fn install(config: &Path, account: &Account, password: Option<String>) -> Result<()> {
    if matches!(account, Account::Named(_)) && password.is_none() {
        eprintln!("note: no --password for the account; fine for a managed service account, otherwise the service cannot start");
    }
    if !opentag_core::config::is_v2(config) && config != program_data().join("config") {
        eprintln!("note: {} has no project yet; the service will fail to start until it does", config.display());
    }
    if config != program_data().join("config") && account.icacls_name().is_some() {
        eprintln!(
            "note: {} is outside {}: give the service account read access to it yourself (icacls)",
            config.display(),
            program_data().display()
        );
    }
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .context("open the service control manager (run as Administrator)")?;
    let info = ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from(DISPLAY_NAME),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: std::env::current_exe()?,
        launch_arguments: vec!["service".into(), "run".into(), "--config".into(), config.as_os_str().to_owned()],
        dependencies: vec![],
        account_name: account.scm_name().map(OsString::from),
        account_password: password.map(OsString::from),
    };
    let service = manager
        .create_service(&info, ServiceAccess::CHANGE_CONFIG | ServiceAccess::QUERY_STATUS | ServiceAccess::START)
        .context("create the service")?;
    service.set_description(DESCRIPTION)?;
    let restart = |secs| ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(secs) };
    service.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 3600)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![restart(5), restart(5), restart(30)]),
    })?;
    service.set_failure_actions_on_non_crash_failures(true)?;
    eventlog::register().context("register the event log source")?;
    prepare_layout(account)?;
    println!(
        "installed {SERVICE_NAME} (account {}): config {}, working directory {}; start it with `service start`",
        account.scm_name().unwrap_or_else(|| "LocalSystem".into()),
        config.display(),
        program_data().display()
    );
    Ok(())
}

fn uninstall() -> Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .context("open the service control manager (run as Administrator)")?;
    let service = manager
        .open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE)
        .context("open the service (is it installed?)")?;
    if service.query_status()?.current_state != ServiceState::Stopped {
        let _ = service.stop();
        let deadline = Instant::now() + Duration::from_secs(60);
        while service.query_status()?.current_state != ServiceState::Stopped && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    service.delete()?;
    drop(service);
    let _ = eventlog::unregister();
    println!("removed {SERVICE_NAME}; config, outbox and logs stay in {}", program_data().display());
    Ok(())
}

fn open(access: ServiceAccess) -> Result<windows_service::service::Service> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .context("open the service control manager")?;
    manager
        .open_service(SERVICE_NAME, access)
        .with_context(|| format!("open the service {SERVICE_NAME} (is it installed? run as Administrator)"))
}

fn state_name(state: ServiceState) -> &'static str {
    match state {
        ServiceState::Stopped => "STOPPED",
        ServiceState::StartPending => "START_PENDING",
        ServiceState::StopPending => "STOP_PENDING",
        ServiceState::Running => "RUNNING",
        ServiceState::ContinuePending => "CONTINUE_PENDING",
        ServiceState::PausePending => "PAUSE_PENDING",
        ServiceState::Paused => "PAUSED",
    }
}

/// Poll the state until `want` or the timeout; a start that falls back to STOPPED is reported at once.
fn wait_state(service: &windows_service::service::Service, want: ServiceState, secs: u64) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let status = service.query_status()?;
        if status.current_state == want {
            return Ok(());
        }
        if want == ServiceState::Running && status.current_state == ServiceState::Stopped {
            bail!("the service stopped while starting (exit code {:?}); see logs\\opentag-engine.log and the Application event log", status.exit_code);
        }
        if Instant::now() >= deadline {
            bail!("timed out after {secs} s: the service is {}", state_name(status.current_state));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn start() -> Result<()> {
    let service = open(ServiceAccess::QUERY_STATUS | ServiceAccess::START)?;
    if service.query_status()?.current_state != ServiceState::Running {
        service.start::<OsString>(&[]).context("start the service")?;
    }
    wait_state(&service, ServiceState::Running, 60)?;
    println!("{SERVICE_NAME} is running");
    Ok(())
}

fn stop() -> Result<()> {
    let service = open(ServiceAccess::QUERY_STATUS | ServiceAccess::STOP)?;
    if service.query_status()?.current_state != ServiceState::Stopped {
        service.stop().context("stop the service")?;
    }
    wait_state(&service, ServiceState::Stopped, 60)?;
    println!("{SERVICE_NAME} is stopped");
    Ok(())
}

fn status() -> Result<i32> {
    let service = match open(ServiceAccess::QUERY_STATUS) {
        Ok(s) => s,
        Err(e) => {
            println!("NOT_INSTALLED ({e:#})");
            return Ok(4);
        }
    };
    let state = service.query_status()?.current_state;
    println!("{}", state_name(state));
    Ok(if state == ServiceState::Running { 0 } else { 3 })
}

/// `opentag.env` in the ProgramData root, loaded into the process environment before the engine
/// starts: the Windows twin of `EnvironmentFile=` (the MQTT password). Not writable by the
/// service account (RT-05).
fn load_env_file(base: &Path) {
    if let Ok(text) = std::fs::read_to_string(base.join("opentag.env")) {
        for (key, value) in opentag_core::config::ui_env::parse_env(&text) {
            std::env::set_var(key, value);
        }
    }
}

static CONFIG: OnceLock<PathBuf> = OnceLock::new();
static EXIT_CODE: OnceLock<i32> = OnceLock::new();

define_windows_service!(ffi_service_main, service_main);

fn service_main(_args: Vec<OsString>) {
    let code = match run_service() {
        Ok(code) => code,
        Err(e) => {
            eventlog::report(eventlog::Level::Error, &format!("{SERVICE_NAME} failed: {e:#}"));
            1
        }
    };
    let _ = EXIT_CODE.set(code);
}

fn run_service() -> Result<i32> {
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown | ServiceControl::Preshutdown => {
            let _ = stop_tx.send(true);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let status = service_control_handler::register(SERVICE_NAME, handler)?;
    let set = move |state, accept, code: u32, wait: Duration| {
        let _ = status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accept,
            exit_code: ServiceExitCode::Win32(code),
            checkpoint: 0,
            wait_hint: wait,
            process_id: None,
        });
    };
    set(ServiceState::StartPending, ServiceControlAccept::empty(), 0, Duration::from_secs(30));

    let base = program_data();
    for dir in ["data", "logs"] {
        std::fs::create_dir_all(base.join(dir))?;
    }
    std::env::set_current_dir(&base)?;
    load_env_file(&base);
    let config = CONFIG.get().cloned().unwrap_or_else(|| base.join("config"));
    opentag_core::config::ui_env::load_ui_env(&config); // the secrets that were typed into the web UI

    let stop = async move {
        let _ = stop_rx.wait_for(|stop| *stop).await;
        set(ServiceState::StopPending, ServiceControlAccept::empty(), 0, Duration::from_secs(30));
        "service stop"
    };
    let ready = move |_port| {
        set(ServiceState::Running, ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN, 0, Duration::ZERO);
        eventlog::report(eventlog::Level::Info, &format!("{SERVICE_NAME} started (config {})", config_label()));
    };
    let runtimes = Runtimes::of_the_engine(&config)?;
    let log_file = Some(base.join("logs").join("opentag-engine.log"));
    let args = run::Args { config, log_file, ..run::Args::default() };
    let result = runtimes.block_on(run::run(&args, &runtimes.lanes(), stop, ready));
    runtimes.shutdown(Duration::from_secs(2));
    let code = match result {
        Ok(()) => {
            eventlog::report(eventlog::Level::Info, &format!("{SERVICE_NAME} stopped"));
            0
        }
        Err(e) => {
            eventlog::report(eventlog::Level::Error, &format!("{SERVICE_NAME} stopped on an error: {e}"));
            1
        }
    };
    set(ServiceState::Stopped, ServiceControlAccept::empty(), code as u32, Duration::ZERO);
    Ok(code)
}

fn config_label() -> String {
    CONFIG.get().map(|p| p.display().to_string()).unwrap_or_default()
}

/// The Application event log source `opentag-engine`, through Windows' own `eventcreate.exe`
/// and `reg.exe`: the workspace forbids `unsafe` (no FFI to ReportEventW), and `eventcreate`
/// writes the events (its executable is the message file, in which ids 1–1000 show the text as written); the source key itself is created by `reg add`.
mod eventlog {
    use std::io;
    use std::os::windows::process::CommandExt as _;
    use std::process::Command;

    use super::SERVICE_NAME;

    const KEY: &str = r"HKLM\SYSTEM\CurrentControlSet\Services\EventLog\Application\opentag-engine";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    pub enum Level {
        Info,
        Error,
    }

    /// Registers the source and writes an "installed" event; needs an elevated prompt. The source is created
    /// here with `reg add` (the values `eventcreate` itself writes: its own executable as the message file and
    /// the three event types), never by `eventcreate`, whose first run both creates the key and writes the
    /// event and answers `Access is denied` when the second step fails after the first has left the key (CI,
    /// D-174). When the key is there nothing is created again. The "installed" event is best effort: a failure
    /// is printed, not returned. When the key cannot be created, the error carries the whole command output,
    /// whether the process is elevated and whether the key exists.
    pub fn register() -> io::Result<()> {
        if source_exists() != Ok(true) {
            let created = run(Command::new("reg").args([
                "add",
                KEY,
                "/v",
                "EventMessageFile",
                "/t",
                "REG_EXPAND_SZ",
                "/d",
                r"%SystemRoot%\System32\EventCreate.exe",
                "/f",
            ]))
            .and_then(|()| {
                run(Command::new("reg").args(["add", KEY, "/v", "TypesSupported", "/t", "REG_DWORD", "/d", "7", "/f"]))
            });
            if let Err(e) = created {
                let groups = capture(Command::new("whoami").arg("/groups"));
                let key = source_exists();
                return Err(io::Error::other(crate::svcdiag::register_failure(
                    &e.to_string(),
                    groups.as_deref().map_err(String::as_str),
                    key.as_ref().map(|b| *b).map_err(String::as_str),
                )));
            }
        }
        if let Err(e) = write(Level::Info, &format!("{SERVICE_NAME} service installed")) {
            eprintln!("note: the event source {SERVICE_NAME} is registered; the installed event was not written: {e}");
        }
        Ok(())
    }

    /// Is the source's registry key there? `reg query` ends 1 when it is not (and says so), and anything else
    /// it prints on a failure is returned as the error.
    fn source_exists() -> Result<bool, String> {
        let out = Command::new("reg")
            .args(["query", KEY])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("reg query: {e}"))?;
        if out.status.success() {
            return Ok(true);
        }
        let err = String::from_utf8_lossy(&out.stderr);
        if out.status.code() == Some(1) && err.contains("unable to find") {
            return Ok(false);
        }
        Err(crate::svcdiag::command_failure(
            &format!("reg query {KEY}"),
            out.status.code(),
            &String::from_utf8_lossy(&out.stdout),
            &err,
        ))
    }

    fn capture(cmd: &mut Command) -> Result<String, String> {
        let out = cmd.creation_flags(CREATE_NO_WINDOW).output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    /// Removes the source; not being there is not an error (uninstalling twice, or after a failed install).
    pub fn unregister() -> io::Result<()> {
        if source_exists() == Ok(false) {
            return Ok(());
        }
        run(Command::new("reg").args(["delete", KEY, "/f"]))
    }

    /// Write one event; a failure (no rights, source missing) is ignored.
    pub fn report(level: Level, text: &str) {
        let _ = write(level, text);
    }

    /// `eventcreate` refuses a source it did not register itself ("used to identify custom
    /// applications only", seen in CI on the key made by `reg add`), so the event is written by Windows
    /// PowerShell's `Write-EventLog`, which takes any registered source. The text goes through the
    /// environment, not the command line, so no quoting can change it.
    fn write(level: Level, text: &str) -> io::Result<()> {
        let (kind, id) = match level {
            Level::Info => ("Information", "1"),
            Level::Error => ("Error", "2"),
        };
        let script = format!(
            "Write-EventLog -LogName Application -Source '{SERVICE_NAME}' -EntryType {kind} -EventId {id} \
             -Message $env:OPENTAG_EVENT_TEXT -ErrorAction Stop"
        );
        run(Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &script])
            .env("OPENTAG_EVENT_TEXT", text))
    }

    /// Run a command; a failure carries the command line, its exit code and both outputs.
    fn run(cmd: &mut Command) -> io::Result<()> {
        let out = cmd.creation_flags(CREATE_NO_WINDOW).output()?;
        if out.status.success() {
            Ok(())
        } else {
            let line = std::iter::once(cmd.get_program())
                .chain(cmd.get_args())
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ");
            Err(io::Error::other(crate::svcdiag::command_failure(
                &line,
                out.status.code(),
                &String::from_utf8_lossy(&out.stdout),
                &String::from_utf8_lossy(&out.stderr),
            )))
        }
    }
}
