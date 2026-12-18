//! `opencap-engine`: the Rust engine binary.
//!
//! ```text
//! opencap-engine check [--config DIR] [--site NAME] [-v]   # block plan + estimated cycle time
//! opencap-engine read "Site 008/Device1" [--tag FLOW_1]    # one read, print values, no MQTT
//! opencap-engine identity "Site 008/Device1"               # vendor/model if the device reports it
//! opencap-engine field-check "Site 008/Device1"            # first check against a real device, with a report
//! opencap-engine run [--config DIR] [--site NAME ...]      # poll, publish, serve the API
//! opencap-engine drivers                                   # drivers this build implements (JSON)
//! opencap-engine service install|uninstall|run [--config]  # Windows: a native service (#57)
//! ```
//!
//! Under systemd (`deploy/opencapd.service`, `Type=notify`) `run` reports readiness once the
//! config is loaded and the API listens, and reload/stop progress (`sdnotify`).
//!
//! Reads the same config directory as the Python `opencap` CLI.

mod check;
mod fieldcheck;
mod healthcheck;
mod logging;
mod projsync;
mod redundancy;
mod runtime;
#[cfg(unix)]
mod sdnotify;
mod streams_dead;
mod streams_kafka;
mod streams_mssql;
mod streams_mysql;
mod streams_nats;
mod streams_out;
mod streams_pg;
mod streams_sink;
mod support;
#[cfg(any(windows, test))]
mod svcdiag;
#[cfg(any(windows, test))]
mod svcplan;
mod systags;
#[cfg(windows)]
mod winsvc;
mod witness;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context as _, Result};
use clap::{Parser, Subcommand};
use tracing::{error, info};

use opencap_api::EngineView as _;
use opencap_core::config::{load_config, Channel, Device};
use opencap_core::registry::plan_device;
use opencap_core::store::TagStore;
use opencap_core::worker::{ChannelWorker, WorkerOptions};

#[derive(Parser)]
#[command(name = "opencap-engine", version, about = "opencap Rust engine: read-only PLC poller -> MQTT")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum TagsCmd {
    /// Write a configured device's tags as a KEPServerEX tag CSV
    Export {
        /// `<channel>/<device>`, e.g. `Plant A/PLC1`
        device: String,
        /// CSV file to write
        out: PathBuf,
        #[arg(short, long, default_value = "config")]
        config: PathBuf,
    },
    /// Preview the tags a template (TAG-09) would make for a device: each tag, and the ones its driver cannot plan.
    /// Writes nothing; `POST /api/v1/devices/{id}/tags:generate` adds them.
    Generate {
        /// `<channel>/<device>`
        device: String,
        /// The template, a JSON file (see api/openapi.json `TagGenerateRequest.template`)
        template: PathBuf,
        #[arg(short, long, default_value = "config")]
        config: PathBuf,
    },
    /// Convert a KEPServerEX tag CSV to a JSON tag list (nothing is written if a row fails)
    Import {
        csv_file: PathBuf,
        /// opencap driver the tags belong to, e.g. modbus_tcp
        #[arg(long)]
        driver: String,
        /// JSON tag list to write
        #[arg(long)]
        out: PathBuf,
        /// opencap dtype for `Default` rows, e.g. int16
        #[arg(long)]
        default_type: Option<String>,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// Validate config, print the block plan and estimated cycle time per site.
    Check {
        #[arg(short, long, default_value = "config")]
        config: PathBuf,
        /// Only this channel/site
        #[arg(long)]
        site: Option<String>,
        /// Print every block
        #[arg(short, long)]
        verbose: bool,
    },
    /// One read of a device (all its tags), print values. No MQTT.
    Read {
        /// '<channel>/<device>', e.g. 'Site 008/Device1'
        device_id: String,
        /// Only print this tag
        #[arg(long)]
        tag: Option<String>,
        #[arg(short, long, default_value = "config")]
        config: PathBuf,
    },
    /// List a device's address space (its tag list, an OPC UA server's nodes) for tag generation. Read and list
    /// services only. Prints a tree, or writes the proposed tags as JSON with `--out`.
    Browse {
        device_id: String,
        /// The node whose children are listed (an `id` of an earlier listing); default the root
        #[arg(long)]
        parent: Option<String>,
        /// Levels to list below it (1 to 8)
        #[arg(long, default_value_t = 1)]
        depth: u32,
        /// Write the tags found (a JSON list for `tags:generate`) to this file instead of printing a tree
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(short, long, default_value = "config")]
        config: PathBuf,
    },
    /// Vendor/model/firmware of a device, if its protocol reports it.
    Identity {
        device_id: String,
        #[arg(short, long, default_value = "config")]
        config: PathBuf,
    },
    /// The first check of a driver against a real device (docs/commissioning/field-check.md): config and read plan,
    /// connect, identity, read cycles with timing and quality, expected values, reconnect, browse. Read-only. Prints
    /// a verdict per step; exit 0 when no step failed, 1 when one did, 2 when the check could not run.
    FieldCheck {
        /// '<channel>/<device>', e.g. 'Plant A/PLC1'
        device_id: String,
        #[arg(short, long, default_value = "config")]
        config: PathBuf,
        /// Values you know the device holds: a CSV file of `tag,expected[,tolerance]` rows
        #[arg(long, value_name = "FILE")]
        expect: Option<PathBuf>,
        /// Read cycles to run and time (1 to 100000)
        #[arg(long, default_value_t = 10)]
        cycles: u32,
        /// Milliseconds from the start of one cycle to the start of the next; default the device's fastest scan rate,
        /// at most 1000
        #[arg(long, value_name = "MS")]
        interval_ms: Option<u64>,
        /// Write the report as Markdown, to paste into a field report issue
        #[arg(long, value_name = "OUT.md")]
        report: Option<PathBuf>,
        /// Write the report as JSON
        #[arg(long, value_name = "OUT.json")]
        json: Option<PathBuf>,
        /// Leave host names, addresses, serial numbers and credential-like params in the output. Not for a report
        /// that is posted in public.
        #[arg(long)]
        no_redact: bool,
        /// Also replace the channel, device and tag names (`channel-1/device-1`, `tag-0001`)
        #[arg(long, conflicts_with = "no_redact")]
        redact_names: bool,
    },
    /// Run the poller: poll PLCs, publish to MQTT, serve the admin API.
    Run {
        #[arg(short, long, default_value = "config")]
        config: PathBuf,
        /// Poll only this channel/site (repeatable); for per-site cut-over
        #[arg(long)]
        site: Vec<String>,
    },
    /// Exit 0 when the engine's API answers 200 at `$OPENCAP_HEALTH_URL` (default
    /// `http://127.0.0.1:8080/health/live`): the container's HEALTHCHECK, no curl needed.
    Healthcheck,
    /// The witness of a redundant pair (RFC 0003): holds the lease that decides which node is active. Run it on a third
    /// machine; the two nodes name it in `redundancy.witness.host`.
    Witness {
        /// UDP address to listen on
        #[arg(long, default_value = "0.0.0.0:4851")]
        listen: String,
        /// The pair this witness serves (`redundancy.pair` of the nodes)
        #[arg(long)]
        pair: String,
        /// The environment variable that holds the pair's secret (the same as the nodes')
        #[arg(long, default_value = "OPENCAP_PAIR_SECRET")]
        secret_env: String,
        /// Where the epoch is kept, so a restart never gives one out twice
        #[arg(long, default_value = ".")]
        state_dir: PathBuf,
    },
    /// Print, as JSON, which of the drivers the config schema knows this build implements.
    /// The acceptance harness (tests/helpers/engine.py) skips suites for drivers not ported yet.
    Drivers,
    /// Tag lists as KEPServerEX-compatible CSV files.
    Tags {
        #[command(subcommand)]
        cmd: TagsCmd,
    },
    /// Import a KEPServerEX `project.json` export: writes a project (`project.json`, and `node.yaml` when there is
    /// none) into an empty directory and the review reports, or merges the export into an existing project with
    /// `--into`. Never writes a grant.
    ImportKep {
        /// The KEPServerEX JSON export
        project: PathBuf,
        #[arg(short, long, default_value = "config")]
        config: PathBuf,
        /// Where to write the review reports
        #[arg(long, default_value = "reports")]
        reports: PathBuf,
        /// Merge the export into this existing project v2 (a directory with `project.json`) instead of writing a new
        /// one: a three-way merge against the last import (`.import-base.json`); your edits win, conflicts are listed
        /// (`-c` is not used)
        #[arg(long, value_name = "DIR")]
        into: Option<PathBuf>,
        /// With `--into`: show what the merge would do and write nothing
        #[arg(long)]
        dry_run: bool,
        /// With `--into`: who wins a field both you and the export changed: `yours` (default) or `import`
        #[arg(long, default_value = "yours", value_parser = ["yours", "import"])]
        prefer: String,
    },
    /// Start a new configuration: writes `project.json` (a project v2 with no channels yet) and `node.yaml` into
    /// an empty directory. Devices, tags and the rest are then added in the web UI or through the API.
    Init {
        #[arg(short, long, default_value = "config")]
        config: PathBuf,
        /// The node's name (the `instance` of `node.yaml`; also in the MQTT status topic)
        #[arg(long, default_value = "opencap-1")]
        instance: String,
        /// The project's title (system tag `_ProjectTitle`)
        #[arg(long, default_value = "")]
        title: String,
    },
    /// Check the audit log's hash chain (`api.audit_log` of the config, relative to the working
    /// directory): exit 0 when every line follows the one before, 1 and the first break otherwise.
    AuditVerify {
        #[arg(short, long, default_value = "config")]
        config: PathBuf,
        /// The log file instead of the one the config names
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Support summary, safe to paste into a public issue: versions, platform, drivers, north
    /// interfaces and the config revision. Never an IP address, host name or secret.
    Info {
        #[arg(short, long, default_value = "config")]
        config: PathBuf,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// The engine as a native Windows service (docs/deployment.md, "Rust engine on Windows").
    #[cfg(windows)]
    Service {
        #[command(subcommand)]
        action: winsvc::ServiceCmd,
    },
}

/// Where `configure_logging` writes: stdout, or this file (a Windows service has no console).
static LOG_FILE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

fn configure_logging(level: &str, instance: Option<&str>) {
    let lvl = match level.to_ascii_uppercase().as_str() {
        "DEBUG" => "debug",
        "WARNING" | "WARN" => "warn",
        "ERROR" | "CRITICAL" => "error",
        _ => "info",
    };
    // Library chatter stays at WARN unless DEBUG is asked for (Python logsetup does the same).
    let libs = if lvl == "debug" { "debug" } else { "warn" };
    let filter = format!("{lvl},rumqttc={libs},tokio_modbus={libs},hyper={libs},axum={libs}");
    if let Some(name) = instance {
        logging::set_instance(name);
    }
    let builder = tracing_subscriber::fmt()
        .event_format(logging::LineFormat::new())
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter));
    let file = LOG_FILE.get().and_then(|path| std::fs::OpenOptions::new().create(true).append(true).open(path).ok());
    let _ = match file {
        Some(f) => builder.with_writer(std::sync::Mutex::new(f)).try_init(),
        None => builder.with_writer(std::io::stdout).try_init(),
    };
}

fn find_device(config_dir: &Path, device_id: &str) -> Result<(Channel, Device)> {
    let loaded = load_config(config_dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    for channel in &loaded.channels {
        if let Some(device) = channel.devices.iter().find(|d| d.id == device_id) {
            let (c, d) = (channel.clone(), device.clone());
            return Ok((c, d));
        }
    }
    bail!("unknown device {} (ids look like '<channel>/<device>')", opencap_core::pyfmt::py_repr_str(device_id))
}

async fn cmd_read(config_dir: &Path, device_id: &str, tag: Option<&str>) -> Result<i32> {
    configure_logging("WARNING", None);
    let (channel, device) = find_device(config_dir, device_id)?;
    let factory = opencap_drivers::default_factory();
    let plan = plan_device(&device, &factory);
    if let Some(e) = &plan.error {
        bail!("{device_id}: {e}");
    }
    let single = Channel { devices: vec![device.clone()], ..channel };
    let store = Arc::new(TagStore::new());
    let plans = [(device.id.clone(), Arc::new(plan))].into_iter().collect();
    let worker = ChannelWorker::new(&single, &plans, store, factory, WorkerOptions::default());
    let result = worker.read_once(&device.id).await;
    worker.stop().await;
    let values = result.map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut names: Vec<String> = match tag {
        Some(t) => vec![t.to_string()],
        None => values.keys().map(str::to_string).collect(),
    };
    if tag.is_none() {
        names.sort();
    }
    for name in &names {
        match values.get(name) {
            None => println!("{name:<40} (no such tag)"),
            Some(tv) => {
                let repr = tv.value.as_ref().map(|v| v.py_repr()).unwrap_or_else(|| "None".into());
                println!("{:<40} {:<10} {}", name, tv.quality.as_str(), repr);
            }
        }
    }
    let bad = values.values().filter(|tv| tv.quality != opencap_core::value::Quality::Good).count();
    Ok(if bad == 0 { 0 } else { 3 })
}

async fn cmd_browse(
    config_dir: &Path,
    device_id: &str,
    parent: Option<String>,
    depth: u32,
    out: Option<&Path>,
) -> Result<i32> {
    use opencap_core::driver::{BrowseKind, BrowseRequest, BROWSE_LIMIT, BROWSE_MAX_DEPTH};
    configure_logging("WARNING", None);
    let (channel, device) = find_device(config_dir, device_id)?;
    if !(1..=BROWSE_MAX_DEPTH).contains(&depth) {
        bail!("--depth must be 1 to {BROWSE_MAX_DEPTH}");
    }
    let factory = opencap_drivers::default_factory();
    let plan = plan_device(&device, &factory);
    if let Some(e) = &plan.error {
        bail!("{device_id}: {e}");
    }
    let single = Channel { devices: vec![device.clone()], ..channel };
    let store = Arc::new(TagStore::new());
    let plans = [(device.id.clone(), Arc::new(plan))].into_iter().collect();
    let worker = ChannelWorker::new(&single, &plans, store, factory, WorkerOptions::default());
    let result = worker.browse(&device.id, &BrowseRequest { parent, depth, limit: BROWSE_LIMIT }).await;
    worker.stop().await;
    let found = result.map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(path) = out {
        let tags: Vec<serde_json::Value> = found
            .nodes
            .iter()
            .filter(|n| n.selectable())
            .map(|n| serde_json::json!({"name": n.name, "address": n.address, "dtype": n.dtype}))
            .collect();
        std::fs::write(path, serde_json::to_string_pretty(&tags)? + "\n")
            .with_context(|| format!("write {}", path.display()))?;
        println!("wrote {} tags to {}", tags.len(), path.display());
    } else {
        for n in &found.nodes {
            let level = n.parent.as_ref().map_or(0, |_| 1);
            let what = match n.kind {
                BrowseKind::Folder => "+".to_string(),
                BrowseKind::Tag => n.dtype.clone().unwrap_or_else(|| "(not readable)".into()),
            };
            println!("{}{:<40} {:<12} {}", " ".repeat(level * 2), n.name, what, n.address.as_deref().unwrap_or(&n.id));
        }
    }
    for note in &found.notes {
        eprintln!("note: {note}");
    }
    if found.truncated {
        eprintln!("note: more nodes exist than were listed; name a --parent or use a smaller --depth");
    }
    Ok(0)
}

async fn cmd_identity(config_dir: &Path, device_id: &str) -> Result<i32> {
    configure_logging("WARNING", None);
    let (_, device) = find_device(config_dir, device_id)?;
    let factory = opencap_drivers::default_factory();
    let result = async {
        let mut driver = factory(&device).map_err(anyhow::Error::msg)?;
        driver.connect().await.map_err(|e| anyhow::anyhow!("{}", e.describe()))?;
        let identity = driver.identity().await;
        driver.close().await;
        Ok::<_, anyhow::Error>(identity)
    }
    .await;
    let identity = result?;
    println!("{}", serde_json::to_string_pretty(&identity)?);
    Ok(0)
}

/// `field-check`: 0 when no step failed, 1 when one did, 2 when the check could not run or its report could not be
/// written.
async fn cmd_field_check(opts: fieldcheck::Options, report: Option<&Path>, json: Option<&Path>) -> Result<i32> {
    // No logging is set up: the steps are the output, and a log line of a driver or of a library would put an
    // address or a path on the console that the report has redacted.
    let factory = opencap_drivers::default_factory();
    let outcome = match fieldcheck::run(&opts, &factory, &mut |line| println!("{line}")).await {
        Ok(o) => o,
        Err(e) => {
            eprintln!("field-check: {e:#}");
            return Ok(2);
        }
    };
    let mut code = i32::from(outcome.failed);
    let files = [
        (json, "JSON report", serde_json::to_string_pretty(&outcome.report)? + "\n"),
        (report, "Markdown report", fieldcheck::render_markdown(&outcome.report)),
    ];
    for (path, what, text) in files {
        let Some(path) = path else { continue };
        match std::fs::write(path, text) {
            Ok(()) => println!("{what}: {}", path.display()),
            Err(e) => {
                eprintln!("field-check: cannot write {}: {e}", path.display());
                code = 2;
            }
        }
    }
    Ok(code)
}

fn cmd_tags(cmd: TagsCmd) -> Result<i32> {
    use opencap_core::config::kep_csv::{parse_kep_csv, render_kep_csv, tag_json_without_defaults};
    match cmd {
        TagsCmd::Export { device, out, config } => {
            let loaded = load_config(&config).map_err(|e| anyhow::anyhow!("config: {e}"))?;
            let Some(dev) = loaded.channels.iter().flat_map(|c| &c.devices).find(|d| d.id == device) else {
                bail!("no device {device:?} in {}", config.display());
            };
            std::fs::write(&out, render_kep_csv(&dev.tags)).with_context(|| format!("write {}", out.display()))?;
            println!("wrote {} tags to {}", dev.tags.len(), out.display());
            Ok(0)
        }
        TagsCmd::Generate { device, template, config } => {
            let loaded = load_config(&config).map_err(|e| anyhow::anyhow!("config: {e}"))?;
            let Some(dev) = loaded.channels.iter().flat_map(|c| &c.devices).find(|d| d.id == device) else {
                bail!("no device {device:?} in {}", config.display());
            };
            let text = std::fs::read_to_string(&template).with_context(|| format!("read {}", template.display()))?;
            let spec: serde_json::Value = serde_json::from_str(&text).context("the template is not JSON")?;
            let spec = spec.get("template").cloned().unwrap_or(spec);
            let tags = opencap_core::config::generate::generate(&spec).map_err(|e| anyhow::anyhow!("template: {e}"))?;
            let mut candidate = dev.clone();
            let mut fresh: Vec<String> = Vec::new();
            for t in &tags {
                let tag: opencap_core::config::Tag = serde_json::from_value(t.clone()).context("a generated tag")?;
                if !candidate.tags.iter().any(|x| x.name == tag.name) {
                    fresh.push(tag.name.clone());
                    candidate.tags.push(tag);
                }
            }
            let invalid =
                opencap_core::registry::plan_device(&candidate, &opencap_drivers::default_factory()).invalid();
            for t in &tags {
                let name = t["name"].as_str().unwrap_or_default();
                let state = match (fresh.iter().any(|f| f == name), invalid.get(name)) {
                    (false, _) => "duplicate".to_string(),
                    (true, Some(why)) => format!("invalid: {why}"),
                    (true, None) => "ok".to_string(),
                };
                println!(
                    "{:<40} {:<24} {:<8} {}",
                    name,
                    t["address"].as_str().unwrap_or_default(),
                    t["dtype"].as_str().unwrap_or_default(),
                    state
                );
            }
            let bad = fresh.iter().filter(|n| invalid.contains_key(*n)).count();
            println!("{} tags, {} new, {} invalid", tags.len(), fresh.len(), bad);
            Ok(if bad == 0 { 0 } else { 3 })
        }
        TagsCmd::Import { csv_file, driver, out, default_type } => {
            let bytes = std::fs::read(&csv_file).with_context(|| format!("read {}", csv_file.display()))?;
            let text = String::from_utf8_lossy(&bytes);
            let factory = opencap_drivers::default_factory();
            // best effort: a driver that cannot plan without parameters is not judged
            let check = |driver: &str, tag: &opencap_core::config::Tag| -> Option<String> {
                let dev = opencap_core::config::Device::new(
                    "csv/check",
                    "csv",
                    "check",
                    driver,
                    "192.0.2.1",
                    1,
                    vec![tag.clone()],
                );
                opencap_core::registry::plan_device(&dev, &factory).invalid().get(&tag.name).cloned()
            };
            let r = parse_kep_csv(&text, &driver, default_type.as_deref(), &check);
            for w in &r.warnings {
                eprintln!("warning: {w}");
            }
            if !r.errors.is_empty() {
                for e in &r.errors {
                    eprintln!("error: {e}");
                }
                eprintln!("{} row(s) failed; {} not written", r.errors.len(), out.display());
                return Ok(1);
            }
            let list: Vec<serde_json::Value> = r.tags.iter().map(tag_json_without_defaults).collect();
            let text = format!("{}\n", serde_json::to_string_pretty(&list)?);
            std::fs::write(&out, text).with_context(|| format!("write {}", out.display()))?;
            println!("wrote {} tags to {}", r.tags.len(), out.display());
            Ok(0)
        }
    }
}

fn cmd_import_kep(project: &std::path::Path, config: &std::path::Path, reports: &std::path::Path) -> Result<i32> {
    use opencap_core::config::kep_import::{import_kep, write_outputs_v2};
    if opencap_core::config::is_v2(config) {
        bail!(
            "{} exists: that is a project v2; to merge a new export into it use `import-kep <export> --into {}` (add --dry-run to look first)",
            config.join(opencap_core::config::loader::PROJECT_FILE).display(),
            config.display()
        );
    }
    let mut result =
        import_kep(project, &opencap_core::config::PollerConfig::default().defaults).map_err(|e| anyhow::anyhow!(e))?;
    let written = write_outputs_v2(&mut result, config, reports).context("write the import outputs")?;
    println!("{}", result.summary_text());
    for path in written {
        println!("wrote {}", path.display());
    }
    Ok(0)
}

/// `import-kep --into <dir> [--dry-run]`: the three-way merge into an existing project v2, the same code
/// as `POST /api/v1/project/import` (D-412). Exit 0 when it was written or looked at, 1 on a refusal, 2 when the merge
/// has conflicts that were kept as yours and `--dry-run` was asked (so a script can stop before it applies).
fn cmd_import_kep_into(
    project: &std::path::Path,
    dir: &std::path::Path,
    reports: &std::path::Path,
    dry_run: bool,
    prefer: &str,
) -> Result<i32> {
    use opencap_core::config::audit::{Actor, AuditLog};
    use opencap_core::config::import_merge::Prefer;
    use opencap_core::config::kep_import::{import_kep, write_review_reports};
    use opencap_core::config::writes::ConfigWriter;
    if !opencap_core::config::is_v2(dir) {
        bail!(
            "{} has no project.json: --into needs an existing project v2 (to start one, import into an empty directory with `import-kep <export> -c <dir>`)",
            dir.display()
        );
    }
    let prefer = Prefer::parse(prefer).unwrap_or_default();
    let raw = std::fs::read(project).with_context(|| format!("read {}", project.display()))?;
    let filename = project.file_name().map(|n| n.to_string_lossy().to_string());
    let w = ConfigWriter::new(dir);
    let report = if dry_run {
        w.import_dry_run_with(&raw, filename.as_deref(), prefer)
    } else {
        // the node's audit log, when its config names one (relative to the working directory, as for `run`)
        let audit_path = ["node.yaml", "poller.yaml"]
            .iter()
            .map(|n| dir.join(n))
            .find(|p| p.exists())
            .and_then(|p| opencap_core::config::loader::load_node(&p).ok())
            .map(|n| n.api.audit_log)
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
        let audit = AuditLog::new(audit_path);
        let who = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "cli".into());
        let actor = Actor { who, role: "admin".into(), via: "cli".into() };
        let revision = opencap_core::config::config_revision(dir);
        w.import_now_with(&audit, &actor, &raw, filename.as_deref(), Some(&revision), prefer)
    };
    let report = match report {
        Ok(r) => r,
        Err(e) => {
            eprintln!("import-kep --into: {} {}", e.status, e.message);
            for item in &e.errors {
                eprintln!("  {item}");
            }
            return Ok(1);
        }
    };
    for line in opencap_core::config::import_project::summary_lines(&report) {
        println!("{line}");
    }
    let conflicts = report["merge"]["conflicts_total"].as_u64().unwrap_or(0);
    let errors = report["merge"]["errors"].as_array().is_some_and(|e| !e.is_empty());
    if dry_run {
        println!("dry run: nothing was written. Run again without --dry-run to apply it.");
        return Ok(if errors { 1 } else { i32::from(conflicts > 0) * 2 });
    }
    // the review reports of the importer (same-address groups, counts, problems), as for a new project
    let mut result =
        import_kep(project, &opencap_core::config::PollerConfig::default().defaults).map_err(|e| anyhow::anyhow!(e))?;
    println!("{}", result.summary_text());
    let mut outputs = serde_json::Map::new();
    outputs.insert("merged_into".into(), serde_json::json!(dir.display().to_string()));
    for path in write_review_reports(&mut result, reports, outputs).context("write the review reports")? {
        println!("wrote {}", path.display());
    }
    let files: Vec<&str> = report["files"].as_array().into_iter().flatten().filter_map(|f| f.as_str()).collect();
    if files.is_empty() {
        println!("nothing to write: the project already has this import");
    } else {
        println!(
            "wrote {} in {} (revision {}); a running node loads it with `POST /reload` or a restart",
            files.join(", "),
            dir.display(),
            report["revision"].as_str().unwrap_or("?")
        );
    }
    Ok(0)
}

/// Which of the schema's drivers (`KNOWN_DRIVERS`, in its order) this build can poll:
/// `implemented` (compiled in), `not_compiled_in` (a crate exists, its Cargo feature is off),
/// `not_implemented` (no Rust crate yet).
fn drivers_json() -> serde_json::Value {
    let compiled = opencap_drivers::compiled_in();
    let has_crate = |d: &str| opencap_drivers::DRIVERS.iter().any(|e| e.name == d);
    let pick = |f: &dyn Fn(&str) -> bool| -> Vec<&str> {
        opencap_core::config::KNOWN_DRIVERS.iter().copied().filter(|d| f(d)).collect()
    };
    serde_json::json!({
        "implemented": pick(&|d| compiled.contains(&d)),
        "not_compiled_in": pick(&|d| has_crate(d) && !compiled.contains(&d)),
        "not_implemented": pick(&|d| !has_crate(d)),
    })
}

async fn shutdown_signal() -> &'static str {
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

/// `run`: poll, publish and serve the API until `stop` resolves (it names what stopped it).
/// `on_ready` runs once the config is loaded, the poller started and the API listens.
async fn cmd_run(
    config_dir: &Path,
    sites: Vec<String>,
    stop: impl std::future::Future<Output = &'static str>,
    on_ready: impl FnOnce(),
) -> Result<i32> {
    let loaded = load_config(config_dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    let known: Vec<&str> = loaded.channels.iter().map(|c| c.name.as_str()).collect();
    let unknown: Vec<&String> = sites.iter().filter(|s| !known.contains(&s.as_str())).collect();
    if !unknown.is_empty() {
        eprintln!("unknown site(s): {}", unknown.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "));
        return Ok(1);
    }
    configure_logging(&loaded.poller.log_level, Some(&loaded.poller.instance));
    let api_cfg = loaded.poller.api.clone();
    let specs: Vec<opencap_api::TokenSpec> = api_cfg
        .tokens
        .iter()
        .map(|t| opencap_api::TokenSpec {
            name: t.name.clone(),
            role: match t.role {
                opencap_core::config::Role::Admin => opencap_api::Role::Admin,
                opencap_core::config::Role::Viewer => opencap_api::Role::Viewer,
                opencap_core::config::Role::Operator => opencap_api::Role::Operator,
            },
            token_env: t.token_env.clone(),
        })
        .collect();
    // The process does not run without its API: every way the API cannot start is one
    // `api.bind_failed` line (D-079) and exit status 1.
    let bind_failed = |reason: &str, error: &str| {
        error!(bind = %api_cfg.bind, port = api_cfg.port, reason, error, "api.bind_failed");
        eprintln!("{error}"); // the operator running `run` by hand sees why it stopped
        Ok(1)
    };
    let auth = match opencap_api::Auth::new(opencap_api::token_from_env(&api_cfg.token_env), &specs, |name| {
        opencap_api::token_from_env(name)
    }) {
        Ok(a) => a,
        Err(e) => return bind_failed("config", &e),
    };
    if let Err(e) = opencap_api::check_bind(&api_cfg.bind, &auth, &api_cfg.token_env) {
        return bind_failed("config", &e);
    }
    let Ok(port) = u16::try_from(api_cfg.port) else { return bind_failed("config", "api.port out of range") };
    let listener = match opencap_api::bind_api(&api_cfg.bind, port).await {
        Ok(l) => l,
        Err(e) => return bind_failed(e.reason, &e.message),
    };

    let (open_mode, tokens) = (auth.is_open(), auth.token_count());
    let listener_port = listener.local_addr().map_or(api_cfg.port, |a| i64::from(a.port()));
    let only = if sites.is_empty() { None } else { Some(sites) };
    // `audit_log` (relative to the working directory, as in the Python engine); empty keeps none
    let audit_path = Some(loaded.poller.api.audit_log.clone()).filter(|p| !p.is_empty()).map(PathBuf::from);
    // `writes.audit_retention_days` (at least 365, RFC 0002 §11) is how long a rotated audit file is kept
    let retention_days = audit_retention_days(loaded.poller.writes.audit_retention_days);
    let poller = runtime::Poller::new(config_dir.to_path_buf(), loaded, only, opencap_drivers::default_factory());
    poller.start().await?;
    poller.spawn_supervisor();
    #[cfg(unix)]
    let watchdog = sdnotify::watchdog_interval().map(|every| {
        let poller = poller.clone();
        info!(interval_s = every.as_secs_f64(), "watchdog_started");
        tokio::spawn(async move {
            loop {
                // alive means: the runtime schedules this task and the poller still answers (a lock that is held
                // forever, or a hung runtime, stops the pings and systemd restarts the unit)
                let p = poller.clone();
                let ok = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    tokio::task::spawn_blocking(move || opencap_api::EngineView::health(&*p)),
                )
                .await;
                match ok {
                    Ok(Ok(_)) => sdnotify::notify("WATCHDOG=1"),
                    _ => tracing::error!("watchdog.no_answer"),
                }
                tokio::time::sleep(every).await;
            }
        })
    });
    // one audit log instance for the config audit and the write audit: the hash chain has one head
    let audit_log = Arc::new(opencap_core::config::audit::AuditLog::with_limits(
        audit_path.clone(),
        opencap_core::config::audit::MAX_BYTES,
        retention_days,
    ));
    #[cfg(feature = "writes")]
    let write_service = {
        let svc = opencap_core::writes::service::WriteService::new(
            poller.clone(),
            audit_log.clone(),
            poller.writes_cfg(),
            config_dir.join("writes.disabled"),
            None,
        );
        poller.set_write_service(svc.clone());
        warn_writes_state(&svc, audit_path.is_some());
        svc.audit_node_state("start");
        svc
    };
    let view: Arc<dyn opencap_api::EngineView> = poller.clone();
    let (api_stop_tx, api_stop_rx) = tokio::sync::oneshot::channel::<()>();
    let api = tokio::spawn(opencap_api::serve(
        listener,
        opencap_api::router_with_options(
            view,
            auth,
            opencap_api::ApiOptions {
                config_dir: Some(config_dir.to_path_buf()),
                audit_path,
                audit_log: Some(audit_log),
                #[cfg(feature = "writes")]
                writes: Some(write_service),
                cors_origins: api_cfg.cors_origins.clone(),
                import_max_bytes: usize::try_from(api_cfg.max_import_bytes).ok(),
                ..Default::default()
            },
        ),
        async move {
            let _ = api_stop_rx.await;
        },
    ));
    info!(
        bind = %api_cfg.bind,
        port = listener_port,
        open_mode = open_mode,
        tokens = tokens,
        health = %poller.health()["status"],
        "api_started"
    );
    on_ready();

    #[cfg(unix)]
    let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    tokio::pin!(stop);
    loop {
        #[cfg(unix)]
        {
            tokio::select! {
                sig = &mut stop => { info!(signal = sig, "poller_stopping"); break; }
                _ = hup.recv() => {
                    sdnotify::notify("RELOADING=1\nSTATUS=reloading the config");
                    let _ = poller.reload().await;
                    sdnotify::notify("READY=1\nSTATUS=running");
                }
            }
        }
        #[cfg(not(unix))]
        {
            let sig = (&mut stop).await;
            info!(signal = sig, "poller_stopping");
            break;
        }
    }
    #[cfg(unix)]
    sdnotify::notify("STOPPING=1");
    #[cfg(unix)]
    if let Some(w) = &watchdog {
        w.abort();
    }
    let _ = api_stop_tx.send(());
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), api).await;
    poller.stop().await;
    Ok(0)
}

fn main() {
    let cli = Cli::parse();
    opencap_drivers::register_load_checks();
    // The SCM runs `service run` and its dispatcher owns the thread; it starts its own runtime.
    #[cfg(windows)]
    if let Cmd::Service { action } = cli.cmd {
        let code = match winsvc::dispatch(action) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("{e:#}");
                1
            }
        };
        std::process::exit(code);
    }
    // secrets the web UI's first-login setup wrote (`opencap.ui.env`): into the environment while the process is still
    // one thread; a variable already set (the admin's env file, the service environment) wins
    if let Cmd::Run { config, .. } | Cmd::Check { config, .. } = &cli.cmd {
        opencap_core::config::setup::load_ui_env(config);
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    let code = rt.block_on(async {
        match cli.cmd {
            Cmd::Check { config, site, verbose } => {
                let factory = opencap_drivers::default_factory();
                Ok(check::run_check(
                    &config,
                    site.as_deref(),
                    verbose,
                    &factory,
                    &mut |line| println!("{line}"),
                    &mut |line| eprintln!("{line}"),
                ))
            }
            Cmd::Read { device_id, tag, config } => cmd_read(&config, &device_id, tag.as_deref()).await,
            Cmd::Browse { device_id, parent, depth, out, config } => {
                cmd_browse(&config, &device_id, parent, depth, out.as_deref()).await
            }
            Cmd::Identity { device_id, config } => cmd_identity(&config, &device_id).await,
            Cmd::FieldCheck {
                device_id,
                config,
                expect,
                cycles,
                interval_ms,
                report,
                json,
                no_redact,
                redact_names,
            } => {
                let opts = fieldcheck::Options {
                    config_dir: config,
                    device_id,
                    expect,
                    expect_text: None,
                    cycles,
                    interval_ms,
                    redact: !no_redact,
                    redact_names,
                };
                cmd_field_check(opts, report.as_deref(), json.as_deref()).await
            }
            Cmd::Healthcheck => healthcheck::run(),
            Cmd::Witness { listen, pair, secret_env, state_dir } => {
                witness::serve(&listen, &pair, &secret_env, &state_dir).await.map(|()| 0).map_err(|e| anyhow::anyhow!(e))
            }
            Cmd::Run { config, site } => {
                #[cfg(unix)]
                let ready = || sdnotify::notify("READY=1\nSTATUS=running");
                #[cfg(not(unix))]
                let ready = || {};
                cmd_run(&config, site, shutdown_signal(), ready).await
            }
            Cmd::Drivers => {
                println!("{}", drivers_json());
                Ok(0)
            }
            Cmd::Tags { cmd } => cmd_tags(cmd),
            Cmd::ImportKep { project, config, reports, into, dry_run, prefer } => match into {
                Some(dir) => cmd_import_kep_into(&project, &dir, &reports, dry_run, &prefer),
                None if dry_run => bail!("--dry-run belongs to --into <dir> (merging into an existing project)"),
                None => cmd_import_kep(&project, &config, &reports),
            },
            Cmd::Init { config, instance, title } => match opencap_core::config::init::init(&config, &instance, &title) {
                Ok(files) => {
                    for f in files {
                        println!("wrote {}", f.display());
                    }
                    println!(
                        "next: OPENCAP_API_TOKEN=<a secret> opencap-engine run --config {}, then open http://127.0.0.1:8080/ui/ to add devices",
                        config.display()
                    );
                    Ok(0)
                }
                Err(e) => {
                    eprintln!("init: {e}");
                    Ok(1)
                }
            },
            Cmd::AuditVerify { config, file } => {
                let path = match file {
                    Some(f) => f,
                    None => match load_config(&config) {
                        Ok(l) if !l.poller.api.audit_log.is_empty() => PathBuf::from(l.poller.api.audit_log),
                        Ok(_) => bail!("the config keeps no audit log (api.audit_log is empty)"),
                        Err(e) => bail!("config: {e}"),
                    },
                };
                let log = opencap_core::config::audit::AuditLog::new(Some(path.clone()));
                let r = log.verify();
                match &r.broken {
                    None => {
                        println!(
                            "audit log {}: ok, {} lines in {} file(s), {} chained",
                            path.display(),
                            r.lines,
                            r.files,
                            r.chained
                        );
                        Ok(0)
                    }
                    Some(b) => {
                        eprintln!("audit log {}: BROKEN at {} line {}: {}", path.display(), b.file, b.line, b.reason);
                        Ok(1)
                    }
                }
            }
            Cmd::Info { config, json } => {
                // A broken or missing config still gets the build information.
                let revision = load_config(&config).ok().map(|_| opencap_core::config::config_revision(&config));
                let info = support::support_info(revision);
                if json {
                    println!("{}", serde_json::to_string_pretty(&info)?);
                } else {
                    println!("{}", support::render_text(&info));
                }
                Ok(0)
            }
            #[cfg(windows)]
            Cmd::Service { .. } => unreachable!("handled before the runtime starts"),
        }
    });
    let code = match code {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e:#}");
            1
        }
    };
    rt.shutdown_timeout(std::time::Duration::from_secs(2));
    std::process::exit(code);
}

/// The retention of rotated audit files: the node's setting, never below the year RFC 0002 §11 asks for.
fn audit_retention_days(configured: i64) -> u64 {
    u64::try_from(configured).unwrap_or(0).max(opencap_core::config::audit::DEFAULT_RETENTION_DAYS)
}

/// What a node with the `writes` feature says at start-up about the write path (RFC 0002).
#[cfg(feature = "writes")]
fn warn_writes_state(svc: &opencap_core::writes::service::WriteService, has_audit: bool) {
    let s = svc.status();
    if s["enabled"] == true {
        info!(
            interfaces = %s["interfaces"],
            kill_switch = %s["kill_switch"],
            audit = has_audit,
            detail = "this node can write to PLCs where a tag grants it (RFC 0002)",
            "writes.enabled"
        );
        if !has_audit {
            tracing::error!(
                reason = "invalid",
                "writes.enabled but api.audit_log is empty: every write is refused until the node keeps an audit log"
            );
        }
    } else {
        info!(detail = "this build has the write path and writes.enabled is false: nothing can write", "writes.built");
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

    /// The process does not run without its API (D-079): a taken port, and open mode on a
    /// non-loopback bind, end `run` with status 1 before anything is started.
    #[tokio::test]
    async fn run_exits_1_when_the_api_cannot_start() {
        let dir = std::env::temp_dir().join(format!("opencap-bindfail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("project.json"), r#"{"version": 2, "channels": []}"#).unwrap();
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = taken.local_addr().unwrap().port();
        std::env::remove_var("OPENCAP_API_TOKEN");
        for (api, why) in [
            (format!("{{bind: 127.0.0.1, port: {port}}}"), "port in use"),
            ("{bind: 0.0.0.0, port: 0}".to_string(), "open mode on a public bind"),
            ("{bind: 127.0.0.1, port: 70000}".to_string(), "port out of range"),
        ] {
            std::fs::write(dir.join("node.yaml"), format!("api: {api}\n")).unwrap();
            let code = cmd_run(&dir, Vec::new(), std::future::pending(), || panic!("must not become ready: {why}"))
                .await
                .unwrap();
            assert_eq!(code, 1, "{why}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drivers_json_partitions_the_known_drivers() {
        let v = drivers_json();
        let names = |k: &str| -> Vec<String> {
            v[k].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect()
        };
        let implemented = names("implemented");
        // the JSON lists follow KNOWN_DRIVERS order, `compiled_in` the driver table's: compare as sets
        let mut expected: Vec<String> = opencap_drivers::compiled_in().iter().map(|s| s.to_string()).collect();
        expected.sort();
        let mut got = implemented.clone();
        got.sort();
        assert_eq!(got, expected, "{v}");
        let mut all: Vec<String> =
            implemented.iter().chain(&names("not_compiled_in")).chain(&names("not_implemented")).cloned().collect();
        all.sort();
        let mut known: Vec<String> = opencap_core::config::KNOWN_DRIVERS.iter().map(|s| s.to_string()).collect();
        known.sort();
        assert_eq!(all, known, "every known driver in exactly one list");
        #[cfg(feature = "driver-modbus-tcp")]
        assert!(implemented.contains(&"modbus_tcp".to_string()), "{v}");
    }
}
