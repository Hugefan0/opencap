//! `opentag-engine config`: the configuration in `opentag.db` for whoever can log on to the computer (ADR-0024): to look at it, take it
//! out and in, change a setting when the web UI cannot be opened, and go back to an older version. It works whether the engine runs or
//! not; a running engine shows what was done here as a pending change, and writes it to its audit log.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context as _, Result};
use clap::{Args, Subcommand};
use opentag_core::config::audit::{Actor, AuditLog};
use opentag_core::config::loader::{NODE_FILE, PROJECT_FILE};
use opentag_core::config::restore::{compare, Writes};
use opentag_core::config::settings_edit::{read_settings, value_of, NewSettings, Rights};
use opentag_core::config::store::{self, Documents};
use opentag_core::config::writes::{ConfigWriter, Outcome, WriteFailure};
use opentag_core::config::{config_revision, loader};
use serde_json::{json, Map, Value as Json};

use crate::user::os_user;

/// The arguments of `opentag-engine config`.
#[derive(Args)]
pub struct ConfigArgs {
    /// The configuration folder of the engine
    #[arg(short, long, global = true, default_value = "config")]
    pub config: PathBuf,
    #[command(subcommand)]
    pub cmd: ConfigCmd,
}

#[derive(Subcommand)]
pub enum ConfigCmd {
    /// Print a document: the settings of the node, or the project.
    Show {
        #[arg(default_value = NODE_FILE, value_parser = [PROJECT_FILE, NODE_FILE])]
        document: String,
    },
    /// Write the project and the settings of the node as project.json and node.yaml into a folder.
    Export {
        /// The folder; it is made when it is not there
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
        /// An older version, by its number in `config history`
        #[arg(long, value_name = "NUMBER")]
        version: Option<i64>,
        /// Replace files that are there
        #[arg(long)]
        overwrite: bool,
    },
    /// Take in project.json, node.yaml or both, if the engine would start with them. A name without a folder is looked for in the
    /// configuration folder too.
    Import {
        #[arg(required = true, value_name = "FILE")]
        files: Vec<PathBuf>,
    },
    /// Print one setting of the node, such as `mqtt.host`, or all with their values.
    Get { setting: Option<String> },
    /// Change one setting of the node. The value is YAML: `config set mqtt.port 8883`.
    Set {
        setting: String,
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
    /// Go back to the default of one setting of the node.
    Unset { setting: String },
    /// Who changed what: the versions of the configuration, newest first.
    History {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// What the version of this number changed
        #[arg(long, value_name = "NUMBER")]
        version: Option<i64>,
    },
    /// Go back to an older version, by its number in `config history`.
    Restore {
        version: i64,
        /// Which PLC writes are allowed after it, when the version allows others than now
        #[arg(long, value_parser = ["as-now", "as-then"])]
        writes: Option<String>,
    },
    /// After opentag.db was damaged, or changed by something other than OpenTag: go back to the newest version that is whole.
    Repair,
}

/// Returns the exit code.
pub fn command(args: ConfigArgs) -> i32 {
    match run(&args.config, args.cmd) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("config: {e:#}");
            1
        }
    }
}

fn failed(e: WriteFailure) -> anyhow::Error {
    anyhow!(e.message)
}

fn actor() -> Actor {
    Actor { who: os_user(), role: "admin".into(), via: "cli".into() }
}

fn run(dir: &Path, cmd: ConfigCmd) -> Result<()> {
    if !matches!(cmd, ConfigCmd::Import { .. })
        && !store::is_there(dir)
        && ![NODE_FILE, PROJECT_FILE].iter().any(|document| store::has(dir, document))
    {
        bail!("{} has no configuration: --config is the configuration folder of the engine", dir.display());
    }
    // the running engine writes to the audit log what it finds in the history
    let (writer, no_log, actor) = (ConfigWriter::new(dir), AuditLog::new(None), actor());
    let rights = Rights::COMMAND_LINE;
    match cmd {
        ConfigCmd::Show { document } => print!("{}", store::text(dir, &document)?),
        ConfigCmd::Export { out, version, overwrite } => export(dir, &out, version, overwrite)?,
        ConfigCmd::Import { files } => {
            let done = writer.import_documents(&no_log, &actor, rights, read_files(dir, &files)?).map_err(failed)?;
            say(&done, "taken in");
        }
        ConfigCmd::Get { setting } => get(dir, setting.as_deref())?,
        ConfigCmd::Set { setting, value } => {
            let value = value_of(&value).map_err(|e| anyhow!(e))?;
            set(dir, &writer, &no_log, &actor, setting, value)?;
        }
        ConfigCmd::Unset { setting } => set(dir, &writer, &no_log, &actor, setting, Json::Null)?,
        ConfigCmd::History { limit, version: None } => history(dir, limit)?,
        ConfigCmd::History { version: Some(version), .. } => print_changes(dir, version)?,
        ConfigCmd::Restore { version, writes } => {
            let writes = writes.map(|w| if w == "as-now" { Writes::AsNow } else { Writes::AsThen });
            let revision = config_revision(dir);
            let done = writer.restore(&no_log, &actor, rights, version, writes, Some(&revision)).map_err(|e| {
                let how = if e.status == 409 { "; add --writes as-now or --writes as-then" } else { "" };
                anyhow!("{}{how}", e.message)
            })?;
            say(&done, &format!("as in version {version}"));
        }
        ConfigCmd::Repair => match store::repair(dir, &actor)? {
            Some(version) => println!("the configuration is that of version {} again ({})", version.id, version.time),
            None => println!("the newest version is whole: nothing to do"),
        },
    }
    Ok(())
}

fn say(done: &Outcome, what: &str) {
    done.warnings.iter().for_each(|warning| eprintln!("config: {warning}"));
    if !done.comments_lost.is_empty() {
        eprintln!("config: the comments in the changed block are gone; `config history` has the version before");
    }
    if done.files.is_empty() {
        println!("nothing is different");
    } else {
        println!("{} {what}: revision {}", done.files.join(" and "), done.revision);
        println!("a running engine takes it over when it reloads the configuration");
    }
}

fn set(dir: &Path, writer: &ConfigWriter, log: &AuditLog, actor: &Actor, setting: String, value: Json) -> Result<()> {
    let revision = config_revision(dir);
    let values: Map<String, Json> = std::iter::once((setting.clone(), value)).collect();
    let new = NewSettings::Values(&values);
    let done = writer.change_settings(log, actor, Rights::COMMAND_LINE, &new, Some(&revision)).map_err(failed)?;
    say(&done, &format!("changed at {setting}"));
    Ok(())
}

fn get(dir: &Path, setting: Option<&str>) -> Result<()> {
    let read = read_settings(dir).map_err(failed)?;
    let settings = read["settings"].as_array().into_iter().flatten();
    let path = |field: &Json| field["path"].as_str().unwrap_or_default().to_string();
    let value = |field: &Json| if field["value"].is_null() { field["default"].clone() } else { field["value"].clone() };
    let Some(setting) = setting else {
        settings.for_each(|field| println!("{}: {}", path(field), value(field)));
        return Ok(());
    };
    let below = format!("{setting}.");
    let found: Vec<&Json> =
        settings.filter(|field| path(field) == setting || path(field).starts_with(&below)).collect();
    match found[..] {
        [] => bail!("there is no setting {setting:?}; `config get` lists all"),
        [one] if path(one) == setting => match value(one) {
            Json::String(text) => println!("{text}"),
            value => println!("{value}"),
        },
        ref several => several.iter().for_each(|field| println!("{}: {}", path(field), value(field))),
    }
    Ok(())
}

fn export(dir: &Path, out: &Path, version: Option<i64>, overwrite: bool) -> Result<()> {
    let documents = match version {
        Some(id) => version_of(dir, id)?,
        None => Documents { project: store::project(dir).ok(), node: store::node_text(dir).ok() },
    };
    let same = |a: &Path, b: &Path| matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b);
    if same(dir, out) {
        bail!(
            "{} is the configuration folder itself, where nothing reads these files: choose another one",
            out.display()
        );
    }
    fs::create_dir_all(out).with_context(|| format!("cannot make {}", out.display()))?;
    let texts = documents.texts();
    if let Some((name, _)) = texts.iter().find(|(name, _)| !overwrite && out.join(name).exists()) {
        bail!("{} is there already: --overwrite replaces it", out.join(name).display());
    }
    for (name, text) in texts {
        let file = out.join(name);
        fs::write(&file, text).with_context(|| format!("cannot write {}", file.display()))?;
        println!("{}", file.display());
    }
    Ok(())
}

fn version_of(dir: &Path, id: i64) -> Result<Documents> {
    match store::documents(dir, id) {
        Ok((_, documents)) => Ok(documents),
        Err(store::StoreError::NotFound) => bail!("there is no version {id} (any more)"),
        Err(e) => Err(e.into()),
    }
}

fn read_files(dir: &Path, files: &[PathBuf]) -> Result<Documents> {
    let mut found = Documents { project: None, node: None };
    for file in files {
        let beside = dir.join(file);
        let file = if !file.exists() && beside.exists() { &beside } else { file };
        let text = fs::read_to_string(file).with_context(|| format!("cannot read {}", file.display()))?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_string();
        let ends = |ends: &[&str]| file.extension().is_some_and(|e| ends.iter().any(|end| e.eq_ignore_ascii_case(end)));
        if ends(&["json"]) && found.project.is_none() {
            let doc = serde_json::from_str(&text).with_context(|| format!("{} is not JSON", file.display()))?;
            found.project = Some(doc);
        } else if ends(&["yaml", "yml"]) && found.node.is_none() {
            loader::node_from_text(&text).with_context(|| file.display().to_string())?;
            found.node = Some(text);
        } else {
            bail!("{}: give one project (.json), one file of settings (.yaml), or both", file.display());
        }
    }
    Ok(found)
}

fn history(dir: &Path, limit: usize) -> Result<()> {
    println!("{:>6}  {:<20}  {:<14}  {:<6}  WHAT", "NUMBER", "TIME", "WHO", "VIA");
    for v in store::versions(dir, None, limit)? {
        println!("{:>6}  {:<20}  {:<14}  {:<6}  {} {}", v.id, v.time, v.who, v.via, v.action, v.target);
    }
    Ok(())
}

fn print_changes(dir: &Path, id: i64) -> Result<()> {
    let after = version_of(dir, id)?;
    let before = store::versions(dir, Some(id), 1)?.first().map(|before| before.id);
    let before = before.map_or(Ok(Documents { project: None, node: None }), |id| version_of(dir, id))?;
    let found = compare(&before, &after);
    for (document, found) in [(PROJECT_FILE, found.project), (NODE_FILE, found.node)] {
        for change in &found.list {
            println!(
                "{document}: {}: {} -> {}",
                change["path"].as_str().unwrap_or_default(),
                change["old"],
                change["new"]
            );
        }
        if found.more > 0 {
            println!("{document}: and {} more", found.more);
        }
    }
    Ok(())
}

/// What was done to the configuration while nobody was asked through the API goes into the audit log: by the engine when it starts, and
/// once a second. It waits for the disk.
pub fn audit_what_was_done_here(dir: &Path, audit: &AuditLog) {
    let versions = match store::not_audited(dir) {
        Ok(versions) => versions,
        Err(e) => return tracing::debug!(error = %e, "config.history_not_read"),
    };
    for version in versions {
        let changes = (version.via == "cli").then(|| {
            let before = store::versions(dir, Some(version.id), 1).ok()?.first()?.id;
            let of = |id| store::documents(dir, id).ok().map(|(_, documents)| documents);
            let found = compare(&of(before)?, &of(version.id)?);
            Some(found.project.list.into_iter().chain(found.node.list).collect::<Vec<_>>())
        });
        let change = opentag_core::config::audit::Change {
            action: version.action.clone(),
            target: version.target.clone(),
            revision: Some(version.revision().to_string()),
            files: None,
            changes: changes.flatten(),
            detail: Some(json!({"version": version.id, "time": version.time})),
        };
        let actor = Actor { who: version.who.clone(), role: version.role.clone(), via: version.via.clone() };
        if let Err(e) = audit.record(&actor, &change) {
            return tracing::warn!(error = %e, version = version.id, "config.change_not_recorded");
        }
        if let Err(e) = store::set_audited(dir, version.id) {
            return tracing::warn!(error = %e, version = version.id, "config.change_not_marked");
        }
    }
}
