//! Config loader: a line-by-line port of `src/opencap/config/loader.py`.
//!
//! Reads `poller.yaml` (optional), `devices.json` (required), `overrides.yaml` (optional)
//! and `devices_map.yaml` (optional) and applies them in the same order:
//!
//! 1. `devices.json`
//! 2. `overrides.yaml` device fields, `params` (dict merge) and per-tag fields
//! 3. publish settings, lowest priority first: devices.json `publish` ->
//!    `devices_map.yaml` `defaults` -> `overrides.yaml` `publish` -> the device's
//!    `devices_map.yaml` entry (`sub_device_id`, `topic`, `env`)
//! 4. `publish.topic` still unset -> `default_topic(device, poller.mqtt.topic_prefix)`
//!
//! Warnings have the same text as Python's (they are printed by `check`).

use std::fmt;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde_json::{Map, Value as Json};

use super::models::*;
use super::{default_topic, ids_text};
use crate::pyfmt::py_repr_str as r;

pub const POLLER_FILE: &str = "poller.yaml";
pub const DEVICES_FILE: &str = "devices.json";
pub const MAP_FILE: &str = "devices_map.yaml";
pub const OVERRIDES_FILE: &str = "overrides.yaml";
pub const PROJECT_FILE: &str = "project.json"; // project v2 (ADR-0013)
pub const NODE_FILE: &str = "node.yaml";

const SERIAL_DRIVERS: [&str; 2] = ["ab_df1", "modbus_rtu"];

/// A check the driver crates add to every load: it sees the channels as loaded (overrides applied) and
/// returns warnings, or an error text that makes the configuration invalid. Core cannot see the drivers, so
/// `opencap-drivers` registers its checks at start-up (`register_load_checks`).
pub type LoadCheck = fn(&[Channel]) -> Result<Vec<String>, String>;

static LOAD_CHECKS: std::sync::Mutex<Vec<LoadCheck>> = std::sync::Mutex::new(Vec::new());

/// Add a driver check to every following load (a check already added is not added twice).
pub fn register_load_check(check: LoadCheck) {
    let mut checks = LOAD_CHECKS.lock().unwrap_or_else(|e| e.into_inner());
    if !checks.iter().any(|c| std::ptr::fn_addr_eq(*c, check)) {
        checks.push(check);
    }
}

fn run_load_checks(channels: &[Channel], warnings: &mut Vec<String>) -> Result<(), ConfigError> {
    let checks: Vec<LoadCheck> = LOAD_CHECKS.lock().unwrap_or_else(|e| e.into_inner()).clone();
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
    /// Project v2 `name` (system tag `_ProjectName`); `None` = the config directory's name.
    pub project_name: Option<String>,
    /// Project v2 `title` (system tag `_ProjectTitle`).
    pub project_title: String,
    /// Project v2 derived tags (docs/spec/derived-tags.md); empty for a v1 config.
    pub derived: Vec<super::derived::DerivedSpec>,
    /// Project v2 alarm definitions (docs/spec/alarms.md); empty for a v1 config.
    pub alarms: Vec<super::alarms::AlarmSpec>,
    /// Project v2 data logger groups (docs/spec/data-logger.md); empty for a v1 config.
    pub log_groups: Vec<super::logger::LogGroup>,
    /// Project v2 output streams (RFC 0006); empty for a v1 config.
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
    /// `devices.json` is missing (Python: FileNotFoundError).
    NotFound(String),
    /// Unreadable file, bad JSON/YAML, or a value the schema rejects (Python: ValueError /
    /// pydantic ValidationError).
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

/// Missing file -> `{}`; empty file -> `{}`; the top level must be a mapping.
pub fn read_yaml(path: &Path) -> Result<Map<String, Json>, ConfigError> {
    if !path.exists() {
        return Ok(Map::new());
    }
    let text = std::fs::read_to_string(path).map_err(|e| invalid(format!("{}: cannot read: {e}", path.display())))?;
    let has_content =
        text.lines().any(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#') && l.trim() != "---");
    if !has_content {
        return Ok(Map::new());
    }
    let data: Json =
        serde_yaml_ng::from_str(&text).map_err(|e| invalid(format!("{}: invalid YAML: {e}", path.display())))?;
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

/// Deserialize with the failing field's location in front, as pydantic reports it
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

/// pydantic's `loc` spelling: dotted, list indexes as plain numbers (`tags.1.dtype`).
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

/// YAML 1.1 spellings PyYAML reads as booleans; serde_yaml_ng (YAML 1.2) reads them as strings.
const YAML11_BOOLS: [&str; 10] = ["yes", "no", "on", "off", "y", "n", "true", "false", "t", "f"];

/// Turn serde's `invalid type: string "yes", expected a boolean` into an explicit message
/// (ADR-0002, D-032: same files as Python, so say what to change instead of a type error).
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

/// Cross-file rules of `sparkplug` (#51, Python `_sparkplug_checks`). Errors only while enabled.
fn sparkplug_checks(poller: &PollerConfig, channels: &[Channel]) -> Result<Vec<String>, String> {
    use crate::pyfmt::py_repr_str as r;
    let cfg = &poller.sparkplug;
    let ids: std::collections::HashSet<&str> =
        channels.iter().flat_map(|c| &c.devices).map(|d| d.id.as_str()).collect();
    let warnings = cfg
        .devices
        .keys()
        .filter(|dev| !ids.contains(dev.as_str()))
        .map(|dev| format!("{POLLER_FILE}: sparkplug.devices: unknown device id {}; entry ignored", r(dev)))
        .collect();
    if !cfg.enabled {
        return Ok(warnings);
    }
    let mut seen: std::collections::HashMap<String, &str> = std::collections::HashMap::new();
    for d in channels.iter().flat_map(|c| &c.devices).filter(|d| d.enabled) {
        let sp = cfg.device_id(d);
        if let Some(err) = crate::config::models::sparkplug_id_error(&format!("device id of {}", r(&d.id)), &sp) {
            return Err(format!("{POLLER_FILE}: {err}; map it in sparkplug.devices"));
        }
        if let Some(other) = seen.get(&sp) {
            return Err(format!(
                "{POLLER_FILE}: sparkplug: {} and {} both get the Sparkplug device id {}; map one in sparkplug.devices",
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

/// `poller.yaml` / `node.yaml`: parse and validate the node settings (missing file = defaults).
pub fn load_node(path: &Path) -> Result<PollerConfig, ConfigError> {
    let poller: PollerConfig = model(path, Json::Object(read_yaml(path)?))?;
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
    super::outbox_layout::validate_distinct(&poller).map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    super::streams::validate_connections(&poller.connections)
        .map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    Ok(poller)
}

/// True when `config_dir` holds a project v2 (`project.json`).
pub fn is_v2(config_dir: &Path) -> bool {
    config_dir.join(PROJECT_FILE).exists()
}

/// The files of the v1 layout, which this version no longer reads.
const LEGACY_FILES: [&str; 4] = ["poller.yaml", "devices.json", "devices_map.yaml", "overrides.yaml"];

/// Load the config directory: a project v2 (`project.json` + `node.yaml`). A directory with the files of the old
/// layout, or with no configuration at all, is refused with one message that says what to do.
pub fn load_config(config_dir: &Path) -> Result<LoadedConfig, ConfigError> {
    if is_v2(config_dir) {
        return load_v2(config_dir);
    }
    let dir = config_dir.display();
    let old: Vec<&str> = LEGACY_FILES.iter().copied().filter(|f| config_dir.join(f).exists()).collect();
    Err(ConfigError::NotFound(if old.is_empty() {
        format!(
            "{dir}: there is no configuration here ({PROJECT_FILE} is missing): `opencap-engine init --config {dir}` creates one"
        )
    } else {
        format!(
            "{dir}: this is an old (pre-release) configuration layout ({}), which this version does not read: opencap uses a \
             project ({PROJECT_FILE} + {NODE_FILE}). Start fresh with `opencap-engine init --config {dir}`, or import \
             your KEPServerEX export again with `opencap-engine import-kep <export> -c {dir}`. The old files are left \
             untouched",
            old.join(", ")
        )
    }))
}

// --- project v2 (ADR-0013, #186) --------------------------------------------------------

/// Parse and validate `project.json`.
pub fn load_project(path: &Path) -> Result<ProjectV2, ConfigError> {
    let raw = std::fs::read(path).map_err(|e| invalid(format!("{}: cannot read: {e}", path.display())))?;
    let raw = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&raw); // utf-8-sig
    let data: Json =
        serde_json::from_slice(raw).map_err(|e| invalid(format!("{}: invalid JSON: {e}", path.display())))?;
    if let Json::Object(o) = &data {
        let version = o.get("version");
        if version.and_then(Json::as_i64) != Some(2) || version.is_some_and(Json::is_boolean) {
            return Err(invalid(format!(
                "{}: version {}, a project v2 needs \"version\": 2",
                path.display(),
                version.map_or_else(|| "None".to_string(), crate::pyfmt::py_repr_json)
            )));
        }
    }
    let project: ProjectV2 = model(path, data)?;
    project.validate().map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    Ok(project)
}

/// Project v2: `project.json` as written plus `node.yaml`, then the finalize steps.
pub fn load_v2(config_dir: &Path) -> Result<LoadedConfig, ConfigError> {
    let mut warnings: Vec<String> = Vec::new();
    let node = load_node(&config_dir.join(NODE_FILE))?;
    for name in LEGACY_FILES {
        if config_dir.join(name).exists() {
            warnings.push(format!("{name} is not read: {PROJECT_FILE} and {NODE_FILE} are the configuration"));
        }
    }
    finalize_project(&load_project(&config_dir.join(PROJECT_FILE))?, node, warnings)
}

/// The load-time steps a project v2 shares with v1: unmapped serial devices disabled, default
/// topics, SubDeviceId and duplicate warnings. `project` is not changed. The serial endpoint
/// check (host, port and transport of each serial device) happens where the driver is built.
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
        // warnings in v1, errors in a project v2 (system-tags spec 3.2, PRJ-13)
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
    // RFC 0006: streams are validated against the node's connections and limits; no build runs them yet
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
            if SERIAL_DRIVERS.contains(&new.driver.as_str()) {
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
        channels.push(Channel { name: ch.name.clone(), enabled: ch.enabled, devices });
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
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("opencap-loader-{}-{}", name, std::process::id()));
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

    #[test]
    fn unknown_driver_is_a_config_error_with_pydantic_shape() {
        let d = dir("unknown-driver");
        let mut c = channels();
        c[0]["devices"][0]["driver"] = json!("profibus");
        write(&d, PROJECT_FILE, &project(c).to_string());
        let e = load_config(&d).unwrap_err().to_string();
        assert!(e.contains("Site 001/8 PUMP: driver: Input should be 'modbus_tcp', 'ab_logix'"), "{e}");
        assert!(e.contains("'iec104' or 'enip' (got 'profibus')"), "{e}");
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
        assert!(e.to_string().contains("opencap-engine init --config"), "{e}");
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
