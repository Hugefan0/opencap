//! Loading a config directory: the project (`project.json`, ADR-0013) and the node's settings (`node.yaml`, optional).
//!
//! Both files are parsed into their models and checked, then the project is made ready to run ([`finalize_project`]): the
//! settings of tag groups folded into their tags, the topics nobody set, what two sections must agree on (a stream's
//! connection, a log group's destination, an alarm's tag), and the checks the driver crates add
//! ([`register_load_check`]). What does not stop the engine is a warning (printed by `opentag-engine check`).
//!
//! [`load_config`] loads what is on disk, [`load_with`] the directory with another project in place of the one on disk:
//! what a change through the API is checked with before it is written.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde_json::{Map, Value as Json};

use super::drivers::driver_info;
use super::models::*;
use super::store::{self, StoreError};
use super::{default_topic, ids_text, read_files, revision_of, with_scripts};
use crate::pyfmt::py_repr_str as r;
use crate::sync::lock;

/// The project (ADR-0013): channels, devices, tags, streams, alarms, derived tags and log groups.
pub const PROJECT_FILE: &str = "project.json";
/// The settings of the node that runs it.
pub const NODE_FILE: &str = "node.yaml";

/// A check the driver crates add to every load: it sees the channels as the engine runs them (group settings folded in)
/// and returns warnings, or an error text that makes the configuration invalid. Core cannot see the drivers, so
/// `opentag-drivers` registers its checks at start-up (`register_load_checks`).
pub type LoadCheck = fn(&[Channel]) -> Result<Vec<String>, String>;

static LOAD_CHECKS: std::sync::Mutex<Vec<LoadCheck>> = std::sync::Mutex::new(Vec::new());

/// Add a driver check to every following load (a check already added is not added twice).
pub fn register_load_check(check: LoadCheck) {
    let mut checks = lock(&LOAD_CHECKS);
    if !checks.iter().any(|c| std::ptr::fn_addr_eq(*c, check)) {
        checks.push(check);
    }
}

fn run_load_checks(channels: &[Channel], warnings: &mut Vec<String>) -> Result<(), ConfigError> {
    let checks: Vec<LoadCheck> = lock(&LOAD_CHECKS).clone();
    for check in checks {
        warnings.extend(check(channels).map_err(invalid)?);
    }
    Ok(())
}
const LIST_LIMIT: usize = 5;

#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub poller: PollerConfig,
    pub channels: Vec<Channel>,
    pub excluded: Vec<ExcludedDevice>,
    pub warnings: Vec<String>,
    /// The project's `name` (system tag `_ProjectName`); `None` = the config directory's name.
    pub project_name: Option<String>,
    /// The project's `title` (system tag `_ProjectTitle`).
    pub project_title: String,
    /// Derived tags (docs/spec/derived-tags.md).
    pub derived: Vec<super::derived::DerivedSpec>,
    /// Alarm definitions (docs/spec/alarms.md).
    pub alarms: Vec<super::alarms::AlarmSpec>,
    /// Data logger groups (docs/spec/data-logger.md).
    pub log_groups: Vec<super::logger::LogGroup>,
    /// Output streams (RFC 0006).
    pub streams: Vec<super::streams::StreamSpec>,
}

impl LoadedConfig {
    /// Every channel a tag path can name: the project's, and the virtual channels of the derived tags.
    pub fn tag_channels(&self) -> Vec<Channel> {
        let mut out = self.channels.clone();
        out.extend(super::derived::virtual_channels(&self.derived));
        out
    }

    pub fn devices(&self) -> impl Iterator<Item = &Device> {
        self.channels.iter().flat_map(|c| c.devices.iter())
    }
}

#[derive(Debug)]
pub enum ConfigError {
    /// The directory has no `project.json`: it is empty, or it holds the files of the old layout (D-424).
    NotFound(String),
    /// An unreadable file, bad JSON or YAML, or a value the schema or a rule of the project refuses.
    Invalid(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::NotFound(m) | ConfigError::Invalid(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ConfigError {}

fn invalid(msg: impl Into<String>) -> ConfigError {
    ConfigError::Invalid(msg.into())
}

fn cannot_read(path: &Path, e: StoreError) -> ConfigError {
    match e {
        // it names the document
        StoreError::Document(_) | StoreError::Altered(_) => {
            let message = e.to_string();
            let whole = path.display().to_string();
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            invalid(message.strip_prefix(&name).map(|rest| format!("{whole}{rest}")).unwrap_or(message))
        }
        _ => invalid(format!("{}: cannot read: {e}", path.display())),
    }
}

/// The settings of the node in `dir` as they are written: missing or empty -> `{}`; the top level must be a mapping.
pub fn node_settings(dir: &Path) -> Result<Map<String, Json>, ConfigError> {
    match store::node_text(dir) {
        Ok(text) => yaml_from(&named(dir, NODE_FILE), &text),
        Err(StoreError::NotFound) => Ok(Map::new()),
        Err(e) => Err(cannot_read(&named(dir, NODE_FILE), e)),
    }
}

/// How a message names a document of `dir`: the path of the file, or the name alone when it is in the database.
fn named(dir: &Path, name: &str) -> PathBuf {
    if store::is_there(dir) {
        name.into()
    } else {
        dir.join(name)
    }
}

/// `text` as a mapping; `path` is how a message names the file.
pub(super) fn yaml_from(path: &Path, text: &str) -> Result<Map<String, Json>, ConfigError> {
    let has_content =
        text.lines().any(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#') && l.trim() != "---");
    if !has_content {
        return Ok(Map::new());
    }
    let data: Json =
        serde_yaml_ng::from_str(text).map_err(|e| invalid(format!("{}: invalid YAML: {e}", path.display())))?;
    match data {
        Json::Null => Ok(Map::new()),
        Json::Object(m) => Ok(m),
        other => Err(invalid(format!("{}: top level must be a mapping, got {}", path.display(), py_type_name(&other)))),
    }
}

fn py_type_name(v: &Json) -> &'static str {
    match v {
        Json::Null => "NoneType",
        Json::Bool(_) => "bool",
        Json::Number(n) if n.is_f64() => "float",
        Json::Number(_) => "int",
        Json::String(_) => "str",
        Json::Array(_) => "list",
        Json::Object(_) => "dict",
    }
}

fn model<T: DeserializeOwned>(what: &Path, value: Json) -> Result<T, ConfigError> {
    from_json(value).map_err(|e| invalid(format!("{}: {e}", what.display())))
}

/// Deserialize with the failing field's location in front
/// (`channels.0.devices.0.port: invalid type: ...`), so the message names what to fix.
pub fn from_json<T: DeserializeOwned>(value: Json) -> Result<T, String> {
    serde_path_to_error::deserialize(value).map_err(|e| {
        let msg = explain_yaml11_bool(e.inner().to_string());
        let path = py_path(e.path());
        if path.is_empty() {
            msg
        } else {
            format!("{path}: {msg}")
        }
    })
}

/// A location in a document: dotted, list indexes as plain numbers (`tags.1.dtype`).
fn py_path(path: &serde_path_to_error::Path) -> String {
    use serde_path_to_error::Segment;
    let parts: Vec<String> = path
        .iter()
        .filter_map(|seg| match seg {
            Segment::Seq { index } => Some(index.to_string()),
            Segment::Map { key } => Some(key.clone()),
            Segment::Enum { variant } => Some(variant.clone()),
            Segment::Unknown => None,
        })
        .collect();
    parts.join(".")
}

/// Words people write for a boolean that serde_yaml_ng (YAML 1.2) reads as strings (`true` and `false` when quoted).
const YAML11_BOOLS: [&str; 10] = ["yes", "no", "on", "off", "y", "n", "true", "false", "t", "f"];

/// Turn serde's `invalid type: string "yes", expected a boolean` into a message that says what to change (D-032):
/// people write `yes` and `on` because other YAML tools take them.
fn explain_yaml11_bool(msg: String) -> String {
    const HEAD: &str = "invalid type: string \"";
    if let Some(rest) = msg.strip_prefix(HEAD) {
        if let Some((word, tail)) = rest.split_once('"') {
            if tail.contains("expected a boolean") && YAML11_BOOLS.contains(&word.to_ascii_lowercase().as_str()) {
                return format!(
                    "{word:?} is a YAML 1.1 boolean spelling that this engine does not accept; use true or false{}",
                    tail.find(" at line").map(|i| &tail[i..]).unwrap_or("")
                );
            }
        }
    }
    msg
}

/// The rules of `sparkplug` that need the project's devices (#51). Errors only while enabled.
fn sparkplug_checks(poller: &PollerConfig, channels: &[Channel]) -> Result<Vec<String>, String> {
    use crate::pyfmt::py_repr_str as r;
    let cfg = &poller.sparkplug;
    let ids: std::collections::HashSet<&str> =
        channels.iter().flat_map(|c| &c.devices).map(|d| d.id.as_str()).collect();
    let warnings = cfg
        .devices
        .keys()
        .filter(|dev| !ids.contains(dev.as_str()))
        .map(|dev| format!("{NODE_FILE}: sparkplug.devices: unknown device id {}; entry ignored", r(dev)))
        .collect();
    if !cfg.enabled {
        return Ok(warnings);
    }
    let mut seen: std::collections::HashMap<String, &str> = std::collections::HashMap::new();
    for d in channels.iter().flat_map(|c| &c.devices).filter(|d| d.enabled) {
        let sp = cfg.device_id(d);
        if let Some(err) = crate::config::models::sparkplug_id_error(&format!("device id of {}", r(&d.id)), &sp) {
            return Err(format!("{NODE_FILE}: {err}; map it in sparkplug.devices"));
        }
        if let Some(other) = seen.get(&sp) {
            return Err(format!(
                "{NODE_FILE}: sparkplug: {} and {} both get the Sparkplug device id {}; map one in sparkplug.devices",
                r(other),
                r(&d.id),
                r(&sp)
            ));
        }
        seen.insert(sp, d.id.as_str());
    }
    Ok(warnings)
}

/// Warnings for MQTT topics and SubDeviceIds shared by several devices.
fn duplicate_warnings(devices: &[&Device]) -> Vec<String> {
    let mut out = Vec::new();
    for (what, attr) in [("MQTT topic", "topic"), ("SubDeviceId", "sub_device_id")] {
        let mut users: indexmap::IndexMap<String, Vec<String>> = Default::default();
        for d in devices {
            let value = if attr == "topic" { &d.publish.topic } else { &d.publish.sub_device_id };
            if let Some(v) = value.as_ref().filter(|v| !v.is_empty()) {
                users.entry(v.clone()).or_default().push(d.id.clone());
            }
        }
        for (value, ids) in users {
            if ids.len() > 1 {
                out.push(format!("{what} {} is used by {} devices: {}", r(&value), ids.len(), ids_text(&ids)));
            }
        }
    }
    out
}

/// The settings of the node in `dir`, checked (none: the defaults).
pub fn load_node(dir: &Path) -> Result<PollerConfig, ConfigError> {
    node_model(&named(dir, NODE_FILE), node_settings(dir)?)
}

/// `text` as the node's settings, checked as [`load_node`] does; messages name the file without a directory.
pub fn node_from_text(text: &str) -> Result<PollerConfig, ConfigError> {
    let path = Path::new(NODE_FILE);
    node_model(path, yaml_from(path, text)?)
}

fn node_model(path: &Path, settings: Map<String, Json>) -> Result<PollerConfig, ConfigError> {
    let poller: PollerConfig = model(path, Json::Object(settings))?;
    poller.mqtt.validate().map_err(|e| invalid(format!("{}: mqtt: {e}", path.display())))?;
    poller.api.validate().map_err(|e| invalid(format!("{}: api: {e}", path.display())))?;
    poller.payload.validate().map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    poller.opcua_server.validate().map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    poller.saf.validate().map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    if !(0.0..=8760.0).contains(&poller.check.outage_hours) {
        return Err(invalid(format!(
            "{}: check.outage_hours: {} is not between 0 and 8760 (a year)",
            path.display(),
            poller.check.outage_hours
        )));
    }
    poller.sparkplug.validate().map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    poller.writes.validate().map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    poller.streams.validate().map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    poller.modbus_server.validate().map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    poller.iec104_server.validate().map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    poller.dnp3_server.validate().map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    poller.redundancy.validate().map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    poller.alarms.validate().map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    poller.derived.validate().map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    poller.logger.validate().map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    poller.runtime.validate().map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    super::outbox_layout::validate_distinct(&poller).map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    super::streams::validate_connections(&poller.connections)
        .map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    Ok(poller)
}

/// True when `config_dir` holds a project v2.
pub fn is_v2(config_dir: &Path) -> bool {
    store::has(config_dir, PROJECT_FILE)
}

/// The files of the old layout, which are not read (D-424): a directory with only these is refused, beside a project
/// each one is a warning.
pub(super) const LEGACY_FILES: [&str; 4] = ["poller.yaml", "devices.json", "devices_map.yaml", "overrides.yaml"];

/// Load the config directory: a project v2 and the node's settings. A directory with the files of the old
/// layout, or with no configuration at all, is refused with one message that says what to do.
pub fn load_config(config_dir: &Path) -> Result<LoadedConfig, ConfigError> {
    load_revision(config_dir).map(|(_, loaded)| loaded)
}

/// [`load_config`], and the revision of what it loaded: whoever saves another configuration in this moment
/// cannot give the devices that run the revision of others (D-754).
pub fn load_revision(config_dir: &Path) -> Result<(String, LoadedConfig), ConfigError> {
    let Some(now) = store::in_force(config_dir)? else { return load_files(config_dir) };
    let revision = with_scripts(config_dir, &now.revision);
    let project = now.project.ok_or_else(|| nothing_here(config_dir))?;
    let node = node_from_text(now.node.as_deref().unwrap_or_default())?;
    let loaded = load_from(config_dir, node, || Ok(project))?;
    store::loads(config_dir, &now.revision, &loaded.warnings);
    Ok((revision, loaded))
}

/// [`load_revision`] of the files of a directory that has no database.
fn load_files(config_dir: &Path) -> Result<(String, LoadedConfig), ConfigError> {
    if !is_v2(config_dir) {
        return Err(nothing_here(config_dir));
    }
    // read once: the revision is of the same bytes as what is loaded
    let files = read_files(config_dir);
    let revision = revision_of(config_dir, &files);
    let [project, node] = files;
    let path = config_dir.join(NODE_FILE);
    let node = match store::text_in(NODE_FILE, node) {
        Ok(text) => yaml_from(&path, &text)?,
        Err(StoreError::NotFound) => Map::new(),
        Err(e) => return Err(cannot_read(&path, e)),
    };
    let path = config_dir.join(PROJECT_FILE);
    let doc = store::text_in(PROJECT_FILE, project).and_then(|text| store::project_from_text(&text));
    let project = || project_of(&path, doc.map_err(|e| cannot_read(&path, e))?).map(Arc::new);
    load_from(config_dir, node_model(&config_dir.join(NODE_FILE), node)?, project).map(|loaded| (revision, loaded))
}

/// Why nothing can be loaded where there is no project.
fn nothing_here(config_dir: &Path) -> ConfigError {
    let dir = config_dir.display();
    let old: Vec<&str> = LEGACY_FILES.iter().copied().filter(|f| config_dir.join(f).exists()).collect();
    ConfigError::NotFound(if old.is_empty() {
        format!("{dir}: there is no configuration here: `opentag-engine init --config {dir}` creates one")
    } else {
        format!(
            "{dir}: this is an old (pre-release) configuration layout ({}), which this version does not read: opentag uses a \
             project ({PROJECT_FILE} + {NODE_FILE}). Start fresh with `opentag-engine init --config {dir}`, or import \
             your KEPServerEX export again with `opentag-engine import-kep <export> -c {dir}`. The old files are left \
             untouched",
            old.join(", ")
        )
    })
}

/// [`load_revision`], apart from the async threads: a large one takes seconds (D-656).
pub async fn read_config(config_dir: &Path) -> Result<(String, LoadedConfig), ConfigError> {
    let dir = config_dir.to_path_buf();
    let read = tokio::task::spawn_blocking(move || load_revision(&dir));
    read.await.unwrap_or_else(|e| Err(invalid(format!("the configuration cannot be read: {e}"))))
}

// --- project v2 (ADR-0013, #186) --------------------------------------------------------

/// Parse and validate the project in `dir`.
pub fn load_project(dir: &Path) -> Result<ProjectV2, ConfigError> {
    let path = named(dir, PROJECT_FILE);
    project_of(&path, store::project(dir).map_err(|e| cannot_read(&path, e))?)
}

/// `doc` as a project; `path` is how a message names it.
pub(super) fn project_of(path: &Path, doc: Json) -> Result<ProjectV2, ConfigError> {
    let version = doc.get("version");
    if version.and_then(Json::as_i64) != Some(2) {
        return Err(invalid(format!(
            "{}: version {}, a project v2 needs \"version\": 2",
            path.display(),
            version.map_or_else(|| "None".to_string(), crate::pyfmt::py_repr_json)
        )));
    }
    let project: ProjectV2 = model(path, doc)?;
    project.validate().map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    Ok(project)
}

/// The directory as [`load_config`] would load it with `project` as its project. Nothing is written.
pub fn load_with(config_dir: &Path, project: &Json) -> Result<LoadedConfig, ConfigError> {
    let node = load_node(config_dir)?;
    load_from(config_dir, node, || project_of(Path::new(PROJECT_FILE), project.clone()).map(Arc::new))
}

/// The same for both documents.
pub fn load_documents(config_dir: &Path, project: &Json, node: &str) -> Result<LoadedConfig, ConfigError> {
    let node = node_from_text(node)?;
    load_from(config_dir, node, || project_of(Path::new(PROJECT_FILE), project.clone()).map(Arc::new))
}

/// The same for `node` as the text of its settings.
pub fn load_with_node(config_dir: &Path, node: &str) -> Result<LoadedConfig, ConfigError> {
    let node = node_from_text(node)?;
    load_from(config_dir, node, || match store::in_force(config_dir)?.map(|now| now.project) {
        Some(project) => project.ok_or_else(|| nothing_here(config_dir)),
        None => load_project(config_dir).map(Arc::new),
    })
}

fn load_from(
    config_dir: &Path,
    node: PollerConfig,
    project: impl FnOnce() -> Result<Arc<ProjectV2>, ConfigError>,
) -> Result<LoadedConfig, ConfigError> {
    let mut warnings: Vec<String> = Vec::new();
    for name in LEGACY_FILES {
        if config_dir.join(name).exists() {
            warnings.push(format!("{name} is not read: {PROJECT_FILE} and {NODE_FILE} are the configuration"));
        }
    }
    for name in store::left_over(config_dir) {
        warnings.push(format!(
            "{name} is not read: the configuration is in {}. `opentag-engine config import {name}` takes it in",
            store::DB_FILE
        ));
    }
    let project = project()?;
    finalize_project(&project, node, warnings)
}

/// Make a parsed project ready to run: group settings folded into the tags, the naming rules, the checks between
/// sections and against the node's settings, unmapped serial devices disabled, default topics, the warnings about
/// SubDeviceIds and shared topics, and the driver crates' checks. `project` is not changed. The serial endpoint check
/// (host, port and transport of each serial device) happens where the driver is built.
pub fn finalize_project(
    project: &ProjectV2,
    node: PollerConfig,
    mut warnings: Vec<String>,
) -> Result<LoadedConfig, ConfigError> {
    // D-511, D-512: from here on the tags are the tags the engine reads: a disabled group switches its tags off and a
    // group's scan rate is the rate of the tags that have none, so every check below sees what the planner sees
    let folded;
    let project = if project.channels.iter().flat_map(|c| &c.devices).any(|d| !d.groups.is_empty()) {
        folded = ProjectV2 { channels: super::groups::fold_channels(&project.channels), ..project.clone() };
        &folded
    } else {
        project
    };
    let mut problems = underscore_names(&project.channels);
    problems.extend(name_rule_problems(&project.channels));
    if !problems.is_empty() {
        // errors, not warnings: system tags and paths rely on the names (system-tags spec 3.2, PRJ-13)
        let mut shown = problems.iter().take(LIST_LIMIT).cloned().collect::<Vec<_>>().join("; ");
        if problems.len() > LIST_LIMIT {
            shown.push_str(&format!("; ... (+{} more)", problems.len() - LIST_LIMIT));
        }
        return Err(invalid(format!(
            "{PROJECT_FILE}: {shown}. In a project v2 the naming rules are errors and names starting with '_' are reserved for system tags"
        )));
    }
    // TAG-15 (D-481): a name that is both a tag and a group through other tags' names loaded before; it is reported
    warnings.extend(super::groups::clash_warnings(&project.channels));
    // RFC 0002: grants are validated with the project; a build without the `writes` feature reports each one
    warnings.extend(
        super::grants::grant_warnings(&project.channels, &node.writes, cfg!(feature = "writes"))
            .map_err(|e| invalid(format!("{PROJECT_FILE}: {e}")))?,
    );
    if node.writes.enabled && node.writes.interfaces.iter().any(|i| i == "opcua_server") {
        if !node.opcua_server.enabled {
            warnings.push("writes.interfaces lists opcua_server, and the OPC UA server is off".into());
        } else if node.opcua_server.write_roles().next().is_none() {
            warnings.push(
                "writes.interfaces lists opcua_server, and no user of the OPC UA server has a write role \
                 (opcua_server.users[].write_role or x509_write_roles): nobody can write through it"
                    .into(),
            );
        }
    }
    // RFC 0006: streams are validated against the node's connections and limits
    warnings.extend(
        super::streams::check_streams(&project.streams, &node).map_err(|e| invalid(format!("{PROJECT_FILE}: {e}")))?,
    );
    // docs/spec/derived-tags.md: the inputs exist and no virtual device is a device of the project; the graph (cycles,
    // depth) is checked with the project's own validation below
    warnings.extend(
        super::derived::check_derived(&project.derived, &project.channels)
            .map_err(|e| invalid(format!("{PROJECT_FILE}: {e}")))?,
    );
    let mut channels: Vec<Channel> = Vec::new();
    for ch in &project.channels {
        let mut devices: Vec<Device> = Vec::new();
        for device in &ch.devices {
            let mut new = device.clone();
            if driver_info(&new.driver).is_some_and(|d| d.serial().is_some()) {
                let transport = new.params.get("transport").and_then(Json::as_str).filter(|t| !t.is_empty());
                if transport.unwrap_or("tcp").trim().to_lowercase() == "unmapped" {
                    if new.enabled {
                        let com = new.params.get("com_port").and_then(Json::as_str).filter(|c| !c.is_empty());
                        warnings.push(format!(
                            "{}: {} is not mapped to a transport (transport: unmapped); device skipped. Set params.transport, host and port in {PROJECT_FILE}",
                            new.id,
                            com.unwrap_or("its serial port")
                        ));
                    }
                    new.enabled = false;
                }
            }
            if new.publish.topic.is_none() {
                new.publish.topic = Some(default_topic(&new, &node.mqtt.topic_prefix));
            }
            devices.push(new);
        }
        channels.push(Channel { devices, ..ch.settings() });
    }
    let all: Vec<&Device> = channels.iter().flat_map(|c| c.devices.iter()).collect();
    let unmapped: Vec<String> =
        all.iter().filter(|d| d.publish.sub_device_id.is_none()).map(|d| d.id.clone()).collect();
    if !unmapped.is_empty() {
        warnings.push(format!(
            "{} device(s) without SubDeviceId (publish.sub_device_id unset in {PROJECT_FILE}): {}",
            unmapped.len(),
            ids_text(&unmapped)
        ));
    }
    warnings.extend(duplicate_warnings(&all));
    warnings.extend(super::streams::duplicate_topics(&project.streams, &node, &channels));
    run_load_checks(&channels, &mut warnings)?;
    warnings.extend(sparkplug_checks(&node, &channels).map_err(invalid)?);
    super::logger::check_log_groups(&project.log_groups, &node.logger)
        .map_err(|e| invalid(format!("{PROJECT_FILE}: {e}")))?;
    // docs/spec/alarms.md section 1: an alarm whose tag is gone or does not fit stays listed; it never stops the load
    let mut named = channels.clone();
    named.extend(super::derived::virtual_channels(&project.derived));
    let lost: Vec<String> = project
        .alarms
        .iter()
        .filter_map(|a| super::alarms::tag_problem(a, &named).map(|p| format!("alarm {}: {p}", a.id)))
        .collect();
    if !lost.is_empty() {
        let mut shown = lost.iter().take(LIST_LIMIT).cloned().collect::<Vec<_>>().join("; ");
        if lost.len() > LIST_LIMIT {
            shown.push_str(&format!("; ... (+{} more)", lost.len() - LIST_LIMIT));
        }
        warnings.push(shown);
    }
    warnings.extend(super::scan_mode::warnings(&channels, &project.alarms));
    let validated = ProjectV2 { channels, ..project.clone() };
    validated.validate().map_err(invalid)?;
    Ok(LoadedConfig {
        poller: node,
        channels: validated.channels,
        excluded: validated.excluded,
        warnings,
        project_name: project.name.clone(),
        project_title: project.title.clone(),
        derived: project.derived.clone(),
        alarms: project.alarms.clone(),
        log_groups: project.log_groups.clone(),
        streams: project.streams.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::super::config_revision;
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("opentag-loader-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn project(channels: Json) -> Json {
        json!({"version": 2, "revision": 1, "channels": channels})
    }

    fn channels() -> Json {
        json!([{"name": "Site 001", "devices": [
            {"id": "Site 001/8 PUMP", "channel": "Site 001", "name": "8 PUMP", "driver": "modbus_tcp",
             "host": "192.0.2.1", "port": 502, "publish": {"sub_device_id": "SUB_8"},
             "tags": [{"name": "FLOW_1", "address": "400045", "dtype": "float32"},
                      {"name": "LEVEL_1", "address": "400047", "dtype": "float32"}]},
            {"id": "Site 001/9 PUMP", "channel": "Site 001", "name": "9 PUMP", "driver": "modbus_tcp",
             "host": "192.0.2.2", "port": 502, "publish": {"env": "test", "topic": "x/y", "sub_device_id": "SUB_9"},
             "tags": [{"name": "FLOW_1", "address": "400045", "dtype": "float32"}]}
        ]}])
    }

    fn write(d: &Path, name: &str, text: &str) {
        std::fs::write(d.join(name), text).unwrap();
    }

    /// Somebody saves two projects in turn without a pause: whichever is loaded, it goes by the revision of its own.
    fn loaded_while_it_is_saved(d: &Path, save: impl Fn(&str) + Sync) {
        let right = ["one", "other"].map(|name| {
            save(name);
            (config_revision(d), Some(name.to_string()))
        });
        let loaded = std::thread::scope(|threads| {
            let saving = threads.spawn(|| (0..500).for_each(|n| save(["one", "other"][n % 2])));
            let mut loaded = Vec::new();
            loop {
                let last = saving.is_finished();
                loaded.extend(load_revision(d).ok().map(|(revision, l)| (revision, l.project_name)));
                if last {
                    break loaded;
                }
            }
        });
        let wrong = loaded.iter().filter(|one| !right.contains(one)).count();
        assert!(!loaded.is_empty() && wrong == 0, "{wrong} wrong of {}", loaded.len());
    }

    fn project_of_name(name: &str) -> Json {
        json!({"version": 2, "name": name, "channels": channels()})
    }

    #[test]
    fn a_file_that_is_saved_while_it_is_loaded_never_goes_by_the_revision_of_another_one() {
        let d = dir("revision-of-its-own");
        loaded_while_it_is_saved(&d, |name| {
            write(&d, "next.json", &project_of_name(name).to_string());
            // Windows does not replace a file that is open: then it stays as it is
            drop(std::fs::rename(d.join("next.json"), d.join(PROJECT_FILE)));
        });
    }

    #[test]
    fn a_version_that_is_saved_while_another_is_loaded_never_goes_by_its_revision() {
        let d = dir("version-of-its-own");
        let note = store::Note { actor: &store::system("test"), action: "a", target: "t" };
        loaded_while_it_is_saved(&d, |name| {
            // one that cannot be saved because the other thread reads is tried again, like any program that waits
            let new = || vec![store::Document::Project(project_of_name(name))];
            while store::save(&d, new(), None, &note).is_err() {}
        });
    }

    #[test]
    fn unknown_driver_is_a_config_error_with_pydantic_shape() {
        let d = dir("unknown-driver");
        let mut c = channels();
        c[0]["devices"][0]["driver"] = json!("profibus");
        write(&d, PROJECT_FILE, &project(c).to_string());
        let e = load_config(&d).unwrap_err().to_string();
        assert!(e.contains("Site 001/8 PUMP: driver: Input should be 'modbus_tcp', 'ab_logix'"), "{e}");
        let last = super::super::drivers::DRIVERS.last().unwrap().name;
        assert!(e.contains(&format!(" or '{last}' (got 'profibus')")), "{e}");
    }

    #[test]
    fn known_but_unimplemented_driver_still_loads() {
        let d = dir("known-driver");
        let mut c = channels();
        c[0]["devices"][0]["driver"] = json!("s7");
        write(&d, PROJECT_FILE, &project(c).to_string());
        assert!(load_config(&d).is_ok());
    }

    #[test]
    fn underscore_names_and_reserved_words_are_errors() {
        let d = dir("underscore");
        for (channels, expect) in [
            (json!([{"name": "_Spare", "devices": []}]), "channel name '_Spare' starts with '_'"),
            (json!([{"name": "_SYSTEM", "devices": []}]), "channel name '_SYSTEM' is the reserved word '_System'"),
            (
                json!([{"name": "S", "devices": [{"id": "S/_statistics", "channel": "S", "name": "_statistics",
                    "driver": "modbus_tcp", "host": "192.0.2.1", "port": 502, "tags": []}]}]),
                "device name '_statistics' is the reserved word '_Statistics'",
            ),
        ] {
            write(&d, PROJECT_FILE, &project(channels).to_string());
            let e = load_config(&d).unwrap_err().to_string();
            assert!(e.contains(expect), "{e}");
        }
    }

    #[test]
    fn a_directory_without_a_project_says_what_to_do() {
        let d = dir("missing");
        let e = load_config(&d).unwrap_err();
        assert!(matches!(e, ConfigError::NotFound(_)));
        assert!(e.to_string().contains("opentag-engine init --config"), "{e}");
        // the old layout is named and refused with one message
        write(&d, "devices.json", "{}");
        write(&d, "poller.yaml", "instance: t\n");
        let e = load_config(&d).unwrap_err().to_string();
        assert!(e.contains("old (pre-release) configuration layout (poller.yaml, devices.json)"), "{e}");
        assert!(e.contains("import-kep") && e.contains("left untouched") && !e.contains("migrate"), "{e}");
        assert!(e.contains("init --config"), "{e}");
        // and a project next to old files loads, saying the old ones are not read
        write(&d, PROJECT_FILE, &project(channels()).to_string());
        let cfg = load_config(&d).unwrap();
        assert!(cfg.warnings.iter().any(|w| w.starts_with("devices.json is not read")), "{:?}", cfg.warnings);
    }

    #[test]
    fn the_node_file_is_checked() {
        let d = dir("node");
        write(&d, PROJECT_FILE, &project(channels()).to_string());
        let cfg = load_config(&d).unwrap();
        assert_eq!(cfg.poller, PollerConfig::default());
        assert!(cfg.warnings.is_empty(), "{:?}", cfg.warnings);
        write(&d, NODE_FILE, "# only a comment\n");
        assert!(load_config(&d).is_ok());
        write(&d, NODE_FILE, "- a\n- b\n");
        let err = load_config(&d).unwrap_err().to_string();
        assert!(err.contains("top level must be a mapping, got list"), "{err}");
        write(&d, NODE_FILE, "mqtt: {hots: x}\n");
        assert!(matches!(load_config(&d), Err(ConfigError::Invalid(_))));
        write(&d, NODE_FILE, "");
        write(&d, PROJECT_FILE, "{not json");
        assert!(load_config(&d).unwrap_err().to_string().contains("invalid JSON"));
    }

    #[test]
    fn topic_prefix_applies_to_default_topics_only() {
        let d = dir("prefix");
        write(&d, PROJECT_FILE, &project(channels()).to_string());
        write(&d, NODE_FILE, "mqtt: {topic_prefix: Acme/plant-1}\n");
        let cfg = load_config(&d).unwrap();
        assert_eq!(cfg.channels[0].devices[0].publish.topic.as_deref(), Some("Acme/plant-1/site_001/8_pump/data"));
        assert_eq!(cfg.channels[0].devices[1].publish.topic.as_deref(), Some("x/y")); // explicit topic kept
        write(&d, NODE_FILE, "mqtt: {topic_prefix: acme//x}\n");
        let err = load_config(&d).unwrap_err().to_string();
        assert!(err.contains("topic_prefix 'acme//x' must not start or end with '/' or contain '//'"), "{err}");
    }

    #[test]
    fn ids_text_truncates_like_python() {
        let ids: Vec<String> = (0..7).map(|i| format!("D{i}")).collect();
        assert_eq!(ids_text(&ids), "D0, D1, D2, D3, D4, … (+2 more)");
    }
}
