//! `opentag-engine`: the engine binary. The main commands (`--help` lists them all):
//!
//! ```text
//! opentag-engine init [--config DIR]                       # start a new, empty project
//! opentag-engine import-kep project.json [--config DIR]    # start one from a KEPServerEX export
//! opentag-engine check [--config DIR] [--site NAME] [-v]   # block plan + estimated cycle time
//! opentag-engine read "Site 008/Device1" [--tag FLOW_1]    # one read, print values, no MQTT
//! opentag-engine identity "Site 008/Device1"               # vendor/model if the device reports it
//! opentag-engine field-check "Site 008/Device1"            # first check against a real device, with a report
//! opentag-engine discover --driver ab_logix --range 192.0.2.0/28   # which addresses of a range have a device
//! opentag-engine run [--config DIR] [--site NAME ...]      # poll, publish, serve the API
//! opentag-engine modbus-map generate [--config DIR] ...   # a register map for the Modbus server from the tags
//! opentag-engine user list|add|password|role|...           # the accounts of the web UI and the API
//! opentag-engine config show|set|import|export|history|...  # the configuration in opentag.db
//! opentag-engine role list|add|set|remove                  # what somebody may do
//! opentag-engine drivers                                   # drivers this build implements (JSON)
//! opentag-engine service install|uninstall|run [--config]  # Windows: a native service (#57)
//! ```
//!
//! Under systemd (`deploy/opentagd.service`, `Type=notify`) `run` reports readiness once the
//! config is loaded and the API listens, and reload/stop progress (`sdnotify`).
//!
//! `--config` (default `config`) is the directory of the configuration: the project and the settings of this node, in `opentag.db`
//! (ADR-0024). The configuration files of before the first release are refused (D-424).

/// `println!` that outlives its reader: `opentag-engine check | head -1` closes the pipe early, and the standard macro panics
/// then (exit 101). The command goes on and exits with its own code. Declared before the modules, so they use it too.
macro_rules! println {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        if let Err(e) = writeln!(std::io::stdout(), $($arg)*) {
            assert!(e.kind() == std::io::ErrorKind::BrokenPipe, "failed printing to stdout: {e}");
        }
    }};
}

mod accounts;
mod check;
mod config_cmd;
mod discover;
mod fieldcheck;
mod healthcheck;
mod lanes;
mod logging;
mod redundancy;
mod run;
mod runtime;
#[cfg(unix)]
mod sdnotify;
mod streams;
mod support;
#[cfg(any(windows, test))]
mod svcdiag;
#[cfg(any(windows, test))]
mod svcplan;
mod systags;
mod user;
#[cfg(windows)]
mod winsvc;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context as _, Result};
use clap::{Parser, Subcommand};

use opentag_core::config::{load_config, Channel, Device};
use opentag_core::registry::plan_device;
use opentag_core::store::TagStore;
use opentag_core::worker::{ChannelWorker, WorkerOptions};

use crate::lanes::Runtimes;
use crate::logging::To;

#[derive(Parser)]
#[command(
    name = "opentag-engine",
    version,
    about = "opentag: reads PLCs and serves their values to SCADA, MQTT, databases and the web"
)]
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
        /// opentag driver the tags belong to, e.g. modbus_tcp
        #[arg(long)]
        driver: String,
        /// JSON tag list to write
        #[arg(long)]
        out: PathBuf,
        /// opentag dtype for `Default` rows, e.g. int16
        #[arg(long)]
        default_type: Option<String>,
    },
}

#[derive(Subcommand)]
enum ModbusMapCmd {
    /// Write the `modbus_server:` block of `node.yaml` (register map included) from the project's tags: bools to bit
    /// tables, numbers to registers of the right width, in channel, device, tag order. Reads the project only; the map
    /// is printed (or written with `--out`), never put into `node.yaml` for you.
    Generate {
        #[arg(short, long, default_value = "config")]
        config: PathBuf,
        /// Only this channel (repeatable)
        #[arg(long)]
        channel: Vec<String>,
        /// Only this device, `<channel>/<device>` (repeatable)
        #[arg(long)]
        device: Vec<String>,
        /// The unit id the map is for (`unit_ids`)
        #[arg(long, default_value_t = 1)]
        unit: i64,
        /// The first address of every table
        #[arg(long, default_value_t = 0)]
        start: u32,
        /// The table of the numbers
        #[arg(long, default_value = "input", value_parser = ["input", "holding"])]
        numbers: String,
        /// The table of the bools
        #[arg(long, default_value = "discrete", value_parser = ["discrete", "coils"])]
        bools: String,
        /// Word order of the values that take more than one register
        #[arg(long, default_value = "big", value_parser = ["big", "little"])]
        word_order: String,
        /// Switch the quality block on (docs/northbound/modbus-server.md)
        #[arg(long)]
        quality: bool,
        /// The table of the quality block
        #[arg(long, default_value = "input", value_parser = ["input", "holding"])]
        quality_table: String,
        /// The address of its first register
        #[arg(long, default_value_t = 60000)]
        quality_address: i64,
        /// `yaml` (the `node.yaml` block) or `csv` (one line per point, for the person who sets up the master)
        #[arg(long, default_value = "yaml", value_parser = ["yaml", "csv"])]
        format: String,
        /// Write to this file instead of stdout; an existing file is never replaced without `--force`
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        force: bool,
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
    /// Look for devices (docs/configuration/discovery.md): asks each address of a range who it is, at most twice and one address each
    /// 300 ms, and lists who answers. Changes nothing in a device and adds nothing to a project. Needs neither a project nor a
    /// running engine. Exit 0 when the search came to its end, also when nothing was found, 2 when it could not run or its result
    /// could not be written, 130 after Ctrl-C.
    Discover(discover::Args),
    /// Run the engine: poll the PLCs, serve their values to the north interfaces, and serve the web UI and the API.
    Run(run::Args),
    /// The accounts that sign in to the web UI and the API of this node. A running engine sees a change within a second.
    User(user::UserArgs),
    /// What somebody may do: the roles of this node, and making others than viewer, operator and admin
    Role(user::RoleArgs),
    /// The configuration of the node in `opentag.db`: show, export, import, change, history, restore.
    Config(config_cmd::ConfigArgs),
    /// Exit 0 when the engine's API answers 200 at `$OPENTAG_HEALTH_URL` (default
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
        #[arg(long, default_value = "OPENTAG_PAIR_SECRET")]
        secret_env: String,
        /// Where the epoch is kept, so a restart never gives one out twice
        #[arg(long, default_value = ".")]
        state_dir: PathBuf,
    },
    /// Print, as JSON, which of the drivers the config schema knows this build implements.
    Drivers,
    /// Tag lists as KEPServerEX-compatible CSV files.
    Tags {
        #[command(subcommand)]
        cmd: TagsCmd,
    },
    /// The register map of the Modbus TCP server (north).
    ModbusMap {
        #[command(subcommand)]
        cmd: ModbusMapCmd,
    },
    /// Import a KEPServerEX `project.json` export: makes a project (and the settings of the node when there are
    /// none) in an empty directory and the review reports, or merges the export into an existing project with
    /// `--into`. Never writes a grant.
    ImportKep {
        /// The KEPServerEX JSON export
        project: PathBuf,
        #[arg(short, long, default_value = "config")]
        config: PathBuf,
        /// Where to write the review reports
        #[arg(long, default_value = "reports")]
        reports: PathBuf,
        /// Merge the export into this existing project v2 (its configuration directory) instead of writing a new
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
    /// Start a new configuration: makes `opentag.db`, with a project that has no channels yet and the settings of the node, in
    /// an empty directory. Devices, tags and the rest are then added in the web UI or through the API.
    Init {
        #[arg(short, long, default_value = "config")]
        config: PathBuf,
        /// The node's name (its setting `instance`; also in the MQTT status topic)
        #[arg(long, default_value = "opentag-1")]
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
    /// The engine as a native Windows service (docs/deployment.md, "Windows: a native service").
    #[cfg(windows)]
    Service {
        #[command(subcommand)]
        action: winsvc::ServiceCmd,
    },
}

fn find_device(config_dir: &Path, device_id: &str) -> Result<(Channel, Device)> {
    let loaded = load_config(config_dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    for channel in &loaded.channels {
        if let Some(device) = channel.devices.iter().find(|d| d.id == device_id) {
            let (c, d) = (channel.clone(), device.clone());
            return Ok((c, d));
        }
    }
    bail!("unknown device {} (ids look like '<channel>/<device>')", opentag_core::pyfmt::py_repr_str(device_id))
}

async fn cmd_read(config_dir: &Path, device_id: &str, tag: Option<&str>) -> Result<i32> {
    logging::configure("WARNING", None, To::Stderr);
    let (channel, device) = find_device(config_dir, device_id)?;
    let factory = opentag_drivers::default_factory();
    let plan = plan_device(&device, &factory);
    if let Some(e) = &plan.error {
        bail!("{device_id}: {e}");
    }
    let invalid = plan.invalid();
    let single = Channel { devices: vec![device.clone()], ..channel };
    let store = Arc::new(TagStore::new());
    let plans = [(device.id.clone(), Arc::new(plan))].into_iter().collect();
    let worker = ChannelWorker::new(&single, &plans, store, factory, WorkerOptions::default());
    let result = worker.read_once(&device.id).await;
    let why = worker.device_status(&device.id).and_then(|s| s.last_error);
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
    let bad = values.values().filter(|tv| tv.quality != opentag_core::value::Quality::Good).count();
    // why a value is not good: on stderr, so that the table stays three columns
    for name in &names {
        if let Some(reason) = invalid.get(name) {
            eprintln!("{name}: {reason}");
        }
    }
    if let (true, Some(why)) = (bad > 0, why) {
        eprintln!("{}: {why}", device.id);
    }
    Ok(if bad == 0 { 0 } else { 3 })
}

async fn cmd_browse(
    config_dir: &Path,
    device_id: &str,
    parent: Option<String>,
    depth: u32,
    out: Option<&Path>,
) -> Result<i32> {
    use opentag_core::driver::{BrowseKind, BrowseRequest, BROWSE_LIMIT, BROWSE_MAX_DEPTH};
    logging::configure("WARNING", None, To::Stderr);
    let (channel, device) = find_device(config_dir, device_id)?;
    if !(1..=BROWSE_MAX_DEPTH).contains(&depth) {
        bail!("--depth must be 1 to {BROWSE_MAX_DEPTH}");
    }
    let factory = opentag_drivers::default_factory();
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
                BrowseKind::Tag => n.dtype.map_or("(not readable)", |d| d.as_str()).to_string(),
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
    logging::configure("WARNING", None, To::Stderr);
    let (_, device) = find_device(config_dir, device_id)?;
    let factory = opentag_drivers::default_factory();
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
    let factory = opentag_drivers::default_factory();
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

fn cmd_modbus_map(cmd: ModbusMapCmd) -> Result<i32> {
    use opentag_core::config::modbus_server::{ModbusQualityBlock, ModbusTable, WordOrder};
    use opentag_north_modbus::generate::{generate, render_csv, render_yaml, Options};
    let table = |s: &str| match s {
        "holding" => ModbusTable::Holding,
        "coils" => ModbusTable::Coils,
        "discrete" => ModbusTable::Discrete,
        _ => ModbusTable::Input,
    };
    let ModbusMapCmd::Generate {
        config,
        channel,
        device,
        unit,
        start,
        numbers,
        bools,
        word_order,
        quality,
        quality_table,
        quality_address,
        format,
        out,
        force,
    } = cmd;
    // refuse before any work when the file is there
    if let Some(path) = &out {
        if path.exists() && !force {
            eprintln!("modbus-map: {} exists; --force replaces it", path.display());
            return Ok(1);
        }
    }
    let loaded = load_config(&config).map_err(|e| anyhow::anyhow!("config: {e}"))?;
    let opts = Options {
        channels: channel,
        devices: device,
        unit,
        start,
        numbers: table(&numbers),
        bools: table(&bools),
        word_order: if word_order == "little" { WordOrder::Little } else { WordOrder::Big },
        quality: quality.then(|| ModbusQualityBlock {
            enabled: true,
            table: table(&quality_table),
            address: quality_address,
        }),
    };
    let generated = match generate(&loaded.channels, &opts) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("modbus-map: {e}");
            return Ok(1);
        }
    };
    let text = if format == "csv" { render_csv(&generated) } else { render_yaml(&generated) };
    let have = loaded.poller.modbus_server.map.len();
    match &out {
        Some(path) => {
            std::fs::write(path, &text).with_context(|| format!("write {}", path.display()))?;
            println!("wrote {} map entries to {}", generated.cfg.map.len(), path.display());
        }
        None => {
            use std::io::Write as _;
            if let Err(e) = write!(std::io::stdout(), "{text}") {
                anyhow::ensure!(e.kind() == std::io::ErrorKind::BrokenPipe, "failed printing to stdout: {e}");
            }
        }
    }
    for s in &generated.skipped {
        eprintln!("skipped {}: {}", s.tag, s.reason);
    }
    eprintln!("{} mapped, {} skipped", generated.cfg.map.len(), generated.skipped.len());
    if have > 0 && format == "yaml" {
        eprintln!("note: node.yaml already has a modbus_server map of {have} entries; this one does not replace it, put the block there yourself");
    }
    Ok(0)
}

fn cmd_tags(cmd: TagsCmd) -> Result<i32> {
    use opentag_core::config::kep_csv::{parse_kep_csv, render_kep_csv, tag_json_without_defaults};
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
            let tags = opentag_core::config::generate::generate(&spec).map_err(|e| anyhow::anyhow!("template: {e}"))?;
            let mut candidate = dev.clone();
            let mut fresh: Vec<String> = Vec::new();
            for t in &tags {
                let tag: opentag_core::config::Tag = serde_json::from_value(t.clone()).context("a generated tag")?;
                if !candidate.tags.iter().any(|x| x.name == tag.name) {
                    fresh.push(tag.name.clone());
                    candidate.tags.push(tag);
                }
            }
            let invalid =
                opentag_core::registry::plan_device(&candidate, &opentag_drivers::default_factory()).invalid();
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
            let factory = opentag_drivers::default_factory();
            // best effort: a driver that cannot plan without parameters is not judged
            let check = |driver: &str, tag: &opentag_core::config::Tag| -> Option<String> {
                let dev = opentag_core::config::Device::new(
                    "csv/check",
                    "csv",
                    "check",
                    driver,
                    "192.0.2.1",
                    1,
                    vec![tag.clone()],
                );
                opentag_core::registry::plan_device(&dev, &factory).invalid().get(&tag.name).cloned()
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
    use opentag_core::config::kep_import::{import_kep, write_outputs_v2};
    if opentag_core::config::is_v2(config) {
        bail!(
            "{} has a project; to merge a new export into it use `import-kep <export> --into {}` (add --dry-run to look first)",
            config.display(),
            config.display()
        );
    }
    let mut result =
        import_kep(project, &opentag_core::config::PollerConfig::default().defaults).map_err(|e| anyhow::anyhow!(e))?;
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
    use opentag_core::config::audit::{Actor, AuditLog};
    use opentag_core::config::import_merge::Prefer;
    use opentag_core::config::kep_import::{import_kep, write_review_reports};
    use opentag_core::config::writes::ConfigWriter;
    if !opentag_core::config::is_v2(dir) {
        bail!(
            "{} has no project: --into needs an existing project v2 (to start one, import into an empty directory with `import-kep <export> -c <dir>`)",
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
        // the audit log cuts off an entry that is not finished, and says only in the log what it was
        logging::configure("WARNING", None, To::Stderr);
        // the node's audit log, when its config names one (relative to the working directory, as for `run`)
        let audit_path = opentag_core::config::loader::load_node(dir)
            .ok()
            .map(|n| n.api.audit_log)
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
        let audit = AuditLog::new(audit_path);
        let who = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "cli".into());
        let actor = Actor { who, role: "admin".into(), via: "cli".into() };
        let revision = opentag_core::config::config_revision(dir);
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
    for line in opentag_core::config::import_project::summary_lines(&report) {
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
        import_kep(project, &opentag_core::config::PollerConfig::default().defaults).map_err(|e| anyhow::anyhow!(e))?;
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

/// Which drivers (`KNOWN_DRIVERS`, in its order) this build can poll: `implemented` (compiled in) and `not_compiled_in` (the
/// Cargo feature is off). `not_implemented` is always empty since every driver has a crate; it stays for the scripts that
/// read it.
fn drivers_json() -> serde_json::Value {
    let compiled = opentag_drivers::compiled_in();
    let (implemented, off): (Vec<&str>, Vec<&str>) =
        opentag_core::config::KNOWN_DRIVERS.iter().partition(|d| compiled.contains(d));
    serde_json::json!({"implemented": implemented, "not_compiled_in": off, "not_implemented": []})
}

/// The allocator of glibc keeps what a thread has freed for that thread: after some large answers of the API there were 3 GB that
/// nothing used (D-818).
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    let mut cli = Cli::parse();
    // for `run --child` only. Nothing the engine starts, and no setting that names a variable, gets to see it
    let secret = std::env::var(opentag_shared::child::SECRET_ENV).ok();
    std::env::remove_var(opentag_shared::child::SECRET_ENV);
    if let Cmd::Run(args) = &mut cli.cmd {
        args.secret = secret;
    }
    opentag_drivers::register_load_checks();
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
    // the secrets that were typed into the web UI (`opentag.ui.env`); a variable the environment sets (the admin's env file,
    // the service environment) wins
    if let Cmd::Run(run::Args { config, .. }) | Cmd::Check { config, .. } = &cli.cmd {
        opentag_core::config::ui_env::load_ui_env(config);
    }
    let runtimes = match &cli.cmd {
        Cmd::Run(args) => Runtimes::of_the_engine(&args.config),
        _ => Runtimes::one(),
    };
    let runtimes = runtimes.expect("tokio runtime");
    let code = runtimes.block_on(async {
        match cli.cmd {
            Cmd::Check { config, site, verbose } => {
                let factory = opentag_drivers::default_factory();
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
            Cmd::Discover(args) => Ok(discover::command(args).await),
            Cmd::User(args) => Ok(user::command(&args.config, args.cmd)),
            Cmd::Config(args) => Ok(config_cmd::command(args)),
            Cmd::Role(args) => Ok(user::role_command(&args.config, args.cmd)),
            Cmd::Healthcheck => healthcheck::run(),
            Cmd::Witness { listen, pair, secret_env, state_dir } => {
                redundancy::witness::serve(&listen, &pair, &secret_env, &state_dir).await.map(|()| 0).map_err(|e| anyhow::anyhow!(e))
            }
            Cmd::Run(args) => run::command(args, &runtimes.lanes()).await,
            Cmd::Drivers => {
                println!("{}", drivers_json());
                Ok(0)
            }
            Cmd::Tags { cmd } => cmd_tags(cmd),
            Cmd::ModbusMap { cmd } => cmd_modbus_map(cmd),
            Cmd::ImportKep { project, config, reports, into, dry_run, prefer } => match into {
                Some(dir) => cmd_import_kep_into(&project, &dir, &reports, dry_run, &prefer),
                None if dry_run => bail!("--dry-run belongs to --into <dir> (merging into an existing project)"),
                None => cmd_import_kep(&project, &config, &reports),
            },
            Cmd::Init { config, instance, title } => match opentag_core::config::init::init(&config, &instance, &title) {
                Ok(files) => {
                    for f in files {
                        println!("wrote {}", f.display());
                    }
                    println!(
                        "next: opentag-engine run --config {}, then open http://127.0.0.1:8080/ui/ on this computer to make the first account and to add devices",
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
                let log = opentag_core::config::audit::AuditLog::new(Some(path.clone()));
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
                let revision = load_config(&config).ok().map(|_| opentag_core::config::config_revision(&config));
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
    runtimes.shutdown(std::time::Duration::from_secs(2));
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drivers_json_partitions_the_known_drivers() {
        let v = drivers_json();
        let names = |k: &str| -> Vec<String> {
            v[k].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect()
        };
        let implemented = names("implemented");
        // the JSON lists follow KNOWN_DRIVERS order, `compiled_in` the registry's: compare as sets
        let mut expected: Vec<String> = opentag_drivers::compiled_in().iter().map(|s| s.to_string()).collect();
        expected.sort();
        let mut got = implemented.clone();
        got.sort();
        assert_eq!(got, expected, "{v}");
        let mut all: Vec<String> =
            implemented.iter().chain(&names("not_compiled_in")).chain(&names("not_implemented")).cloned().collect();
        all.sort();
        let mut known: Vec<String> = opentag_core::config::KNOWN_DRIVERS.iter().map(|s| s.to_string()).collect();
        known.sort();
        assert_eq!(all, known, "every known driver in exactly one list");
        #[cfg(feature = "driver-modbus-tcp")]
        assert!(implemented.contains(&"modbus_tcp".to_string()), "{v}");
    }
}
