//! KEPServerEX `project.json` importer.
//!
//! [`import_kep`] reads a raw KEPServerEX JSON export and maps every channel, device, tag and log group onto the
//! models in [`super::models`] and [`super::logger`]. It writes nothing. [`write_outputs_v2`] makes a new project of
//! the result, in a config directory that has none:
//!
//! - `config/project.json`         the project
//! - `config/node.yaml`            empty settings, written only when the file is missing
//! - `config/.import-base.json`    the import as it was written, the base of the next import's merge (D-412)
//! - `reports/same_address.csv`    tags that read the same address, for manual review
//! - `reports/import_summary.json` counts, what was left out and why, and every problem
//!
//! An import into a project that exists is a merge and is in [`super::import_project`].
//!
//! Nothing site-specific lives here: every value comes from the export. Credentials in the export (OPC UA
//! user and password) are never copied; OPC UA devices get the *names* of environment variables instead.
//! **No write grant is ever created** by an import (RFC 0002 §14.2): the models carry none and this module
//! has no way to build one.
//!
//! Mapping notes (docs/import/index.md; `tests/conformance/kep_import/` pins the result for the sample export):
//! - "Attempts Before Timeout" counts the first request, so `retries = attempts - 1`.
//! - Char, Byte, BCD, LBCD and Date become int8, uint8, bcd16, bcd32 and date where the device's driver reads the type
//!   ([`super::dtype_support`], D-470). Where it does not: Char -> int16, Byte -> uint16 (widened, reported); BCD, LBCD
//!   and Date keep their real dtype and are imported with `enabled: false` (reported), so nothing reads them as a
//!   different number.
//! - Same-address pairs are counted per (device, address) shared by n tags as n - 1 pairs.
//! - "Allen-Bradley DF1" devices become `ab_df1` with `transport: unmapped` (host = the COM port name):
//!   the engine skips them until `params.transport`, `host` and `port` in the project say how to reach the COM port.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value as Json};
use unicode_normalization::UnicodeNormalization;

use super::dtype_support::{kep_code_dtype, KepTypeNote};
use super::kep_arrays::array_type_name;
use super::kep_arrays::{element_code, split_array_address};
use super::kep_iec104::{self, Kep104};
use super::kep_medium;
use super::loader::{LEGACY_FILES, NODE_FILE, PROJECT_FILE};
use super::models::TagGroup;
use super::models::{
    reserved_word, Channel, DType, Device, DeviceDefaults, DevicesFile, ExcludedDevice, Scale, ScaleType, Tag,
    RESERVED_CHANNEL_NAMES, RESERVED_DEVICE_NAMES, RESERVED_TAG_GROUPS,
};
use super::reader::without_nulls;
use super::scan_mode::ScanMode;
use super::store::{self, Document, Note};
use super::timing::DEVICE_RANGES;
use crate::files::replace;
use crate::pyfmt::{py_repr_json, py_repr_str, py_str, py_truthy};
use crate::text::csv_field;
use crate::time::{Digits, Timestamp, Zone};

type Obj = Map<String, Json>;

// --- KEPServer keys ------------------------------------------------------------------

const K_NAME: &str = "common.ALLTYPES_NAME";
const K_DESC: &str = "common.ALLTYPES_DESCRIPTION";
const K_DRIVER: &str = "servermain.MULTIPLE_TYPES_DEVICE_DRIVER";
const K_MODEL: &str = "servermain.DEVICE_MODEL";
const K_ID: &str = "servermain.DEVICE_ID_STRING";
const K_COLLECT: &str = "servermain.DEVICE_DATA_COLLECTION";
const K_SCAN_MODE: &str = "servermain.DEVICE_SCAN_MODE";
const K_SCAN_RATE: &str = "servermain.DEVICE_SCAN_MODE_RATE_MS";
const K_TIMEOUT: &str = "servermain.DEVICE_REQUEST_TIMEOUT_MILLISECONDS";
const K_CONNECT_TIMEOUT: &str = "servermain.DEVICE_CONNECTION_TIMEOUT_SECONDS";
const K_VIRTUAL_NETWORK: &str = "servermain.CHANNEL_COMMUNICATIONS_SERIALIZATION_VIRTUAL_NETWORK";
const K_TRANSACTIONS: &str = "servermain.CHANNEL_COMMUNICATIONS_SERIALIZATION_TRANSACTIONS_PER_CYCLE";
const K_NETWORK_MODE: &str = "servermain.CHANNEL_COMMUNICATIONS_SERIALIZATION_NETWORK_MODE";
const K_REQUEST_DELAY: &str = "servermain.DEVICE_INTER_REQUEST_DELAY_MILLISECONDS";
const K_ATTEMPTS: &str = "servermain.DEVICE_RETRY_ATTEMPTS";
const K_DEMOTE_ON: &str = "servermain.DEVICE_AUTO_DEMOTION_ENABLE_ON_COMMUNICATIONS_FAILURES";
const K_DEMOTE_AFTER: &str = "servermain.DEVICE_AUTO_DEMOTION_DEMOTE_AFTER_SUCCESSIVE_TIMEOUTS";
const K_DEMOTE_MS: &str = "servermain.DEVICE_AUTO_DEMOTION_PERIOD_MS";
const K_TAG_ADDR: &str = "servermain.TAG_ADDRESS";
const K_TAG_TYPE: &str = "servermain.TAG_DATA_TYPE";
const K_TAG_SCAN: &str = "servermain.TAG_SCAN_RATE_MILLISECONDS";
/// What every device of an export has unless somebody changed it.
const KEP_CONNECT_TIMEOUT_S: i64 = 3;
const K_SCALE: &str = "servermain.TAG_SCALING_";

const KEP_MICRO800: &str = "Allen-Bradley Micro800 Ethernet";
const KEP_CLX: &str = "Allen-Bradley ControlLogix Ethernet";
const KEP_MODBUS: &str = "Modbus TCP/IP Ethernet";
const KEP_S7: &str = "Siemens TCP/IP Ethernet";
const KEP_MELSEC: &str = "Mitsubishi Ethernet";
const KEP_OPCUA: &str = "OPC UA Client";
const KEP_DF1: &str = "Allen-Bradley DF1";
const KEP_FINS: &str = "Omron FINS Ethernet";
// the DNP3 master over Ethernet under its current and older product names (PTC / Kepware driver help)
const KEP_DNP3: [&str; 4] =
    ["DNP Client Ethernet", "DNP3 Client Ethernet", "DNP Master Ethernet", "DNP3 Master Ethernet"];
const KEP_DNP3_SERIAL: [&str; 4] =
    ["DNP Client Serial", "DNP3 Client Serial", "DNP Master Serial", "DNP3 Master Serial"];
const KEP_BACNET: &str = "BACnet/IP";
const KEP_SNMP: &str = "SNMP";
// the Beckhoff TwinCAT driver of KEPServerEX (PTC / Kepware: "Beckhoff TwinCAT"); the other names are taken in case an
// export spells it out. Not verified against a real export.
const KEP_ADS: [&str; 3] = ["Beckhoff TwinCAT", "Beckhoff TwinCAT ADS", "Beckhoff TwinCAT Ethernet"];
// the IEC 60870-5-104 Client driver of KEPServerEX (PTC / Kepware); not verified against a real export.
const KEP_IEC104: [&str; 3] = ["IEC 60870-5-104 Client", "IEC 60870-5-104", "IEC 60870-5-104 Master"];
const KEP_SIMULATOR: &str = "Simulator";
const KEP_MQTT: &str = "MQTT Client";
const KEP_UCON: &str = "U-CON (user-configurable)";

const CLX_MODEL_LOGIX: i64 = 0; // ControlLogix 5500 (symbolic) -> ab_logix
const CLX_MODEL_PCCC: i64 = 23; // data-table addresses -> ab_pccc

// exclusion reasons: stable strings, `import_summary.json` and tests use them
const REASON_SIMULATOR: &str = "Simulator driver: no real device";
const REASON_MQTT: &str = "MQTT Client driver: not a PLC";
const REASON_UCON: &str = "U-CON user-configurable driver: not supported";
const REASON_DISABLED: &str = "data collection disabled in KEPServer";
const REASON_ADVANCED: &str = "KEPServerEX Advanced Tags are not imported yet: recreate each as a derived tag (docs/spec/derived-tags.md); this entry stays in the report";
const REASON_NO_HOST: &str = "no usable host in DEVICE_ID_STRING";
const REASON_DNP3_NO_HOST: &str =
    "no destination host found among the channel and device properties of the DNP3 driver";
const REASON_RESERVED_NAME: &str = "device name is reserved for system tags";

fn excluded_driver_reason(driver: &str) -> Option<&'static str> {
    match driver {
        KEP_SIMULATOR => Some(REASON_SIMULATOR),
        KEP_MQTT => Some(REASON_MQTT),
        KEP_UCON => Some(REASON_UCON),
        // the plug-in's property names are not mapped (no exported project to read them from): the entry is kept in the
        // report, with the reason, instead of the generic "unsupported driver"
        d if d.to_ascii_lowercase().contains("advanced tags") => Some(REASON_ADVANCED),
        _ => None,
    }
}

fn kep_type_name(code: i64) -> String {
    match code {
        -1 => "Default",
        0 => "String",
        1 => "Boolean",
        2 => "Char",
        3 => "Byte",
        4 => "Short",
        5 => "Word",
        6 => "Long",
        7 => "DWord",
        8 => "Float",
        9 => "Double",
        10 => "BCD",
        11 => "LBCD",
        12 => "Date",
        13 => "LLong",
        14 => "QWord",
        other => {
            return match element_code(other).and_then(array_type_name) {
                Some(name) => name.to_string(),
                None => other.to_string(),
            }
        }
    }
    .to_string()
}

/// The dtype for the reports, which are not about one driver: the exact dtype of the KEPServerEX type.
fn kep_dtype(code: i64) -> Option<DType> {
    kep_code_dtype(code, "simulator").map(|(d, _)| d)
}

fn opcua_security_policy(code: i64) -> Option<&'static str> {
    Some(match code {
        0 => "None",
        1 => "Basic128Rsa15",
        2 => "Basic256",
        3 => "Basic256Sha256",
        4 => "Aes128_Sha256_RsaOaep",
        5 => "Aes256_Sha256_RsaPss",
        _ => return None,
    })
}

fn opcua_message_mode(code: i64) -> Option<&'static str> {
    Some(match code {
        0 | 1 => "None",
        2 => "Sign",
        3 => "SignAndEncrypt",
        _ => return None,
    })
}

// --- result types ---------------------------------------------------------------------

/// One (device, address) read by two or more tags.
#[derive(Debug, Clone, PartialEq)]
pub struct SameAddressRow {
    pub channel: String,
    pub device: String,
    pub device_id: String,
    pub address: String,
    pub tags: Vec<String>,
    pub dtypes: Vec<String>,
    /// n_tags - 1
    pub n_pairs: usize,
    /// `alias` or `suspect`
    pub classification: String,
    pub reason: String,
    /// false = the device is excluded from opentag (e.g. a simulator)
    pub included: bool,
}

const CSV_FIELDS: [&str; 10] =
    ["channel", "device", "address", "tags", "dtypes", "n_tags", "n_pairs", "classification", "reason", "status"];

impl SameAddressRow {
    fn csv_row(&self) -> Vec<String> {
        vec![
            self.channel.clone(),
            self.device.clone(),
            self.address.clone(),
            self.tags.join(" | "),
            self.dtypes.join(" | "),
            self.tags.len().to_string(),
            self.n_pairs.to_string(),
            self.classification.clone(),
            self.reason.clone(),
            if self.included { "included" } else { "excluded" }.to_string(),
        ]
    }
}

#[derive(Debug, Clone)]
pub struct ImportResult {
    pub devices_file: DevicesFile,
    pub same_address: Vec<SameAddressRow>,
    pub summary: Json,
    pub problems: Vec<String>,
    /// The Data Logger's log groups as opentag's (disabled), D-572; `import_summary.json` has their report.
    pub log_groups: Vec<super::logger::LogGroup>,
}

impl ImportResult {
    /// The text the CLI prints.
    pub fn summary_text(&self) -> String {
        let s = &self.summary;
        let n = |v: &Json| v.as_i64().unwrap_or(0);
        let thousands = |v: i64| {
            let digits = v.abs().to_string();
            let mut out = String::new();
            for (i, c) in digits.chars().enumerate() {
                if i > 0 && (digits.len() - i) % 3 == 0 {
                    out.push(',');
                }
                out.push(c);
            }
            if v < 0 {
                format!("-{out}")
            } else {
                out
            }
        };
        let (src, inc, exc, sa) = (&s["source"], &s["included"], &s["excluded"], &s["same_address"]);
        let mut lines = vec![
            format!("KEPServer import of {}", src["file"].as_str().unwrap_or("")),
            format!(
                "  source    {} channels, {} devices, {} tags",
                thousands(n(&src["channels"])),
                thousands(n(&src["devices"])),
                thousands(n(&src["tags"]))
            ),
            format!(
                "  included  {} channels, {} devices, {} tags",
                thousands(n(&inc["channels"])),
                thousands(n(&inc["devices"])),
                thousands(n(&inc["tags"]))
            ),
        ];
        if let Some(by) = inc["by_driver"].as_object() {
            for (drv, c) in by {
                let mut extra = String::new();
                if drv == "ab_logix" && n(&inc["micro800"]["devices"]) > 0 {
                    extra = format!(
                        "  (Micro800: {} devices, {} tags)",
                        n(&inc["micro800"]["devices"]),
                        thousands(n(&inc["micro800"]["tags"]))
                    );
                }
                lines.push(format!(
                    "            {drv:<13} {:>4} devices {:>7} tags{extra}",
                    n(&c["devices"]),
                    thousands(n(&c["tags"]))
                ));
            }
        }
        lines.push(format!(
            "  excluded  {} devices, {} tags",
            thousands(n(&exc["devices"])),
            thousands(n(&exc["tags"]))
        ));
        if let Some(by) = exc["by_reason"].as_object() {
            for (reason, c) in by {
                lines.push(format!(
                    "            {reason:<46} {:>4} devices {:>7} tags",
                    n(&c["devices"]),
                    thousands(n(&c["tags"]))
                ));
            }
        }
        for name in exc["channels_without_devices"].as_array().into_iter().flatten() {
            lines.push(format!("            channel {} has no devices", py_repr_str(name.as_str().unwrap_or(""))));
        }
        lines.push(format!(
            "  same address: {} addresses, {} pairs ({} suspect, {} alias addresses; {} pairs in included devices)",
            thousands(n(&sa["groups"])),
            thousands(n(&sa["pairs"])),
            thousands(n(&sa["suspect_groups"])),
            thousands(n(&sa["alias_groups"])),
            thousands(n(&sa["pairs_included"]))
        ));
        if n(&s["tags_below_min_scan"]) > 0 {
            lines.push(format!(
                "  scan rate: {} tags ask for less than min_scan_ms ({} ms) and will be polled at {} ms",
                thousands(n(&s["tags_below_min_scan"])),
                n(&s["min_scan_ms"]),
                n(&s["min_scan_ms"])
            ));
        }
        if let Some(ni) = s["not_imported"].as_object() {
            let mut parts: Vec<String> = Vec::new();
            if let Some(a) = ni.get("aliases") {
                parts.push(format!("aliases: {}", n(&a["count"])));
            }
            if let Some(a) = ni.get("advanced_tags") {
                parts.push(format!(
                    "Advanced Tags ({} groups, {} opaque blobs)",
                    n(&a["groups"]),
                    n(&a["opaque_blobs"])
                ));
            }
            if let Some(a) = ni.get("custom_alarms") {
                parts.push(format!("Custom Alarms ({} areas, {} opaque blobs)", n(&a["areas"]), n(&a["opaque_blobs"])));
            }
            if let Some(a) = ni.get("data_logger") {
                // the log groups that were made are reported on their own line below
                if n(&s["log_groups"]["imported"]) == 0 {
                    parts.push(format!(
                        "Data Logger ({} log groups, {} log items)",
                        n(&a["log_groups"]),
                        n(&a["log_items"])
                    ));
                }
            }
            if !parts.is_empty() {
                lines.push(format!("  not imported: {} (docs/import)", parts.join(", ")));
            }
        }
        if s["log_groups"].is_object() {
            let l = &s["log_groups"];
            lines.push(format!(
                "  log groups: {} of {} imported, disabled ({} of {} log items mapped to a tag; destinations to define in node.yaml: {}); details in import_summary.json",
                n(&l["imported"]),
                n(&l["found"]),
                n(&l["items"]["mapped"]),
                n(&l["items"]["total"]),
                l["destinations_needed"]
                    .as_array()
                    .map(|d| d.iter().filter_map(|x| x["name"].as_str()).collect::<Vec<_>>().join(", "))
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| "none".into())
            ));
        }
        lines.push(format!(
            "  problems: {}{}",
            self.problems.len(),
            if self.problems.is_empty() { "" } else { " (all in import_summary.json)" }
        ));
        for p in self.problems.iter().take(10) {
            lines.push(format!("    - {p}"));
        }
        if self.problems.len() > 10 {
            lines.push(format!("    ... {} more", self.problems.len() - 10));
        }
        lines.join("\n")
    }
}

/// A device that is left out, with the reason that goes into the report.
struct Exclude(String);

fn excl(reason: impl Into<String>) -> Exclude {
    Exclude(reason.into())
}

// --- lenient reads of an export's values ----------------------------------------------

fn str_or_none(v: Option<&Json>) -> String {
    v.map_or_else(|| "None".to_string(), py_str)
}

/// A missing or null key gives the default; of the rest, zero and whatever is empty are false.
fn bool_of(o: &Obj, key: &str, default: bool) -> bool {
    match o.get(key) {
        None | Some(Json::Null) => default,
        Some(v) => py_truthy(v),
    }
}

/// Null and booleans give the default; numbers truncate; a numeric string parses.
fn int(v: Option<&Json>, default: Option<i64>) -> Option<i64> {
    match v {
        None | Some(Json::Null) | Some(Json::Bool(_)) => default,
        Some(Json::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64))
            .or(default),
        Some(Json::String(s)) => s.trim().parse::<i64>().ok().or(default),
        Some(_) => default,
    }
}

/// The default for a missing or null key.
fn get<'a>(o: &'a Obj, key: &str, default: &'a Json) -> &'a Json {
    match o.get(key) {
        None | Some(Json::Null) => default,
        Some(v) => v,
    }
}

fn float_of(v: &Json, default: f64) -> f64 {
    match v {
        Json::Number(n) => n.as_f64().unwrap_or(default),
        Json::Bool(b) => f64::from(u8::from(*b)),
        Json::String(s) => s.trim().parse::<f64>().unwrap_or(default),
        _ => default,
    }
}

fn ascii(s: &str) -> String {
    s.nfkd().filter(char::is_ascii).collect()
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("a valid pattern"))
}

/// `'Test_OPC1'` -> `'TEST_OPC1'`: upper case, non-alphanumerics -> `_`, repeats collapsed, ends trimmed.
pub fn env_slug(s: &str) -> String {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, "[^A-Z0-9]+").replace_all(&ascii(s).to_uppercase(), "_").trim_matches('_').to_string()
}

/// `SUB_<SITE>_PLC` for a one-device channel, else `SUB_<SITE>_<DEVICE>`.
pub fn stub_sub_device_id(channel: &str, device: &str, single_device: bool) -> String {
    let site = Some(env_slug(channel)).filter(|s| !s.is_empty()).unwrap_or_else(|| "SITE".into());
    let tail = if single_device {
        "PLC".to_string()
    } else {
        Some(env_slug(device)).filter(|s| !s.is_empty()).unwrap_or_else(|| "DEVICE".into())
    };
    format!("SUB_{site}_{tail}")
}

fn opcua_env_names(channel: &str) -> (String, String) {
    let slug = Some(env_slug(channel)).filter(|s| !s.is_empty()).unwrap_or_else(|| "CHANNEL".into());
    let base = format!("OPENTAG_OPCUA_{slug}");
    (format!("{base}_USER"), format!("{base}_PASSWORD"))
}

/// Split a DEVICE_ID_STRING into (host, rest): `<192.0.2.1>.0` -> (`192.0.2.1`, `.0`),
/// `192.0.2.1,1,0` -> (`192.0.2.1`, `,1,0`), `192.0.2.1.5` -> (`192.0.2.1`, `.5`).
pub fn parse_device_id(raw: &str) -> (String, String) {
    static BRACKETED: OnceLock<Regex> = OnceLock::new();
    static IP_UNIT: OnceLock<Regex> = OnceLock::new();
    let s = raw.trim();
    if let Some(m) = re(&BRACKETED, r"^<([^>]*)>(.*)$").captures(s) {
        return (m[1].trim().to_string(), m[2].trim().to_string());
    }
    let (host, rest) = match s.split_once(',') {
        Some((h, r)) => (h.trim(), format!(",{}", r.trim())),
        None => (s.trim(), String::new()),
    };
    if let Some(m) = re(&IP_UNIT, r"^(\d{1,3}(?:\.\d{1,3}){3})\.(\d+)$").captures(host) {
        return (m[1].to_string(), format!(".{}{rest}", &m[2]));
    }
    (host.to_string(), rest)
}

/// `',1,0'` -> (`"1,0"`, slot 0).
fn cip_path(rest: &str) -> (Option<String>, Option<i64>) {
    let rest = rest.trim();
    let Some(body) = rest.strip_prefix(',') else { return (None, None) };
    let parts: Vec<&str> = body.split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
    let Some(last) = parts.last() else { return (None, None) };
    let slot = last.chars().all(|c| c.is_ascii_digit()).then(|| last.parse::<i64>().ok()).flatten();
    (Some(parts.join(",")), slot)
}

/// `(full name, raw tag)` of the device's tags and nested tag groups (`<group>.<tag>`).
fn iter_tags<'a>(container: &'a Obj, prefix: &str, out: &mut Vec<(String, &'a Obj)>) {
    for tag in container.get("tags").and_then(Json::as_array).into_iter().flatten() {
        if let Some(t) = tag.as_object() {
            out.push((format!("{prefix}{}", str_or_empty(t.get(K_NAME))), t));
        }
    }
    for group in container.get("tag_groups").and_then(Json::as_array).into_iter().flatten() {
        if let Some(g) = group.as_object() {
            iter_tags(g, &format!("{prefix}{}.", str_or_empty(g.get(K_NAME))), out);
        }
    }
}

fn tags_of(dev: &Obj) -> Vec<(String, &Obj)> {
    let mut out = Vec::new();
    iter_tags(dev, "", &mut out);
    out
}

fn str_or_empty(v: Option<&Json>) -> String {
    v.map_or_else(String::new, py_str)
}

fn default_data_type(dev: &Obj) -> Option<i64> {
    dev.iter()
        .find(|(k, v)| k.ends_with(".DEVICE_DEFAULT_DATA_TYPE") && !matches!(int(Some(v), Some(-1)), None | Some(-1)))
        .and_then(|(_, v)| int(Some(v), None))
}

/// dtype for the reports (also for devices that are not imported).
fn dtype_label(code: Option<&Json>) -> String {
    let num = int(code, None);
    if let Some(d) = num.and_then(element_code).and_then(kep_dtype) {
        return format!("{}[]", d.as_str());
    }
    match num.and_then(kep_dtype) {
        Some(d) => d.as_str().to_string(),
        None => format!("kep:{}", str_or_none(code)),
    }
}

// --- same-address classification -----------------------------------------------------

fn tokens(name: &str) -> Vec<String> {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"[A-Z]+|\d+").find_iter(&ascii(name).to_uppercase()).map(|m| m.as_str().to_string()).collect()
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())
}

/// The last alphabetic token: the signal kind in names like `PUMP_1_CURRENT_Y` (-> `Y`).
fn signal(tokens: &[String]) -> String {
    tokens.iter().rev().find(|t| !is_digits(t)).cloned().unwrap_or_default()
}

/// `SEWAGE_LAST_DAY` vs `SEWAGE_LAST_DAY_1`, `RAW_MAX` vs `RAW_MAX1`.
fn numbered_copy(a: &str, b: &str) -> bool {
    let (short, long) = if b.len() < a.len() { (b, a) } else { (a, b) };
    if !long.starts_with(short) || long.len() == short.len() {
        return false;
    }
    let tail = &long[short.len()..];
    let mut chars = tail.chars();
    let sep_digits = matches!(chars.next(), Some('_' | ' ')) && is_digits(chars.as_str());
    if sep_digits {
        return true;
    }
    is_digits(tail) && !short.chars().last().is_some_and(|c| c.is_ascii_digit())
}

/// Is a pair on one address an alias or a suspected addressing error? A guess from the names and types, for a person to
/// review: nothing is left out of the import because of it.
pub fn classify_pair(a: &str, b: &str, dtype_a: &str, dtype_b: &str) -> (&'static str, String) {
    if dtype_a != dtype_b {
        return ("suspect", format!("dtype differs ({dtype_a} vs {dtype_b})"));
    }
    let (ua, ub) = (ascii(a).to_uppercase().trim().to_string(), ascii(b).to_uppercase().trim().to_string());
    if ua == ub {
        return ("alias", "same name".into());
    }
    if numbered_copy(&ua, &ub) {
        return ("alias", "numbered copy".into());
    }
    let (ta, tb) = (tokens(&ua), tokens(&ub));
    if ta == tb {
        return ("alias", "same name, other punctuation".into());
    }
    let (sa, sb) = (signal(&ta), signal(&tb));
    if sa != sb {
        return ("suspect", format!("different signal ({sa} vs {sb})"));
    }
    let shape =
        |t: &[String]| t.iter().map(|x| if is_digits(x) { "#".to_string() } else { x.clone() }).collect::<Vec<_>>();
    if shape(&ta) == shape(&tb) {
        return ("suspect", "same name, different index".into());
    }
    ("alias", format!("same signal ({sa})"))
}

fn classify_group(names: &[String], dtypes: &[String]) -> (&'static str, String) {
    let mut reasons: Vec<String> = Vec::new();
    for i in 0..names.len() {
        for j in i + 1..names.len() {
            let (cls, reason) = classify_pair(&names[i], &names[j], &dtypes[i], &dtypes[j]);
            if cls == "suspect" {
                return ("suspect", format!("{} / {}: {reason}", names[i], names[j]));
            }
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
    }
    ("alias", reasons.join("; "))
}

// --- per-driver mapping ---------------------------------------------------------------

struct Mapped {
    driver: &'static str,
    host: String,
    port: i64,
    params: Obj,
    source: Obj,
    problems: Vec<String>,
}

fn host_and_rest(dev: &Obj, dev_id: &str, problems: &mut Vec<String>) -> Result<(String, String), Exclude> {
    static HOST_OK: OnceLock<Regex> = OnceLock::new();
    let Some(Json::String(raw)) = dev.get(K_ID) else { return Err(excl(REASON_NO_HOST)) };
    let (host, rest) = parse_device_id(raw);
    if host.is_empty() || !re(&HOST_OK, r"^[A-Za-z0-9][A-Za-z0-9.\-:]*$").is_match(&host) {
        return Err(excl(REASON_NO_HOST));
    }
    if raw != raw.trim() {
        problems.push(format!(
            "{dev_id}: DEVICE_ID_STRING {} has surrounding whitespace; using host {}",
            py_repr_str(raw),
            py_repr_str(&host)
        ));
    }
    Ok((host, rest))
}

fn obj(pairs: Vec<(&str, Json)>) -> Obj {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn opt_int(v: Option<i64>) -> Json {
    v.map_or(Json::Null, Json::from)
}

fn ignored_rest(rest: &str, dev_id: &str, problems: &mut Vec<String>) {
    if !rest.is_empty() {
        problems.push(format!("{dev_id}: ignored {} after the host in DEVICE_ID_STRING", py_repr_str(rest)));
    }
}

fn map_modbus(ch: &Obj, dev: &Obj, dev_id: &str) -> Result<Mapped, Exclude> {
    static UNIT: OnceLock<Regex> = OnceLock::new();
    let mut problems = Vec::new();
    let (host, rest) = host_and_rest(dev, dev_id, &mut problems)?;
    let mut unit_id = 0;
    if !rest.is_empty() {
        match re(&UNIT, r"^\.(\d+)$").captures(&rest).and_then(|m| m[1].parse::<i64>().ok()) {
            Some(u) => unit_id = u,
            None => {
                problems.push(format!("{dev_id}: cannot read a Modbus unit id from {}; using 0", py_repr_str(&rest)))
            }
        }
    }
    let p = "modbus_ethernet.";
    let key = |s: &str| format!("{p}{s}");
    if int(dev.get(&key("DEVICE_ETHERNET_IP_PROTOCOL")), Some(1)) == Some(0) {
        problems.push(format!("{dev_id}: KEPServer uses Modbus over UDP; modbus_tcp imports it as TCP"));
    }
    let nonnormal_raw = ch.get("servermain.CHANNEL_NON_NORMALIZED_FLOATING_POINT_HANDLING");
    let nonnormal = match int(nonnormal_raw, Some(0)) {
        Some(0) => "zero",
        Some(1) => "unmodified",
        _ => {
            problems.push(format!(
                "{dev_id}: unknown non-normalized float handling {}; using 'zero'",
                nonnormal_raw.map_or_else(|| "None".to_string(), py_repr_json)
            ));
            "zero"
        }
    };
    let b = |s: &str, d: bool| Json::Bool(bool_of(dev, &key(s), d));
    let i = |s: &str, d: i64| Json::from(int(dev.get(&key(s)), Some(d)).unwrap_or(d));
    let params = obj(vec![
        ("unit_id", json!(unit_id)),
        ("zero_based", b("DEVICE_ZERO_BASED_ADDRESSING", true)),
        ("zero_based_bit", b("DEVICE_ZERO_BASED_BIT_ADDRESSING", true)),
        ("modicon_bit_order", b("DEVICE_MODICON_BIT_ORDER", false)),
        ("byte_order_big", b("DEVICE_MODBUS_BYTE_ORDER", true)),
        ("first_word_low", b("DEVICE_FIRST_WORD_LOW", true)),
        ("first_dword_low", b("DEVICE_FIRST_DWORD_LOW", true)),
        ("max_coils", i("DEVICE_OUTPUT_COILS", 64)),
        ("max_discrete", i("DEVICE_INPUT_COILS", 64)),
        ("max_input", i("DEVICE_INTERNAL_REGISTERS", 64)),
        ("max_holding", i("DEVICE_HOLDING_REGISTERS", 64)),
        ("max_gap", json!(4)),
        ("max_gap_bits", Json::Null), // driver default: max_gap * 16
        ("nonnormal_float", json!(nonnormal)),
        ("close_on_timeout", b("DEVICE_ETHERNET_CLOSE_TCP_SOCKET_ON_TIMEOUT", true)),
    ]);
    // the device-level port is the one KEPServer connects to (the channel-level one is not the PLC port)
    let port = int(dev.get(&key("DEVICE_ETHERNET_PORT_NUMBER")), Some(502)).unwrap_or(502);
    Ok(Mapped { driver: "modbus_tcp", host, port, params, source: Obj::new(), problems })
}

fn map_micro800(_ch: &Obj, dev: &Obj, dev_id: &str) -> Result<Mapped, Exclude> {
    let mut problems = Vec::new();
    let (host, rest) = host_and_rest(dev, dev_id, &mut problems)?;
    let (path, slot) = cip_path(&rest);
    let params = obj(vec![
        ("micro800", json!(true)),
        ("path", path.map_or(Json::Null, Json::from)),
        ("slot", opt_int(slot)),
        ("max_batch", json!(40)),
        ("connection_size", Json::Null),
    ]);
    let port = int(dev.get("allenbradley_micro800_ethernet.DEVICE_PORT_NUMBER"), Some(44818)).unwrap_or(44818);
    Ok(Mapped { driver: "ab_logix", host, port, params, source: Obj::new(), problems })
}

fn map_controllogix(_ch: &Obj, dev: &Obj, dev_id: &str) -> Result<Mapped, Exclude> {
    let model = int(dev.get(K_MODEL), None);
    if !matches!(model, Some(CLX_MODEL_LOGIX | CLX_MODEL_PCCC)) {
        return Err(excl(format!("unmapped ControlLogix model {}", str_or_none(dev.get(K_MODEL)))));
    }
    let mut problems = Vec::new();
    let (host, rest) = host_and_rest(dev, dev_id, &mut problems)?;
    let (path, slot) = cip_path(&rest);
    let p = "controllogix_ethernet.";
    let port = int(
        dev.get(&format!("{p}DEVICE_PORT_NUMBER")),
        int(dev.get(&format!("{p}DEVICE_CL_ENET_PORT_NUMBER")), Some(44818)),
    )
    .unwrap_or(44818);
    let path = path.map_or(Json::Null, Json::from);
    if model == Some(CLX_MODEL_LOGIX) {
        let params = obj(vec![
            ("micro800", json!(false)),
            ("path", path),
            ("slot", opt_int(slot)),
            ("max_batch", json!(40)),
            ("connection_size", opt_int(int(dev.get(&format!("{p}DEVICE_CONNECTION_SIZE_BYTES")), None))),
        ]);
        return Ok(Mapped { driver: "ab_logix", host, port, params, source: Obj::new(), problems });
    }
    let params = obj(vec![
        ("path", path),
        ("max_elements", json!(100)),
        ("max_gap", json!(4)),
        ("request_size", json!(int(dev.get(&format!("{p}DEVICE_REQUEST_SIZE")), Some(232)).unwrap_or(232))),
    ]);
    Ok(Mapped { driver: "ab_pccc", host, port, params, source: Obj::new(), problems })
}

fn map_s7(_ch: &Obj, dev: &Obj, dev_id: &str) -> Result<Mapped, Exclude> {
    let mut problems = Vec::new();
    let (host, rest) = host_and_rest(dev, dev_id, &mut problems)?;
    ignored_rest(&rest, dev_id, &mut problems);
    let p = "siemens_tcpip_ethernet.";
    let i = |s: &str, d: Option<i64>| opt_int(int(dev.get(&format!("{p}{s}")), d));
    let params = obj(vec![
        ("rack", i("DEVICE_S7_COMMUNICATIONS_CPU_RACK", Some(0))),
        ("slot", i("DEVICE_S7_COMMUNICATIONS_CPU_SLOT", Some(1))),
        ("max_pdu", i("DEVICE_S7_COMMUNICATIONS_MAX_PDU", Some(480))),
        ("link_type", i("DEVICE_S7_COMMUNICATIONS_300_400_1200_1500_LINK_TYPE", None)),
        // Kepware: 0 = Big Endian (S7 default), 1 = Little Endian
        ("byte_order_big", json!(int(dev.get(&format!("{p}DEVICE_ADDRESSING_BYTE_ORDER")), Some(0)) == Some(0))),
    ]);
    let port = int(dev.get(&format!("{p}DEVICE_COMMUNICATIONS_PORT_NUMBER")), Some(102)).unwrap_or(102);
    Ok(Mapped { driver: "s7", host, port, params, source: Obj::new(), problems })
}

fn map_melsec(_ch: &Obj, dev: &Obj, dev_id: &str) -> Result<Mapped, Exclude> {
    let mut problems = Vec::new();
    let (host, rest) = host_and_rest(dev, dev_id, &mut problems)?;
    ignored_rest(&rest, dev_id, &mut problems);
    let p = "mitsubishi_ethernet.";
    let params = obj(vec![
        ("plc_type", json!("Q")),
        // Kepware: 0 = UDP, 1 = TCP/IP
        (
            "protocol",
            json!(if int(dev.get(&format!("{p}DEVICE_IP_PROTOCOL")), Some(1)) == Some(0) { "udp" } else { "tcp" }),
        ),
        ("first_word_low", Json::Bool(bool_of(dev, &format!("{p}DEVICE_FIRST_WORD_LOW"), true))),
        ("frame", json!("3E")),
    ]);
    problems.push(format!(
        "{dev_id}: Mitsubishi plc_type set to 'Q' (KEPServer model {}, CPU {}); confirm before go-live",
        str_or_none(dev.get(K_MODEL)),
        str_or_none(dev.get(&format!("{p}DEVICE_CPU")))
    ));
    let port = int(dev.get(&format!("{p}DEVICE_PORT_NUMBER")), Some(5001)).unwrap_or(5001);
    Ok(Mapped { driver: "melsec_mc", host, port, params, source: Obj::new(), problems })
}

fn enum_name(
    table: fn(i64) -> Option<&'static str>,
    value: Option<&Json>,
    what: &str,
    dev_id: &str,
    problems: &mut Vec<String>,
    default: &str,
) -> String {
    match value {
        None | Some(Json::Null) => default.to_string(),
        Some(Json::String(s)) => s.clone(),
        Some(v) => match int(Some(v), None).and_then(table) {
            Some(name) => name.to_string(),
            None => {
                problems.push(format!(
                    "{dev_id}: unknown OPC UA {what} code {}; using {}",
                    py_repr_json(v),
                    py_repr_str(default)
                ));
                default.to_string()
            }
        },
    }
}

/// The parts of the OPC UA endpoint's URL.
struct UrlParts {
    scheme: String,
    hostname: String,
    port: Option<i64>,
    path: String,
    query: String,
    fragment: String,
}

fn urlsplit(url: &str) -> UrlParts {
    let (scheme, rest) = match url.split_once("://") {
        Some((s, r)) if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) => {
            (s.to_lowercase(), Some(r))
        }
        _ => (String::new(), None),
    };
    let Some(rest) = rest else {
        return UrlParts {
            scheme,
            hostname: String::new(),
            port: None,
            path: url.to_string(),
            query: String::new(),
            fragment: String::new(),
        };
    };
    let (rest, fragment) = rest.split_once('#').map_or((rest, ""), |(a, b)| (a, b));
    let (rest, query) = rest.split_once('?').map_or((rest, ""), |(a, b)| (a, b));
    let (netloc, path) = rest.find('/').map_or((rest, ""), |i| (&rest[..i], &rest[i..]));
    let hostport = netloc.rsplit_once('@').map_or(netloc, |(_, h)| h);
    let (host, port) = if let Some(stripped) = hostport.strip_prefix('[') {
        let (h, after) = stripped.split_once(']').unwrap_or((stripped, ""));
        (h, after.strip_prefix(':'))
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (hostport, None),
        }
    };
    UrlParts {
        scheme,
        hostname: host.to_lowercase(),
        port: port.and_then(|p| p.parse::<i64>().ok()).filter(|p| (0..=65535).contains(p)),
        path: path.to_string(),
        query: query.to_string(),
        fragment: fragment.to_string(),
    }
}

fn urlunsplit(scheme: &str, netloc: &str, path: &str, query: &str, fragment: &str) -> String {
    let mut url = path.to_string();
    if !netloc.is_empty() {
        if !url.is_empty() && !url.starts_with('/') {
            url.insert(0, '/');
        }
        url = format!("//{netloc}{url}");
    }
    if !scheme.is_empty() {
        url = format!("{scheme}:{url}");
    }
    if !query.is_empty() {
        url = format!("{url}?{query}");
    }
    if !fragment.is_empty() {
        url = format!("{url}#{fragment}");
    }
    url
}

fn map_opcua(ch: &Obj, dev: &Obj, dev_id: &str) -> Result<Mapped, Exclude> {
    let mut problems = Vec::new();
    let p = "opcuaclient.";
    let url =
        ch.get(&format!("{p}CHANNEL_UA_SERVER_ENDPOINT_URL")).filter(|v| py_truthy(v)).map_or_else(String::new, py_str);
    let parts = urlsplit(url.trim());
    if parts.hostname.is_empty() {
        return Err(excl("no OPC UA endpoint URL on the channel"));
    }
    let port = parts.port.filter(|p| *p != 0).unwrap_or(4840);
    let netloc = match parts.port.filter(|p| *p != 0) {
        Some(pt) => format!("{}:{pt}", parts.hostname),
        None => parts.hostname.clone(),
    };
    let scheme = if parts.scheme.is_empty() { "opc.tcp" } else { &parts.scheme };
    let endpoint = urlunsplit(scheme, &netloc, &parts.path, &parts.query, &parts.fragment);
    let (user_env, pass_env) = opcua_env_names(&str_or_empty(ch.get(K_NAME)));
    let has_user = ch.get(&format!("{p}CHANNEL_AUTHENTICATION_USERNAME")).is_some_and(py_truthy);
    let has_pass = ch.get(&format!("{p}CHANNEL_AUTHENTICATION_PASSWORD")).is_some_and(py_truthy);
    let policy = enum_name(
        opcua_security_policy,
        ch.get(&format!("{p}CHANNEL_UA_SERVER_SECURITY_POLICY")),
        "security policy",
        dev_id,
        &mut problems,
        "None",
    );
    let mode = enum_name(
        opcua_message_mode,
        ch.get(&format!("{p}CHANNEL_UA_SERVER_MESSAGE_MODE")),
        "message mode",
        dev_id,
        &mut problems,
        "None",
    );
    let params = obj(vec![
        ("endpoint", json!(endpoint)),
        ("security_policy", json!(policy)),
        ("message_mode", json!(mode)),
        ("username_env", if has_user { json!(user_env) } else { Json::Null }),
        ("password_env", if has_pass { json!(pass_env) } else { Json::Null }),
        (
            "publishing_interval_ms",
            opt_int(int(dev.get(&format!("{p}DEVICE_SUBSCRIPTION_PUBLISHING_INTERVAL_MILLISECONDS")), None)),
        ),
        (
            "sampling_interval_ms",
            opt_int(int(dev.get(&format!("{p}DEVICE_MONITORED_ITEMS_SAMPLE_INTERVAL_MILLISECONDS")), None)),
        ),
    ]);
    if has_user || has_pass {
        let names: Vec<&str> = [(&user_env, has_user), (&pass_env, has_pass)]
            .into_iter()
            .filter(|(_, on)| *on)
            .map(|(n, _)| n.as_str())
            .collect();
        problems.push(format!(
            "{dev_id}: OPC UA credentials were not copied; set {} in the environment",
            names.join(" and ")
        ));
    }
    if has_pass && policy == "None" {
        problems.push(format!(
            "{dev_id}: KEPServer sends this channel's password over security policy None; opentag refuses to until you pick a secure policy or set params.allow_insecure_password: true"
        ));
    }
    let source = obj(vec![
        (
            "kep_security_policy",
            ch.get(&format!("{p}CHANNEL_UA_SERVER_SECURITY_POLICY")).cloned().unwrap_or(Json::Null),
        ),
        ("kep_message_mode", ch.get(&format!("{p}CHANNEL_UA_SERVER_MESSAGE_MODE")).cloned().unwrap_or(Json::Null)),
    ]);
    Ok(Mapped { driver: "opcua_client", host: parts.hostname, port, params, source, problems })
}

// --- DF1 (serial) ------------------------------------------------------------------------

const K_SERIAL: &str = "servermain.CHANNEL_SERIAL_COMMUNICATIONS_";
const SERIAL_SETTINGS: [&str; 6] = ["COM_ID", "BAUD_RATE", "DATA_BITS", "PARITY", "STOP_BITS", "FLOW_CONTROL"];

fn parity_code(code: i64) -> Option<&'static str> {
    // Kepware writes parity as the ASCII code of N/E/O/M/S (unverified on a real export; names accepted too)
    Some(match code {
        78 => "N",
        69 => "E",
        79 => "O",
        77 => "M",
        83 => "S",
        _ => return None,
    })
}

fn parity_name(name: &str) -> Option<&'static str> {
    Some(match name {
        "N" | "NONE" => "N",
        "E" | "EVEN" => "E",
        "O" | "ODD" => "O",
        "M" | "MARK" => "M",
        "S" | "SPACE" => "S",
        _ => return None,
    })
}

/// The channel serial setting: the servermain key, else any key ending in `SERIAL_COMMUNICATIONS_<name>`.
fn serial_setting<'a>(ch: &'a Obj, name: &str) -> Option<&'a Json> {
    let exact = format!("{K_SERIAL}{name}");
    if let Some(v) = ch.get(&exact) {
        return Some(v);
    }
    let suffix = format!("SERIAL_COMMUNICATIONS_{name}");
    let mut keys: Vec<&String> = ch.keys().collect();
    keys.sort();
    keys.into_iter().find(|k| k.to_uppercase().ends_with(&suffix)).and_then(|k| ch.get(k))
}

fn df1_keys(ch: &Obj, dev: &Obj) -> BTreeMap<String, Json> {
    static R: OnceLock<Regex> = OnceLock::new();
    let rx = re(&R, r"(?i)^(allen_?bradley_?df1|ab_?df1|df1)\.");
    let mut out = BTreeMap::new();
    for (k, v) in ch.iter().chain(dev.iter()) {
        if rx.is_match(k) {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

fn after_dot(key: &str) -> &str {
    key.split_once('.').map_or(key, |(_, r)| r)
}

fn df1_error_check(df1: &BTreeMap<String, Json>, dev_id: &str, problems: &mut Vec<String>) -> &'static str {
    static R: OnceLock<Regex> = OnceLock::new();
    let rx = re(&R, r"(?i)(ERROR_CHECK|CHECKSUM|_CRC$|_BCC$)");
    let Some((key, value)) = df1.iter().find(|(k, _)| rx.is_match(after_dot(k))) else {
        problems.push(format!(
            "{dev_id}: DF1 error checking not found in the export; using CRC (SLC/MicroLogix default); confirm against the PLC channel setting"
        ));
        return "crc";
    };
    match value {
        Json::String(s) => {
            let text = s.to_uppercase();
            if text.contains("CRC") {
                return "crc";
            }
            if text.contains("BCC") {
                return "bcc";
            }
        }
        Json::Bool(b) => {
            let name = key.to_uppercase();
            if name.ends_with("CRC") {
                return if *b { "crc" } else { "bcc" };
            }
            if name.ends_with("BCC") {
                return if *b { "bcc" } else { "crc" };
            }
        }
        Json::Number(n) if matches!(n.as_i64(), Some(0 | 1)) => {
            let check = if n.as_i64() == Some(1) { "crc" } else { "bcc" };
            problems.push(format!(
                "{dev_id}: DF1 error checking {key}={n} read as {} (0 = BCC, 1 = CRC, unverified); confirm against the PLC channel setting",
                check.to_uppercase()
            ));
            return check;
        }
        _ => {}
    }
    problems
        .push(format!("{dev_id}: DF1 error checking {key}={} not understood; using CRC; confirm", py_repr_json(value)));
    "crc"
}

fn kep_parity(raw: Option<&Json>, dev_id: &str, problems: &mut Vec<String>) -> &'static str {
    match raw {
        None | Some(Json::Null) => "N",
        Some(Json::Number(n)) if n.as_i64().and_then(parity_code).is_some() => {
            n.as_i64().and_then(parity_code).unwrap_or("N")
        }
        Some(Json::String(s)) if parity_name(&s.trim().to_uppercase()).is_some() => {
            parity_name(&s.trim().to_uppercase()).unwrap_or("N")
        }
        Some(v) => {
            problems.push(format!("{dev_id}: unknown serial parity code {}; using N (none); confirm", py_repr_json(v)));
            "N"
        }
    }
}

/// The serial line of a KEPServerEX channel whose driver has a COM port.
struct KepLine {
    com: Option<String>,
    baudrate: Option<i64>,
    bytesize: Option<i64>,
    parity: &'static str,
    stopbits: Option<i64>,
    raw: Obj,
    /// A modem, a terminal server or no medium (D-779); `None` is a COM port.
    link: Option<kep_medium::Link>,
}

fn kep_line(ch: &Obj, dev: &Obj, dev_id: &str, problems: &mut Vec<String>) -> KepLine {
    let mut raw = Obj::new();
    for name in SERIAL_SETTINGS {
        if let Some(v) = serial_setting(ch, name).filter(|v| !v.is_null()) {
            raw.insert(name.to_string(), v.clone());
        }
    }
    let link = kep_medium::link(ch, dev, dev_id, problems);
    let com_id = int(raw.get("COM_ID"), None).filter(|c| link.is_none() && *c > 0);
    let com = com_id.map(|c| format!("COM{c}"));
    if com.is_none() && link.is_none() {
        problems.push(format!("{dev_id}: no COM port in the KEPServer channel; set the device's transport by hand"));
    }
    let parity = kep_parity(raw.get("PARITY"), dev_id, problems);
    if !raw.contains_key("BAUD_RATE") && link.as_ref().is_none_or(|l| l.terminal.is_none()) {
        problems.push(format!(
            "{dev_id}: no serial baud rate in the export; using 19200 8N1 (only used for a local serial port)"
        ));
    }
    KepLine {
        com,
        baudrate: int(raw.get("BAUD_RATE"), Some(19200)),
        bytesize: int(raw.get("DATA_BITS"), Some(8)),
        parity,
        stopbits: int(raw.get("STOP_BITS"), Some(1)),
        raw,
        link,
    }
}

impl KepLine {
    fn params(&self) -> Obj {
        obj(vec![
            ("transport", json!(self.link.as_ref().map_or("unmapped", |l| l.transport))),
            ("com_port", self.com.clone().map_or(Json::Null, Json::from)),
            ("baudrate", opt_int(self.baudrate)),
            ("bytesize", opt_int(self.bytesize)),
            ("parity", json!(self.parity)),
            ("stopbits", opt_int(self.stopbits)),
        ])
    }

    fn source(&self) -> Obj {
        let mut source = obj(vec![("kep_serial", Json::Object(self.raw.clone()))]);
        if let Some(link) = &self.link {
            source.insert(kep_medium::SOURCE_KEY.into(), json!(link.medium));
        }
        source
    }

    /// A COM port needs a transport by hand. What a channel without one needs was said when its medium was read.
    fn say_what_is_missing(&self, protocol: &str, to_do: &str, dev_id: &str, problems: &mut Vec<String>) {
        if self.link.is_some() {
            return;
        }
        let port = self.com.as_deref().unwrap_or("its serial port");
        problems.push(format!(
            "{dev_id}: {protocol} on {port} is not mapped to a transport yet; the device is skipped until you {to_do} that reach {port} (docs/driver_params.md)"
        ));
    }

    /// Host and port: the terminal server, or the name of the COM port.
    fn endpoint(self) -> (String, i64) {
        self.link.and_then(|l| l.terminal).unwrap_or_else(|| (self.com.unwrap_or_default(), 0))
    }
}

fn map_df1(ch: &Obj, dev: &Obj, dev_id: &str) -> Result<Mapped, Exclude> {
    static LINK: OnceLock<Regex> = OnceLock::new();
    let mut problems = Vec::new();
    let raw_id = dev.get(K_ID).filter(|v| py_truthy(v)).map_or_else(String::new, py_str).trim().to_string();
    let station = raw_id.parse::<i64>().ok().filter(|s| is_digits(&raw_id) && (0..=254).contains(s));
    let Some(station) = station else {
        return Err(excl(format!(
            "no usable DF1 station id in DEVICE_ID_STRING ({}, expected 0-254)",
            py_repr_str(&raw_id)
        )));
    };
    if station >= 8 {
        problems.push(format!(
            "{dev_id}: DF1 station {} read as decimal (KEPServer DEVICE_ID_FORMAT={}; octal/hex coding not verified); confirm",
            py_repr_str(&raw_id),
            dev.get("servermain.DEVICE_ID_FORMAT").map_or_else(|| "None".to_string(), py_repr_json)
        ));
    }
    let line = kep_line(ch, dev, dev_id, &mut problems);
    let df1 = df1_keys(ch, dev);
    let protocol = re(&LINK, r"(?i)(DUPLEX|LINK_PROTOCOL|PROTOCOL_MODE|_PROTOCOL$)");
    for (key, value) in &df1 {
        if protocol.is_match(after_dot(key)) && py_str(value).to_uppercase().contains("HALF") {
            problems.push(format!(
                "{dev_id}: KEPServer uses DF1 half-duplex ({key}={}); ab_df1 speaks full duplex only: the device will not answer until the link is full duplex",
                py_repr_json(value)
            ));
        }
    }
    let mut params = obj(vec![
        ("station", json!(station)),
        ("src_station", json!(0)),
        ("error_check", json!(df1_error_check(&df1, dev_id, &mut problems))),
        ("max_elements", json!(100)),
        ("max_gap", json!(4)),
        ("request_size", json!(232)),
    ]);
    let mut source = line.source();
    if !df1.is_empty() {
        source.insert("kep_df1".into(), Json::Object(df1.into_iter().collect()));
    }
    params.extend(line.params());
    line.say_what_is_missing("DF1", "add it with the transport, host and port", dev_id, &mut problems);
    let (host, port) = line.endpoint();
    Ok(Mapped { driver: "ab_df1", host, port, params, source, problems })
}

/// A FINS device property by the end of its key (the driver prefix in project.json is not verified).
fn fins_prop<'a>(dev: &'a Obj, suffix: &str) -> Option<&'a Json> {
    dev.iter().find(|(k, _)| k.to_uppercase().ends_with(suffix)).map(|(_, v)| v)
}

fn map_fins(_ch: &Obj, dev: &Obj, dev_id: &str) -> Result<Mapped, Exclude> {
    let mut problems = Vec::new();
    let (host, rest) = host_and_rest(dev, dev_id, &mut problems)?;
    ignored_rest(&rest, dev_id, &mut problems);
    let mut params = obj(vec![("transport", json!("udp"))]); // KEPServerEX's FINS driver is UDP only
    let model_raw = dev.get(K_MODEL);
    let model = match model_raw {
        Some(Json::String(s)) => ["CS1", "CJ1", "CJ2"].into_iter().find(|m| s.to_uppercase().contains(m)),
        _ => None,
    };
    params.insert("model".into(), json!(model.unwrap_or("CJ1")));
    if model.is_none() {
        problems.push(format!(
            "{dev_id}: Omron model {} not recognised; set to CJ1, confirm (CS1, CJ1 or CJ2)",
            model_raw.map_or_else(|| "None".to_string(), py_repr_json)
        ));
    }
    for (key, suffix) in [
        ("dest_network", "DESTINATION_NETWORK"),
        ("dest_node", "DESTINATION_NODE"),
        ("dest_unit", "DESTINATION_UNIT"),
        ("src_network", "SOURCE_NETWORK"),
        ("src_node", "SOURCE_NODE"),
        ("request_size", "REQUEST_SIZE"),
    ] {
        if let Some(v) = int(fins_prop(dev, suffix), None) {
            params.insert(key.into(), json!(v));
        }
    }
    problems.push(format!(
        "{dev_id}: Omron FINS properties read by key suffix (not verified against a real export); check dest_node, src_node and request_size before go-live"
    ));
    let port = int(fins_prop(dev, "PORT_NUMBER"), Some(9600)).filter(|p| *p != 0).unwrap_or(9600);
    Ok(Mapped { driver: "omron_fins", host, port, params, source: Obj::new(), problems })
}

/// A DNP3 property by the end of its key, on the device first, then on its channel (the prefix of the driver's keys
/// in project.json is not verified).
fn dnp_prop<'a>(ch: &'a Obj, dev: &'a Obj, suffixes: &[&str]) -> Option<&'a Json> {
    [dev, ch].into_iter().find_map(|o| {
        suffixes.iter().find_map(|s| o.iter().find(|(k, _)| k.to_uppercase().ends_with(s)).map(|(_, v)| v))
    })
}

fn map_dnp3(ch: &Obj, dev: &Obj, dev_id: &str) -> Result<Mapped, Exclude> {
    let mut problems = Vec::new();
    let host = dnp_prop(ch, dev, &["DESTINATION_HOST", "DESTINATION_IP_ADDRESS", "_HOST_NAME"])
        .map(|v| py_str(v).trim().to_string())
        .filter(|h| !h.is_empty() && h != "255.255.255.255" && h != "None")
        .ok_or_else(|| excl(REASON_DNP3_NO_HOST))?;
    let port =
        int(dnp_prop(ch, dev, &["DESTINATION_PORT", "PORT_NUMBER"]), Some(20000)).filter(|p| *p != 0).unwrap_or(20000);
    let mut params = dnp3_params(ch, dev, dev_id, "host, port", &mut problems);
    if dnp_prop(ch, dev, &["_PROTOCOL"]).is_some_and(|v| py_str(v).to_uppercase().contains("UDP")) {
        params.insert("transport".into(), json!("udp"));
        problems.push(format!(
            "{dev_id}: DNP3 over UDP: when the outstation answers to a fixed port only, set it as params.local_port"
        ));
    }
    Ok(Mapped { driver: "dnp3", host, port, params, source: Obj::new(), problems })
}

/// The master on a serial line: like DF1 on a COM port it needs a transport before it can run (D-773), and behind a terminal
/// server it has one (D-779).
fn map_dnp3_serial(ch: &Obj, dev: &Obj, dev_id: &str) -> Result<Mapped, Exclude> {
    let mut problems = Vec::new();
    let line = kep_line(ch, dev, dev_id, &mut problems);
    let mut params = dnp3_params(ch, dev, dev_id, "the line settings", &mut problems);
    params.extend(line.params());
    let to_do = "set the transport (serial, tcp or udp) and the host";
    line.say_what_is_missing("DNP3", to_do, dev_id, &mut problems);
    let source = line.source();
    let (host, port) = line.endpoint();
    Ok(Mapped { driver: "dnp3", host, port, params, source, problems })
}

/// The link addresses and the poll interval, and what the operator has to know whatever the transport.
fn dnp3_params(ch: &Obj, dev: &Obj, dev_id: &str, check: &str, problems: &mut Vec<String>) -> Obj {
    let mut params = Obj::new();
    // KEPServerEX defaults: client (master) 3, server (outstation) 4, integrity poll every 3600 s
    for (key, suffixes, default) in [
        ("master_address", &["CLIENT_ADDRESS", "MASTER_ADDRESS"][..], 3),
        ("outstation_address", &["SERVER_ADDRESS", "SLAVE_ADDRESS", "OUTSTATION_ADDRESS"][..], 4),
        ("integrity_interval_s", &["INTEGRITY_POLL_INTERVAL", "INTEGRITY_POLL_INTERVAL_SECONDS"][..], 3600),
    ] {
        params.insert(key.into(), json!(int(dnp_prop(ch, dev, suffixes), Some(default))));
    }
    problems.push(format!(
        "{dev_id}: DNP3 properties read by key suffix (not verified against a real export); check {check}, master_address and outstation_address before go-live"
    ));
    problems.push(format!(
        "{dev_id}: DNP3: event poll rates come from the tag scan rates; unsolicited reporting is off (params.unsolicited); no time synchronisation and no controls"
    ));
    let addresses: Vec<String> = tags_of(dev)
        .into_iter()
        .filter_map(|(_, raw)| raw.get(K_TAG_ADDR).map(|a| py_str(a).to_ascii_lowercase()))
        .collect();
    let explicit = addresses.iter().filter(|a| a.ends_with(".explicit")).count();
    if explicit > 0 {
        problems.push(format!(
            "{dev_id}: {explicit} DNP3 tags use .Explicit: opentag reads them from class polls like .Value, so the points must be in the outstation's integrity poll"
        ));
    }
    let writes = addresses
        .iter()
        .filter(|a| a.starts_with("41.") || [".operate", ".do", ".so"].iter().any(|s| a.ends_with(s)))
        .count();
    if writes > 0 {
        problems.push(format!(
            "{dev_id}: {writes} DNP3 tags operate outputs (41.x, .Operate, .DO, .SO): opentag is read-only, they read bad_config"
        ));
    }
    params
}

/// A KEPServerEX BACnet/IP device is named by its device object instance and found with Who-Is, so the export has no
/// address: the device is mapped with `discover`. The BACnet properties' keys are not verified against a real export,
/// so what concerns the port and a BBMD is kept in `source` for the operator, not guessed into settings.
fn map_bacnet(ch: &Obj, dev: &Obj, dev_id: &str) -> Result<Mapped, Exclude> {
    let raw = dev.get(K_ID).map_or_else(String::new, py_str).trim().to_string();
    let number = |s: &str, range: std::ops::RangeInclusive<i64>| {
        s.parse::<i64>().ok().filter(|n| is_digits(s) && range.contains(n))
    };
    // "<network>.<instance>", as in "1.100" (PTC's BACnet/IP manual); the instance alone is read, too (D-777)
    let id = match raw.split_once('.') {
        Some((net, instance)) => number(net, 1..=65_534).map(Some).zip(number(instance, 0..=4_194_302)),
        None => number(&raw, 0..=4_194_302).map(|instance| (None, instance)),
    };
    let Some((network, instance)) = id else {
        return Err(excl(format!(
            "no usable BACnet device instance in DEVICE_ID_STRING ({}, expected <network>.<instance> with an instance of 0-4194302)",
            py_repr_str(&raw)
        )));
    };
    let mut problems = vec![format!(
        "{dev_id}: KEPServer finds BACnet device {instance} with Who-Is; mapped with discover=true and host 255.255.255.255: set the subnet's broadcast address, or the device's own address and discover=false"
    )];
    let mut params = obj(vec![("device_instance", json!(instance)), ("discover", json!(true))]);
    // the channel's own network (1 unless it says otherwise) is the local one: no router in between
    let local = int(ch.get("bacnet.CHANNEL_NETWORK_NUMBER"), Some(1)).unwrap_or(1);
    if let Some(network) = network.filter(|n| *n != local) {
        params.insert("network".into(), json!(network));
        problems.push(format!(
            "{dev_id}: the device is on BACnet network {network} and the channel on {local}: params.network is set, a router must pass Who-Is on"
        ));
    }
    let mut kept = Obj::new();
    for (key, value) in ch.iter().chain(dev.iter()) {
        let upper = key.to_uppercase();
        if ["BBMD", "FOREIGN", "TIME_TO_LIVE", "UDP_PORT", "PORT_NUMBER", "NETWORK_NUMBER"]
            .iter()
            .any(|k| upper.contains(k))
        {
            kept.insert(key.clone(), value.clone());
        }
    }
    let mut source = Obj::new();
    if !kept.is_empty() {
        problems.push(format!(
            "{dev_id}: BACnet network settings of the export are not converted (see the device's source.kep_bacnet): set port, params.bbmd and params.bbmd_ttl by hand"
        ));
        source.insert("kep_bacnet".into(), Json::Object(kept));
    }
    Ok(Mapped { driver: "bacnet_ip", host: "255.255.255.255".into(), port: 47808, params, source, problems })
}

/// A KEPServerEX SNMP device is addressed by its IP address like the other Ethernet drivers. Its SNMP properties' keys are
/// not verified against a real export, so what is read by key suffix is the version and the port, and nothing that is
/// a secret is carried over: the community string, the SNMPv3 user and the passwords of the export are left behind (D-360:
/// no secret in a project file) and the operator is told which `*_env` parameters to set.
fn map_snmp(_ch: &Obj, dev: &Obj, dev_id: &str) -> Result<Mapped, Exclude> {
    let mut problems = Vec::new();
    let (host, rest) = host_and_rest(dev, dev_id, &mut problems)?;
    ignored_rest(&rest, dev_id, &mut problems);
    let by_suffix = |suffix: &str| dev.iter().find(|(k, _)| k.to_uppercase().ends_with(suffix)).map(|(_, v)| v);
    let version = match by_suffix("SNMP_VERSION").or_else(|| by_suffix("_VERSION")).map(py_str) {
        Some(v) if v.contains('3') => Some("3"),
        Some(v) if v.contains("2") => Some("2c"),
        Some(v) if v.contains('1') => Some("1"),
        _ => None,
    };
    let mut params = Obj::new();
    params.insert("version".into(), json!(version.unwrap_or("2c")));
    if version.is_none() {
        problems.push(format!("{dev_id}: SNMP version not found in the export; set to 2c, confirm (1, 2c or 3)"));
    }
    let secret = |k: &String| {
        let u = k.to_uppercase();
        ["COMMUNITY", "PASSWORD", "PASSPHRASE", "USER", "AUTH", "PRIV", "SECRET"].iter().any(|w| u.contains(w))
    };
    if dev.keys().any(secret) {
        problems.push(format!(
            "{dev_id}: the community string, SNMPv3 user and passwords of the export are not imported (secrets stay out of the project): set params.community_env, or for version 3 params.username_env, auth_password_env and priv_password_env, to the names of environment variables that hold them"
        ));
    } else {
        problems.push(format!(
            "{dev_id}: SNMP properties read by key suffix (not verified against a real export); set params.community_env (or the version 3 *_env parameters): without it the community public is used"
        ));
    }
    let port = int(by_suffix("PORT_NUMBER"), Some(161)).filter(|p| (1..=65_535).contains(p)).unwrap_or(161);
    Ok(Mapped { driver: "snmp", host, port, params, source: Obj::new(), problems })
}

/// A KEPServerEX Beckhoff TwinCAT device is identified by the PLC's AMS NetId (`<192.168.1.10.1.1>`), by its IP address or by
/// a host name. The keys of its other properties are not verified against a real export and the PLC's route table decides
/// who may talk ADS, so only the identity is read: a NetId becomes `params.ams_net_id` with the first four numbers as the
/// host (the usual NetId of a PLC is its IP address and `.1.1`; the operator is told to confirm), an IPv4 address becomes the
/// host, and the AMS port stays at the default 851. ADS has no secret to leave behind.
fn map_ads(_ch: &Obj, dev: &Obj, dev_id: &str) -> Result<Mapped, Exclude> {
    static NET_ID: OnceLock<Regex> = OnceLock::new();
    let Some(Json::String(raw)) = dev.get(K_ID) else { return Err(excl(REASON_NO_HOST)) };
    let id = raw.trim().trim_start_matches('<').split(['>', ',']).next().unwrap_or("").trim().to_string();
    let mut problems = Vec::new();
    let mut params = Obj::new();
    let host = if re(&NET_ID, r"^(\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3})\.\d{1,3}\.\d{1,3}$").is_match(&id) {
        let host = id.rsplitn(3, '.').nth(2).unwrap_or_default().to_string();
        params.insert("ams_net_id".into(), json!(id));
        problems.push(format!(
            "{dev_id}: DEVICE_ID_STRING is the AMS NetId {id}; the host is set to {host} (its first four numbers): confirm the PLC's IP address, and add a route for this computer's NetId in the PLC (params.source_net_id names it)"
        ));
        host
    } else if !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') {
        if id.parse::<std::net::Ipv4Addr>().is_err() {
            problems.push(format!(
                "{dev_id}: the host {id} is a name: set params.ams_net_id (the PLC's AMS NetId), opentag can derive it only from an IPv4 address"
            ));
        }
        id
    } else {
        return Err(excl(REASON_NO_HOST));
    };
    problems.push(format!(
        "{dev_id}: Beckhoff TwinCAT properties are not read from the export (not verified against a real one): port 48898 and AMS port 851 are assumed, check params.ams_port (852 for a second runtime, 801 for TwinCAT 2); symbol names are kept as they are"
    ));
    Ok(Mapped { driver: "ads", host, port: 48898, params, source: Obj::new(), problems })
}

/// A KEPServerEX IEC 60870-5-104 Client device: the channel holds the endpoint (host, port), the device is one station
/// (sector), named by its common address. The property keys are those of public clients of the KEPServerEX Configuration API
/// (D-777); no real export was seen, so they are read by key suffix and the operator is told to check them. The tag
/// addresses are converted with the table of PTC's manual ([`super::kep_iec104`], in `map_tags`).
fn map_iec104(ch: &Obj, dev: &Obj, dev_id: &str) -> Result<Mapped, Exclude> {
    let mut problems = Vec::new();
    let id = dev.get(K_ID).map_or_else(String::new, py_str).trim().to_string();
    let host = dnp_prop(ch, dev, &["DESTINATION_HOST", "DESTINATION_IP_ADDRESS", "_HOST_NAME", "IP_ADDRESS"])
        .map(|v| py_str(v).trim().to_string())
        .filter(|h| !h.is_empty() && h != "None")
        .or_else(|| id.parse::<std::net::Ipv4Addr>().ok().map(|_| id.clone()))
        .ok_or_else(|| excl(REASON_NO_HOST))?;
    let port =
        int(dnp_prop(ch, dev, &["DESTINATION_PORT", "PORT_NUMBER"]), Some(2404)).filter(|p| *p != 0).unwrap_or(2404);
    let mut params = Obj::new();
    let ca = int(dnp_prop(ch, dev, &["COMMON_ADDRESS", "ASDU_ADDRESS", "SECTOR_ADDRESS"]), None)
        .or_else(|| if is_digits(&id) { id.parse().ok() } else { None })
        .filter(|c| (1..=65534).contains(c));
    match ca {
        Some(ca) => {
            params.insert("common_addresses".into(), json!([ca]));
        }
        None => problems.push(format!("{dev_id}: no common address found: set params.common_addresses (default 1)")),
    }
    iec104_link(ch, dev, dev_id, &mut params, &mut problems);
    iec104_interrogation(ch, dev, dev_id, &mut params, &mut problems);
    problems.push(format!(
        "{dev_id}: IEC 60870-5-104 properties are not verified against a real export: check host {host}, port {port} and the common address"
    ));
    Ok(Mapped { driver: "iec104", host, port, params, source: Obj::new(), problems })
}

/// The link settings of an IEC 104 channel: k, w, t0 to t3 and the originator address (D-777). A setting that is not in the
/// export stays at the driver's default. A pair the driver would refuse (w above k, t2 not below t1) is left at the
/// standard values and reported, so the import never makes a device that does not start.
fn iec104_link(ch: &Obj, dev: &Obj, dev_id: &str, params: &mut Obj, problems: &mut Vec<String>) {
    let mut read = |suffix: &str, range: std::ops::RangeInclusive<i64>| {
        let raw = dnp_prop(ch, dev, &[suffix])?;
        let value = int(Some(raw), None).filter(|v| range.contains(v));
        if value.is_none() {
            problems.push(format!(
                "{dev_id}: {suffix} {} is not one opentag takes; the standard value is used",
                py_repr_json(raw)
            ));
        }
        value
    };
    let (k, w) = (read("CHANNEL_K", 1..=32_767), read("CHANNEL_W", 1..=32_767));
    let (t1, t2) = (read("CHANNEL_T1_SEC", 1..=255), read("CHANNEL_T2_SEC", 1..=255));
    let t0 = read("CHANNEL_CONNECT_TIMEOUT", 1..=255);
    let t3 = read("CHANNEL_T3_SEC", 1..=172_800);
    let originator = read("CHANNEL_ORIGINATOR_ADDRESS", 0..=255);
    let mut set = |key: &str, value: Option<i64>| {
        if let Some(v) = value {
            params.insert(key.into(), json!(v));
        }
    };
    if w.unwrap_or(8) <= k.unwrap_or(12) {
        set("k", k);
        set("w", w);
    } else {
        problems.push(format!(
            "{dev_id}: W {} is above K {}: both are left at the standard values (k 12, w 8)",
            w.unwrap_or(8),
            k.unwrap_or(12)
        ));
    }
    if t2.unwrap_or(10) < t1.unwrap_or(15) {
        set("t1_s", t1);
        set("t2_s", t2);
    } else {
        problems.push(format!(
            "{dev_id}: T2 {} s is not below T1 {} s: both are left at the standard values (t1 15 s, t2 10 s)",
            t2.unwrap_or(10),
            t1.unwrap_or(15)
        ));
    }
    set("t0_s", t0);
    set("t3_s", t3);
    set("originator_address", originator);
    if int(dnp_prop(ch, dev, &["CHANNEL_COT_SIZE"]), None) == Some(1) {
        problems.push(format!(
            "{dev_id}: the channel uses a cause of transmission of one octet; opentag speaks IEC 60870-5-104 with two, so the station will not be understood"
        ));
    }
}

/// The interrogation periods of an IEC 104 device (minutes in KEPServerEX), and what opentag leaves out because it would send
/// something to the station that is more than a question: clock synchronisation and the test command (ADR-0017, D-777).
fn iec104_interrogation(ch: &Obj, dev: &Obj, dev_id: &str, params: &mut Obj, problems: &mut Vec<String>) {
    for (suffix, key, start, what) in [
        ("DEVICE_PERIODIC_GI_INTERVAL", "gi_interval_s", "DEVICE_GI_INITIALIZATION", "general"),
        ("DEVICE_PERIODIC_CI_INTERVAL", "counter_interval_s", "DEVICE_CI_INITIALIZATION", "counter"),
    ] {
        if let Some(raw) = dnp_prop(ch, dev, &[suffix]) {
            match int(Some(raw), None).filter(|m| (0..=43_200).contains(m)) {
                Some(minutes) => {
                    params.insert(key.into(), json!(minutes * 60));
                }
                None => problems.push(format!(
                    "{dev_id}: {suffix} {} is not 0 to 43200 minutes; {key} stays at its default",
                    py_repr_json(raw)
                )),
            }
        }
        if int(dnp_prop(ch, dev, &[start]), None) == Some(0) {
            problems.push(format!(
                "{dev_id}: KEPServer sends no {what} interrogation at the start; opentag always asks once after it connects{}",
                if what == "counter" { ", when a tag reads a counter" } else { "" }
            ));
        }
    }
    let mut left_out = Vec::new();
    if int(dnp_prop(ch, dev, &["DEVICE_TIME_SYNC_INITIALIZATION"]), Some(0)) != Some(0) {
        left_out.push("clock synchronisation (DEVICE_TIME_SYNC_INITIALIZATION)");
    }
    if dnp_prop(ch, dev, &["DEVICE_TEST_PROCEDURE"]).is_some_and(py_truthy) {
        left_out.push("the periodic test command (DEVICE_TEST_PROCEDURE)");
    }
    if !left_out.is_empty() {
        problems.push(format!(
            "{dev_id}: not imported, because opentag never sends it to a station: {}. A station that got its time from KEPServer needs another clock source",
            left_out.join(" and ")
        ));
    }
    problems.push(format!(
        "{dev_id}: the time zone of the station's time tags is not read from the export: set params.time_zone (UTC until then)"
    ));
}

type Mapper = fn(&Obj, &Obj, &str) -> Result<Mapped, Exclude>;

fn driver_mapper(kep_driver: &str) -> Option<Mapper> {
    Some(match kep_driver {
        KEP_MODBUS => map_modbus,
        KEP_MICRO800 => map_micro800,
        KEP_CLX => map_controllogix,
        KEP_S7 => map_s7,
        KEP_MELSEC => map_melsec,
        KEP_OPCUA => map_opcua,
        KEP_DF1 => map_df1,
        KEP_FINS => map_fins,
        d if KEP_DNP3.contains(&d) => map_dnp3,
        d if KEP_DNP3_SERIAL.contains(&d) => map_dnp3_serial,
        KEP_BACNET => map_bacnet,
        KEP_SNMP => map_snmp,
        d if KEP_ADS.contains(&d) => map_ads,
        d if KEP_IEC104.contains(&d) => map_iec104,
        _ => return None,
    })
}

// --- tags ---------------------------------------------------------------------------------

/// KEPServerEX's "Scaled Data Type" (D-780). Double, its default, is what a scale gives anyway.
fn scaled_dtype(code: Option<&Json>, dev_id: &str, name: &str, problems: &mut Vec<String>) -> Option<DType> {
    let code = int(code, None)?;
    match kep_dtype(code) {
        Some(DType::Float64) => None,
        Some(d) if d.is_number() => Some(d),
        _ => {
            let name = py_repr_str(name);
            let kind = kep_type_name(code);
            problems.push(format!("{dev_id}: tag {name}: scaled data type {kind} is not a number; Double is used"));
            None
        }
    }
}

fn map_scale(raw: &Obj, dev_id: &str, name: &str, problems: &mut Vec<String>) -> Option<Scale> {
    let key = |s: &str| format!("{K_SCALE}{s}");
    let kind = int(raw.get(&key("TYPE")), Some(0)).unwrap_or(0);
    if kind == 0 {
        return None;
    }
    if kind != 1 && kind != 2 {
        problems.push(format!("{dev_id}: tag {}: unknown scaling type {kind}; scaling ignored", py_repr_str(name)));
        return None;
    }
    let units = raw.get(&key("UNITS")).filter(|v| py_truthy(v)).map(py_str);
    let f = |s: &str, d: f64| float_of(get(raw, &key(s), &Json::from(d)), d);
    let b = |s: &str| bool_of(raw, &key(s), false);
    let scale = Scale {
        kind: if kind == 1 { ScaleType::Linear } else { ScaleType::Sqrt },
        raw_lo: f("RAW_LOW", 0.0),
        raw_hi: f("RAW_HIGH", 1000.0),
        eng_lo: f("SCALED_LOW", 0.0),
        eng_hi: f("SCALED_HIGH", 1000.0),
        clamp_lo: b("CLAMP_LOW"),
        clamp_hi: b("CLAMP_HIGH"),
        negate: b("NEGATE_VALUE"),
        units,
        dtype: scaled_dtype(raw.get(&key("SCALED_DATA_TYPE")), dev_id, name, problems),
    };
    if scale.raw_hi == scale.raw_lo {
        problems.push(format!(
            "{dev_id}: tag {}: scaling raw_hi == raw_lo; every read will be bad_decode",
            py_repr_str(name)
        ));
    }
    Some(scale)
}

/// What the KEPServerEX type and address of a tag make of it.
struct TagType {
    dtype: DType,
    enabled: bool,
    /// the address to keep (an array's dimensions are cut off) and the shape of an array tag
    address: String,
    array: Option<Vec<u32>>,
}

/// The type of a tag; `None` means the tag cannot be imported (the reason is in `problems`).
fn map_dtype(
    code_raw: Option<&Json>,
    dev: &Obj,
    driver: &str,
    dev_id: &str,
    name: &str,
    address: &str,
    problems: &mut Vec<String>,
) -> Option<TagType> {
    let mut code = int(code_raw, Some(-1)).unwrap_or(-1);
    if code == -1 {
        match default_data_type(dev) {
            Some(d) => code = d,
            None => {
                problems.push(format!(
                    "{dev_id}: tag {}: KEPServer 'Default' data type and no device default; tag skipped",
                    py_repr_str(name)
                ));
                return None;
            }
        }
    }
    // an array type (D-508): the element type is the scalar's, the size is in the address
    let element = element_code(code);
    let mut address = address.to_string();
    let mut array = None;
    if element.is_some() {
        match split_array_address(driver, &address) {
            Ok((base_address, dims)) => (address, array) = (base_address, Some(dims)),
            Err(why) => {
                problems.push(format!(
                    "{dev_id}: tag {}: KEPServer {} (code {code}) not imported as an array: {why}; tag skipped",
                    py_repr_str(name),
                    kep_type_name(code)
                ));
                return None;
            }
        }
    }
    let code = element.unwrap_or(code);
    let Some((dtype, note)) = kep_code_dtype(code, driver) else {
        problems.push(format!(
            "{dev_id}: tag {}: unsupported KEPServer data type {}; tag skipped",
            py_repr_str(name),
            code_raw.map_or_else(|| "None".to_string(), py_repr_json)
        ));
        return None;
    };
    let kep_name = match element {
        Some(_) => array_type_name(code).map_or_else(|| kep_type_name(code), str::to_string),
        None => kep_type_name(code),
    };
    match note {
        Some(KepTypeNote::Widened) => problems.push(format!(
            "{dev_id}: tag {}: KEPServer {kep_name} imported as {} (the {driver} driver reads no 8-bit dtype); verify",
            py_repr_str(name),
            dtype.as_str()
        )),
        Some(KepTypeNote::NotRead) => {
            problems.push(format!(
                "{dev_id}: tag {}: KEPServer {kep_name} ({}) is not read by the {driver} driver; imported disabled",
                py_repr_str(name),
                dtype.as_str()
            ));
            return Some(TagType { dtype, enabled: false, address, array });
        }
        None => {}
    }
    Some(TagType { dtype, enabled: true, address, array })
}

/// The first five names, for a line of the report that is about many tags.
fn first_names(names: &[String]) -> String {
    names.iter().take(5).map(|n| py_repr_str(n)).collect::<Vec<_>>().join(", ")
        + if names.len() > 5 { ", ..." } else { "" }
}

fn map_tags(dev: &Obj, driver: &str, dev_id: &str, per_tag_scan: bool, problems: &mut Vec<String>) -> Vec<Tag> {
    let mut tags = Vec::new();
    let mut array_names: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    // the IEC 104 addresses that have no counterpart here, by the reason
    let mut iec104_left: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, raw) in tags_of(dev) {
        let first = name.split('.').next().unwrap_or("");
        if let Some(group) = reserved_word(first, &RESERVED_TAG_GROUPS) {
            problems.push(format!(
                "{dev_id}: tag {} starts with the reserved word {} (system-tag folder); tag skipped, rename it in KEPServer or here",
                py_repr_str(&name),
                py_repr_str(group)
            ));
            continue;
        }
        if name.split('.').any(|seg| seg.starts_with('_')) {
            problems.push(format!(
                "{dev_id}: tag {} has a segment starting with '_'; kept, but such names are reserved for system tags and become errors in v2 files",
                py_repr_str(&name)
            ));
        }
        if seen.contains(&name) {
            problems.push(format!(
                "{dev_id}: duplicate tag name {} (address {}); kept the first",
                py_repr_str(&name),
                raw.get(K_TAG_ADDR).map_or_else(|| "None".to_string(), py_repr_json)
            ));
            continue;
        }
        let address = match raw.get(K_TAG_ADDR) {
            None | Some(Json::Null) => String::new(),
            Some(v) => py_str(v).trim().to_string(),
        };
        if address.is_empty() {
            problems.push(format!("{dev_id}: tag {} has no address; tag skipped", py_repr_str(&name)));
            continue;
        }
        let mut code = raw.get(K_TAG_TYPE).cloned();
        let (mut address, mut kept_off) = (address, false);
        if driver == "iec104" {
            let kep = kep_iec104::convert(&address);
            if let Some(default_type) = kep.default_type().filter(|_| int(code.as_ref(), Some(-1)) == Some(-1)) {
                code = Some(json!(default_type));
            }
            match kep {
                Kep104::Reads { address: ours, .. } => address = ours,
                other => {
                    kept_off = other.disabled();
                    iec104_left.entry(other.says()).or_default().push(name.clone());
                }
            }
        }
        let Some(TagType { dtype, enabled, address, array }) =
            map_dtype(code.as_ref(), dev, driver, dev_id, &name, &address, problems)
        else {
            continue;
        };
        let enabled = enabled && !kept_off;
        if array.is_some() {
            array_names.push(name.clone());
        }
        seen.insert(name.clone());
        let scan = if per_tag_scan { int(raw.get(K_TAG_SCAN), None) } else { None };
        let desc = raw.get(K_DESC).filter(|v| py_truthy(v)).map(py_str);
        let mut scale = map_scale(raw, dev_id, &name, problems);
        if let Some(s) = scale.as_mut().filter(|_| !dtype.is_number()) {
            s.dtype = None;
        }
        tags.push(Tag {
            name,
            address,
            dtype,
            scan_ms: scan.filter(|s| *s > 0),
            scale: scale.map(Box::new),
            enabled,
            description: desc,
            write: None,
            array,
        });
    }
    for (why, names) in &iec104_left {
        problems.push(format!("{dev_id}: {} tag(s) {why}: {}", names.len(), first_names(names)));
    }
    if !array_names.is_empty() {
        problems.push(format!(
            "{dev_id}: {} array tag{} imported with the element type and the shape of the address ({}): the array data \
             type codes 20 to 34 follow the KEPServerEX documentation and were not checked against a real export; verify \
             each element type",
            array_names.len(),
            if array_names.len() == 1 { "" } else { "s" },
            first_names(&array_names)
        ));
    }
    tags
}

/// `(path, raw group)` of the device's tag groups, a group before the groups in it (the export's order).
fn iter_groups<'a>(container: &'a Obj, prefix: &str, out: &mut Vec<(String, &'a Obj)>) {
    for group in container.get("tag_groups").and_then(Json::as_array).into_iter().flatten() {
        if let Some(g) = group.as_object() {
            let path = format!("{prefix}{}", str_or_empty(g.get(K_NAME)));
            out.push((path.clone(), g));
            iter_groups(g, &format!("{path}."), out);
        }
    }
}

/// The tag groups of the export as group objects (TAG-15, D-483): every group, also an empty one, with its
/// description. A group the project file would refuse is left out and said so; its tags are not affected.
fn map_groups(dev: &Obj, dev_id: &str, tags: &[Tag], problems: &mut Vec<String>) -> Vec<TagGroup> {
    let mut raw = Vec::new();
    iter_groups(dev, "", &mut raw);
    let names: HashSet<&str> = tags.iter().map(|t| t.name.as_str()).collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for (path, g) in raw {
        let first = path.split('.').next().unwrap_or("");
        let fault = if super::groups::path_fault(&path).is_some() {
            Some("a group in its path has no name".to_string())
        } else if let Some(word) = reserved_word(first, &RESERVED_TAG_GROUPS) {
            Some(format!("it starts with the reserved word {} (system-tag folder)", py_repr_str(word)))
        } else if path.split('.').any(|seg| seg.starts_with('_')) {
            Some("it has a segment starting with '_', and such names are reserved for system tags".to_string())
        } else if path.split('.').any(|seg| !super::models::name_faults(seg, "tag group segment", false).is_empty()) {
            Some("a name in its path has surrounding whitespace or a character a name cannot have".to_string())
        } else {
            std::iter::once(path.as_str())
                .chain(super::groups::ancestors(&path))
                .find(|p| names.contains(p))
                .map(|p| format!("{} is also the name of a tag", py_repr_str(p)))
        };
        if let Some(why) = fault {
            problems.push(format!(
                "{dev_id}: tag group {} is not kept as a group object: {why}; its description is not imported",
                py_repr_str(&path)
            ));
            continue;
        }
        if !seen.insert(path.clone()) {
            continue; // the same group twice: the first one's description stands
        }
        out.push(TagGroup { description: g.get(K_DESC).filter(|v| py_truthy(v)).map(py_str), ..TagGroup::new(&path) });
    }
    out
}

// --- import ---------------------------------------------------------------------------------

fn load_project(path: &Path) -> Result<Obj, String> {
    let raw = std::fs::read(path).map_err(|e| format!("{}: cannot read: {e}", path.display()))?;
    let raw = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&raw); // KEPServer writes a BOM
    let data: Json = serde_json::from_slice(raw).map_err(|e| format!("{}: invalid JSON: {e}", path.display()))?;
    let project = match &data {
        Json::Object(o) => o.get("project").unwrap_or(&data),
        _ => &Json::Null,
    };
    match project.as_object() {
        Some(p) if p.get("channels").is_some_and(Json::is_array) => Ok(p.clone()),
        _ => Err(format!("{}: not a KEPServer project export (no project.channels list)", path.display())),
    }
}

/// A KEPServerEX value brought into the range of the setting it becomes.
fn within_range(
    (key, range): &(&str, std::ops::RangeInclusive<i64>),
    value: i64,
    dev_id: &str,
    problems: &mut Vec<String>,
) -> i64 {
    let fits = value.clamp(*range.start(), *range.end());
    if fits != value {
        problems
            .push(format!("{dev_id}: KEPServer has {value} ms for {key}; imported as {fits}, the nearest it can be"));
    }
    fits
}

/// The group of a channel in a virtual network, and its requests per turn (D-768). Number 0 is no network. The mode of the
/// networks belongs to the node here, not to the project, and no export we have shows another one than 0.
fn serialization(ch: &Obj, name: &str, problems: &mut Vec<String>) -> (Option<String>, i64) {
    let Some(n) = int(ch.get(K_VIRTUAL_NETWORK), None).filter(|n| *n != 0) else { return (None, 1) };
    let group = format!("Network {n}");
    let turn = int(ch.get(K_TRANSACTIONS), None).unwrap_or(1).clamp(1, 99);
    let name = py_repr_str(name);
    problems.push(format!(
        "channel {name}: in virtual network {n}; serialization_group={} with {turn} request(s) a turn, confirm",
        py_repr_str(&group)
    ));
    if let Some(mode) = int(ch.get(K_NETWORK_MODE), None).filter(|m| *m != 0) {
        problems.push(format!(
            "channel {name}: virtual network mode {mode} is not known; look at serialization_mode in the node settings"
        ));
    }
    (Some(group), turn)
}

/// The connect timeout, when it is not the one KEPServerEX gives every device: a driver here may do more while it connects
/// (read the tag list, ask for every point), so a limit nobody chose is left out (D-766).
fn connect_timeout(dev: &Obj, dev_id: &str, problems: &mut Vec<String>) -> Option<i64> {
    let seconds = int(dev.get(K_CONNECT_TIMEOUT), None).filter(|s| *s != KEP_CONNECT_TIMEOUT_S)?;
    let ms = within_range(&DEVICE_RANGES[0], seconds.saturating_mul(1000), dev_id, problems);
    problems.push(format!(
        "{dev_id}: connect_timeout_ms={ms} from KEPServer; it limits the whole connect of the driver, not only the TCP connection"
    ));
    Some(ms)
}

fn build_device(
    ch: &Obj,
    dev: &Obj,
    channel_name: &str,
    device_name: &str,
    defaults: &DeviceDefaults,
    problems: &mut Vec<String>,
) -> Result<Device, Exclude> {
    let dev_id = format!("{channel_name}/{device_name}");
    let kep_driver = dev
        .get(K_DRIVER)
        .filter(|v| py_truthy(v))
        .or_else(|| ch.get(K_DRIVER).filter(|v| py_truthy(v)))
        .map_or_else(String::new, py_str);
    let Some(mapper) = driver_mapper(&kep_driver) else {
        return Err(excl(
            excluded_driver_reason(&kep_driver)
                .map_or_else(|| format!("unsupported KEPServer driver {}", py_repr_str(&kep_driver)), str::to_string),
        ));
    };
    let mapped = mapper(ch, dev, &dev_id)?;
    if !dev.get(K_COLLECT).is_none_or(py_truthy) {
        return Err(excl(REASON_DISABLED));
    }
    problems.extend(mapped.problems);

    let kep_mode = int(dev.get(K_SCAN_MODE), Some(0)).unwrap_or(0);
    let rate = int(dev.get(K_SCAN_RATE), None).filter(|r| *r != 0);
    let (mut scan_ms, mut min_scan_ms, mut per_tag_scan) = (defaults.scan_ms, defaults.min_scan_ms, true);
    if kep_mode == 1 && rate.is_some() {
        // "request data no faster than scan rate"
        min_scan_ms = defaults.min_scan_ms.max(rate.unwrap_or(0));
    } else if kep_mode == 2 && rate.is_some() {
        // "request all data at scan rate"
        let r = rate.unwrap_or(0);
        scan_ms = r;
        per_tag_scan = false;
        problems.push(format!("{dev_id}: KEPServer scans every tag at {r} ms; device scan_ms={r}, tag rates dropped"));
    } else if kep_mode == 3 {
        problems.push(format!("{dev_id}: KEPServer reads this device only on demand (scan mode 3): imported with scan_mode demand, so nothing is read until somebody asks for it"));
    }

    let connect_timeout_ms = connect_timeout(dev, &dev_id, problems);
    let inter_request_delay_ms =
        within_range(&DEVICE_RANGES[1], int(dev.get(K_REQUEST_DELAY), None).unwrap_or(0), &dev_id, problems);
    let attempts = int(dev.get(K_ATTEMPTS), None);
    let demote_on = bool_of(dev, K_DEMOTE_ON, false);
    let mut source = obj(vec![
        ("kep_driver", json!(kep_driver)),
        ("kep_model", dev.get(K_MODEL).cloned().unwrap_or(Json::Null)),
        ("device_id_string", dev.get(K_ID).cloned().unwrap_or(Json::Null)),
        ("kep_retry_attempts", opt_int(attempts)),
        ("kep_scan_mode", json!(kep_mode)),
    ]);
    source.extend(mapped.source);
    // nothing dials a modem: its device is written switched off (D-779)
    let on_modem = source.get(kep_medium::SOURCE_KEY).and_then(Json::as_str) == Some("modem");
    let tags = map_tags(dev, mapped.driver, &dev_id, per_tag_scan, problems);
    let groups = map_groups(dev, &dev_id, &tags, problems);
    Ok(Device {
        id: dev_id,
        channel: channel_name.to_string(),
        name: device_name.to_string(),
        description: description_of(dev),
        driver: mapped.driver.to_string(),
        host: mapped.host,
        port: mapped.port,
        hosts: Vec::new(),
        params: mapped.params,
        scan_ms,
        min_scan_ms,
        scan_mode: match kep_mode {
            0 => ScanMode::Client,
            3 => ScanMode::Demand,
            _ => ScanMode::Periodic,
        },
        timeout_ms: int(dev.get(K_TIMEOUT), Some(defaults.timeout_ms)).unwrap_or(defaults.timeout_ms),
        connect_timeout_ms,
        inter_request_delay_ms,
        retries: attempts.map_or(defaults.retries, |a| (a - 1).max(0)),
        demote_after: if demote_on {
            int(dev.get(K_DEMOTE_AFTER), Some(defaults.demote_after)).unwrap_or(defaults.demote_after)
        } else {
            defaults.demote_after
        },
        demote_for_ms: if demote_on {
            int(dev.get(K_DEMOTE_MS), Some(defaults.demote_for_ms)).unwrap_or(defaults.demote_for_ms)
        } else {
            defaults.demote_for_ms
        },
        enabled: !on_modem,
        publish: Default::default(),
        tags,
        groups,
        source,
        writes: None,
        dynamic_tags: None,
    })
}

/// The free text of a channel or a device; an empty one is none (D-778).
/// The network adapter a KEPServerEX channel is tied to names a part of the old computer: it is not copied, only listed,
/// so that somebody sets `params.bind_address` where the choice mattered (D-781).
fn adapter_note(ch: &Obj, channel_name: &str) -> Vec<String> {
    let kinds = ["ETHERNET", "SERIAL"];
    let keys = kinds.map(|k| format!("servermain.CHANNEL_{k}_COMMUNICATIONS_NETWORK_ADAPTER_STRING"));
    let names: BTreeSet<&str> = keys.iter().filter_map(|k| ch.get(k)?.as_str()).filter(|s| !s.is_empty()).collect();
    let note = |name: &str| {
        format!(
            "channel {}: KEPServer network adapter {} is not copied; set params.bind_address on its devices to the local \
             address they must use",
            py_repr_str(channel_name),
            py_repr_str(name)
        )
    };
    names.into_iter().map(note).collect()
}

fn description_of(node: &Obj) -> Option<String> {
    node.get(K_DESC).filter(|v| py_truthy(v)).map(py_str)
}

fn same_address_rows(channel_name: &str, device_name: &str, dev: &Obj, included: bool) -> Vec<SameAddressRow> {
    // the groups in the order the export first names each address
    let mut order: Vec<String> = Vec::new();
    let mut by_addr: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (name, raw) in tags_of(dev) {
        let address = raw.get(K_TAG_ADDR).map_or_else(String::new, py_str);
        if !by_addr.contains_key(&address) {
            order.push(address.clone());
        }
        by_addr.entry(address).or_default().push((name, dtype_label(raw.get(K_TAG_TYPE))));
    }
    let mut rows = Vec::new();
    for address in order {
        let entries = &by_addr[&address];
        if entries.len() < 2 {
            continue;
        }
        let names: Vec<String> = entries.iter().map(|(n, _)| n.clone()).collect();
        let dtypes: Vec<String> = entries.iter().map(|(_, d)| d.clone()).collect();
        let (cls, reason) = classify_group(&names, &dtypes);
        rows.push(SameAddressRow {
            channel: channel_name.to_string(),
            device: device_name.to_string(),
            device_id: format!("{channel_name}/{device_name}"),
            address,
            n_pairs: entries.len() - 1,
            tags: names,
            dtypes,
            classification: cls.to_string(),
            reason,
            included,
        });
    }
    rows
}

#[derive(Default, Clone)]
struct Counts {
    channels: i64,
    devices: i64,
    tags: i64,
}

/// Map a raw KEPServer project export onto [`DevicesFile`] (no files are written).
pub fn import_kep(project_path: &Path, defaults: &DeviceDefaults) -> Result<ImportResult, String> {
    let project = load_project(project_path)?;
    let file_name = project_path.file_name().map_or_else(String::new, |n| n.to_string_lossy().to_string());
    let mut problems: Vec<String> = Vec::new();
    let mut channels: Vec<Channel> = Vec::new();
    let mut excluded: Vec<ExcludedDevice> = Vec::new();
    let mut same_address: Vec<SameAddressRow> = Vec::new();
    let mut src_by_driver: BTreeMap<String, Counts> = BTreeMap::new();
    let mut empty_channels: Vec<String> = Vec::new();
    let (mut n_src_devices, mut n_src_tags) = (0i64, 0i64);
    let mut seen_ids: HashSet<String> = HashSet::new();
    let channels_raw: Vec<&Json> = project["channels"].as_array().map(|a| a.iter().collect()).unwrap_or_default();

    for ch_val in &channels_raw {
        let Some(ch) = ch_val.as_object() else { continue };
        let channel_name = str_or_empty(ch.get(K_NAME));
        let kep_driver = ch.get(K_DRIVER).filter(|v| py_truthy(v)).map_or_else(String::new, py_str);
        let devices_raw: Vec<&Json> =
            ch.get("devices").and_then(Json::as_array).map(|a| a.iter().collect()).unwrap_or_default();
        src_by_driver.entry(kep_driver.clone()).or_default().channels += 1;
        if devices_raw.is_empty() {
            empty_channels.push(channel_name.clone());
            problems.push(format!("channel {} ({kep_driver}) has no devices; skipped", py_repr_str(&channel_name)));
            continue;
        }
        if let Some(word) = reserved_word(&channel_name, &RESERVED_CHANNEL_NAMES) {
            problems.push(format!(
                "channel {} ({kep_driver}) uses the reserved word {} (system-tag folder); its devices are skipped, rename the channel in KEPServer",
                py_repr_str(&channel_name),
                py_repr_str(word)
            ));
            empty_channels.push(channel_name.clone());
            continue;
        }
        problems.extend(kep_medium::channel_note(ch, &channel_name, &kep_driver));
        problems.extend(adapter_note(ch, &channel_name));
        if channel_name.starts_with('_') {
            problems.push(format!(
                "channel {}: names starting with '_' are reserved for system tags; kept",
                py_repr_str(&channel_name)
            ));
        }
        let mut included_devices: Vec<Device> = Vec::new();
        for dev_val in devices_raw {
            let Some(dev) = dev_val.as_object() else { continue };
            let device_name = str_or_empty(dev.get(K_NAME));
            let dev_id = format!("{channel_name}/{device_name}");
            let n_tags = tags_of(dev).len() as i64;
            n_src_devices += 1;
            n_src_tags += n_tags;
            {
                let c = src_by_driver.entry(kep_driver.clone()).or_default();
                c.devices += 1;
                c.tags += n_tags;
            }
            let mut dev_problems: Vec<String> = Vec::new();
            let built = (|| -> Result<Device, Exclude> {
                if channel_name.contains('/') || device_name.contains('/') {
                    dev_problems
                        .push(format!("{dev_id}: '/' in a channel or device name makes the device id ambiguous"));
                }
                if reserved_word(&device_name, &RESERVED_DEVICE_NAMES).is_some() {
                    return Err(excl(REASON_RESERVED_NAME));
                }
                if device_name.starts_with('_') {
                    dev_problems
                        .push(format!("{dev_id}: device names starting with '_' are reserved for system tags; kept"));
                }
                if seen_ids.contains(&dev_id) {
                    return Err(excl("duplicate device id"));
                }
                build_device(ch, dev, &channel_name, &device_name, defaults, &mut dev_problems)
            })();
            match built {
                Err(Exclude(reason)) => {
                    excluded.push(ExcludedDevice {
                        channel: channel_name.clone(),
                        device: device_name.clone(),
                        kep_driver: dev
                            .get(K_DRIVER)
                            .filter(|v| py_truthy(v))
                            .map_or_else(|| kep_driver.clone(), py_str),
                        tags: n_tags,
                        reason: reason.clone(),
                    });
                    if reason != REASON_DISABLED && !dev.get(K_COLLECT).is_none_or(py_truthy) {
                        dev_problems.push(format!(
                            "{dev_id}: excluded ({reason}); data collection is also disabled in KEPServer"
                        ));
                    }
                    problems.extend(dev_problems);
                    same_address.extend(same_address_rows(&channel_name, &device_name, dev, false));
                }
                Ok(device) => {
                    seen_ids.insert(dev_id.clone());
                    problems.extend(dev_problems);
                    if kep_driver == KEP_OPCUA {
                        problems.push(format!(
                            "{dev_id}: kept although the channel looks like a test channel (needed to develop the opcua_client driver)"
                        ));
                    }
                    included_devices.push(device);
                    same_address.extend(same_address_rows(&channel_name, &device_name, dev, true));
                }
            }
        }
        if !included_devices.is_empty() {
            let (serialization_group, transactions_per_turn) = serialization(ch, &channel_name, &mut problems);
            channels.push(Channel {
                description: description_of(ch),
                serialization_group,
                transactions_per_turn,
                ..Channel::new(channel_name, included_devices)
            });
        }
    }

    let devices_file = DevicesFile {
        version: 1,
        generated_from: Some(file_name.clone()),
        generated_at: Some(Zone::UTC.at(Timestamp::now()).rfc3339(Digits::Secs)),
        channels,
        excluded,
    };

    // stub SubDeviceId collisions are worth knowing about before go-live
    let mut stub_ids: BTreeMap<String, usize> = BTreeMap::new();
    for c in &devices_file.channels {
        for d in &c.devices {
            *stub_ids.entry(stub_sub_device_id(&c.name, &d.name, c.devices.len() == 1)).or_default() += 1;
        }
    }
    for (sid, n) in &stub_ids {
        if *n > 1 {
            problems.push(format!(
                "stub SubDeviceId {} would be used by {n} devices; give each its own publish.sub_device_id in project.json",
                py_repr_str(sid)
            ));
        }
    }

    let all_devices: Vec<&Device> = devices_file.channels.iter().flat_map(|c| &c.devices).collect();
    let below_min = all_devices
        .iter()
        .flat_map(|d| d.tags.iter().map(move |t| (*d, t)))
        .filter(|(d, t)| t.enabled && t.scan_ms.filter(|s| *s != 0).unwrap_or(d.scan_ms) < d.min_scan_ms)
        .count();
    let mut by_driver: BTreeMap<&str, (i64, i64)> = BTreeMap::new();
    for d in &all_devices {
        let c = by_driver.entry(d.driver.as_str()).or_default();
        c.0 += 1;
        c.1 += d.tags.len() as i64;
    }
    let micro: Vec<&&Device> = all_devices.iter().filter(|d| d.params.get("micro800").is_some_and(py_truthy)).collect();
    let mut by_reason: BTreeMap<&str, (i64, i64)> = BTreeMap::new();
    for e in &devices_file.excluded {
        let c = by_reason.entry(e.reason.as_str()).or_default();
        c.0 += 1;
        c.1 += e.tags;
    }
    let sa_count = |f: &dyn Fn(&SameAddressRow) -> bool| same_address.iter().filter(|r| f(r)).count();
    let not_imported = not_imported_parts(&project);
    let kept_devices: Vec<Channel> = devices_file.channels.clone();
    let log = super::kep_logger::convert(&project, &kept_devices, &devices_file.excluded);
    let mut summary = json!({
        "source": {
            "file": file_name,
            "channels": channels_raw.len(),
            "devices": n_src_devices,
            "tags": n_src_tags,
            "by_kep_driver": src_by_driver.iter().map(|(k, c)| (k.clone(), json!({"channels": c.channels, "devices": c.devices, "tags": c.tags}))).collect::<Map<String, Json>>(),
        },
        "included": {
            "channels": devices_file.channels.len(),
            "devices": all_devices.len(),
            "tags": all_devices.iter().map(|d| d.tags.len()).sum::<usize>(),
            "by_driver": by_driver.iter().map(|(k, c)| (k.to_string(), json!({"devices": c.0, "tags": c.1}))).collect::<Map<String, Json>>(),
            "micro800": {"devices": micro.len(), "tags": micro.iter().map(|d| d.tags.len()).sum::<usize>()},
        },
        "excluded": {
            "devices": devices_file.excluded.len(),
            "tags": devices_file.excluded.iter().map(|e| e.tags).sum::<i64>(),
            "by_reason": by_reason.iter().map(|(k, c)| (k.to_string(), json!({"devices": c.0, "tags": c.1}))).collect::<Map<String, Json>>(),
            "channels_without_devices": empty_channels,
        },
        "same_address": {
            "groups": same_address.len(),
            "pairs": same_address.iter().map(|r| r.n_pairs).sum::<usize>(),
            "pairs_included": same_address.iter().filter(|r| r.included).map(|r| r.n_pairs).sum::<usize>(),
            "alias_groups": sa_count(&|r| r.classification == "alias"),
            "suspect_groups": sa_count(&|r| r.classification == "suspect"),
            "pair_counting": "n_tags - 1 per (device, address), as kep2poller.py",
        },
        "min_scan_ms": defaults.min_scan_ms,
        "tags_below_min_scan": below_min,
    });
    if !not_imported.is_empty() {
        summary["not_imported"] = Json::Object(not_imported);
    }
    if let Some(media) = kep_medium::summary(&kept_devices) {
        summary["serial_media"] = media;
    }
    let mut log_groups = Vec::new();
    if let Some(log) = log {
        summary["log_groups"] = log.report;
        if let Some(dl) = summary["not_imported"].get_mut("data_logger") {
            dl["converted"] = json!(!log.groups.is_empty());
        }
        problems.extend(log.problems);
        log_groups = log.groups;
    }
    Ok(ImportResult { devices_file, same_address, summary, problems, log_groups })
}

/// What the export holds that this importer does not convert, so it is never dropped without a word: aliases,
/// Advanced Tags, Custom Alarms and the Data Logger. Only parts that are present are listed. The Advanced Tags
/// and Custom Alarms of a real export are opaque `*_HASHED_LEGACY_BLOB` containers, so only their group counts
/// can be reported (docs/import/index.md).
fn not_imported_parts(project: &Obj) -> Map<String, Json> {
    fn nodes(v: &Json, key: &str) -> usize {
        match v {
            Json::Object(o) => o
                .iter()
                .map(|(k, x)| usize::from(k == key && x.is_array()) * x.as_array().map_or(0, Vec::len) + nodes(x, key))
                .sum(),
            Json::Array(a) => a.iter().map(|x| nodes(x, key)).sum(),
            _ => 0,
        }
    }
    fn blobs(v: &Json) -> usize {
        match v {
            Json::Object(o) => o.iter().map(|(k, x)| usize::from(k.ends_with("_HASHED_LEGACY_BLOB")) + blobs(x)).sum(),
            Json::Array(a) => a.iter().map(blobs).sum(),
            _ => 0,
        }
    }
    let list = |k: &str| project.get(k).filter(|v| v.as_array().is_some_and(|a| !a.is_empty())).cloned();
    let mut out = Map::new();
    if let Some(Json::Array(a)) = list("aliases") {
        let names: Vec<Json> = a.iter().filter_map(|x| x.get(K_NAME).cloned()).collect();
        let entries: Vec<Json> =
            a.iter().map(|x| json!({"name": x.get(K_NAME), "target": x.get("servermain.ALIAS_MAPPED_TO")})).collect();
        out.insert("aliases".into(), json!({"count": a.len(), "names": names, "entries": entries}));
    }
    if let Some(v) = list("_advancedtags") {
        out.insert(
            "advanced_tags".into(),
            json!({"groups": nodes(&v, "advanced_tag_groups"), "opaque_blobs": blobs(&v), "converted": false}),
        );
    }
    if let Some(v) = list("_customalarms") {
        out.insert(
            "custom_alarms".into(),
            json!({"areas": nodes(&v, "areas"), "opaque_blobs": blobs(&v), "converted": false}),
        );
    }
    if let Some(v) = list("_datalogger") {
        out.insert(
            "data_logger".into(),
            json!({"log_groups": nodes(&v, "log_groups"), "log_items": nodes(&v, "log_items"), "converted": false}),
        );
    }
    out
}

// --- outputs --------------------------------------------------------------------------------

/// `same_address.csv`: suspect groups of included devices first.
pub fn same_address_csv_text(rows: &[SameAddressRow]) -> String {
    let mut out = format!("{}\n", CSV_FIELDS.join(","));
    let order = |c: &str| match c {
        "suspect" => 0,
        "alias" => 1,
        _ => 2,
    };
    let mut sorted: Vec<&SameAddressRow> = rows.iter().collect();
    sorted.sort_by(|a, b| {
        (!a.included, order(&a.classification), &a.channel, &a.device).cmp(&(
            !b.included,
            order(&b.classification),
            &b.channel,
            &b.device,
        ))
    });
    for r in sorted {
        out.push_str(&r.csv_row().iter().map(|c| csv_field(c)).collect::<Vec<_>>().join(","));
        out.push('\n');
    }
    out
}

// --- the import as a project ----------------------------------------------------------------

/// An import in the shape of a project: the devices with their stub SubDeviceIds, and the log groups, as `project.json`
/// holds them. Streams, alarms, derived tags, write grants and node settings are not part of an import and are never
/// touched by it.
#[derive(Debug, Clone)]
pub struct V2Import {
    pub project: super::models::ProjectV2,
    /// The device ids that got a generated (stub) SubDeviceId, for the review report.
    pub stubs: Vec<String>,
}

/// `result` as a project: a device without a `publish.sub_device_id` gets a stub made of its names
/// ([`stub_sub_device_id`]), to be replaced by the id the consumer knows. Default topics and unmapped serial devices
/// are left to the load. Tags carry no `write` block, so an import can never create a grant.
pub fn v2_from_import(result: &ImportResult) -> V2Import {
    let mut stubs = Vec::new();
    let mut channels = result.devices_file.channels.clone();
    for ch in &mut channels {
        let single = ch.devices.len() == 1;
        for dev in &mut ch.devices {
            if dev.publish.sub_device_id.is_none() {
                dev.publish.sub_device_id = Some(stub_sub_device_id(&ch.name, &dev.name, single));
                stubs.push(dev.id.clone());
            }
        }
    }
    let project = super::models::ProjectV2 {
        derived: Vec::new(),
        version: 2,
        revision: 1,
        generated_from: result.devices_file.generated_from.clone(),
        generated_at: result.devices_file.generated_at.clone(),
        name: None,
        title: String::new(),
        channels,
        excluded: result.devices_file.excluded.clone(),
        streams: Vec::new(),
        alarms: Vec::new(),
        log_groups: result.log_groups.clone(),
    };
    V2Import { project, stubs }
}

/// `project.json` text (pretty JSON, one tag per line).
pub fn project_v2_text(project: &super::models::ProjectV2) -> String {
    super::project_doc::text(without_nulls(serde_json::to_value(project).unwrap_or(Json::Null)))
}

/// `opentag-engine import-kep` into an **empty** config directory: saves the project (and the settings of a node when
/// there are none), the base of the next import and the review reports. A directory that holds a project, or a file of
/// the old layout, is refused: re-importing is the merge
/// (`import-kep --into <dir>`, the API; D-412).
pub fn write_outputs_v2(result: &mut ImportResult, config_dir: &Path, reports_dir: &Path) -> io::Result<Vec<PathBuf>> {
    for name in [PROJECT_FILE].into_iter().chain(LEGACY_FILES) {
        if super::store::has(config_dir, name) {
            return Err(io::Error::other(format!(
                "{} exists: an import writes a new project into an empty directory (to import into a project use `--into <dir>`, or the API)",
                config_dir.join(name).display()
            )));
        }
    }
    std::fs::create_dir_all(config_dir)?;
    std::fs::create_dir_all(reports_dir)?;
    let v2 = v2_from_import(result);
    let mut written = Vec::new();
    let mut outputs = Map::new();
    let project = without_nulls(serde_json::to_value(&v2.project)?);
    let mut documents = vec![Document::Project(project)];
    if store::has(config_dir, NODE_FILE) {
        outputs.insert("node".into(), json!("existing settings kept"));
    } else {
        documents.push(Document::Node("# This node's settings. Written by `opentag-engine import-kep`.\n{}\n"));
        outputs.insert("node".into(), json!("written"));
    }
    let actor = store::system("cli");
    let note = Note { actor: &actor, action: "config.import_kep", target: "a new project" };
    let _saved = store::save(config_dir, documents, None, &note)?;
    written.push(store::file(config_dir));
    outputs.insert("project_json".into(), json!("written"));
    // the base of the next import into this project (three-way merge, D-412): the import as it was written
    let base = config_dir.join(super::import_project::BASE_FILE);
    let at = Timestamp::now().rfc3339(Digits::Secs);
    super::import_project::write_base(
        config_dir,
        &super::import_project::base_text(
            &v2.project.channels,
            &v2.project.excluded,
            v2.project.generated_from.as_deref(),
            &at,
            &v2.project.log_groups,
        ),
    )?;
    written.push(base);
    outputs.insert("import_base".into(), json!("written"));
    outputs.insert("stubs".into(), json!(v2.stubs));
    written.extend(write_review_reports(result, reports_dir, outputs)?);
    Ok(written)
}

/// The review reports of an import (`same_address.csv`, `import_summary.json` with `outputs` filled in), into
/// `reports_dir` (created).
pub fn write_review_reports(
    result: &mut ImportResult,
    reports_dir: &Path,
    outputs: Map<String, Json>,
) -> io::Result<Vec<PathBuf>> {
    std::fs::create_dir_all(reports_dir)?;
    let csv_path = reports_dir.join("same_address.csv");
    replace(&csv_path, same_address_csv_text(&result.same_address))?;
    result.summary["outputs"] = Json::Object(outputs);
    let summary_path = reports_dir.join("import_summary.json");
    let mut doc = result.summary.clone();
    doc["problems"] = json!(result.problems);
    replace(&summary_path, format!("{}\n", serde_json::to_string_pretty(&doc).unwrap_or_default()))?;
    Ok(vec![csv_path, summary_path])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(v: Json) -> Obj {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn an_ethernet_master_maps_with_the_channel_destination_and_the_link_addresses() {
        assert!(driver_mapper("DNP Client Ethernet").is_some() && driver_mapper("DNP Master Ethernet").is_some());
        let ch = object(json!({"dnp.CHANNEL_DESTINATION_HOST": "192.0.2.40", "dnp.CHANNEL_DESTINATION_PORT": 20001}));
        let dev = object(json!({
            "dnp.DEVICE_SERVER_ADDRESS": 10,
            "tags": [{"common.ALLTYPES_NAME": "A", "servermain.TAG_ADDRESS": "30.0.1.Explicit"},
                     {"common.ALLTYPES_NAME": "B", "servermain.TAG_ADDRESS": "10.0.0.Operate"}],
        }));
        let m = map_dnp3(&ch, &dev, "C/D").ok().unwrap();
        assert_eq!((m.driver, m.host.as_str(), m.port), ("dnp3", "192.0.2.40", 20001));
        assert_eq!(
            Json::Object(m.params),
            json!({"master_address": 3, "outstation_address": 10, "integrity_interval_s": 3600})
        );
        assert!(m.problems.iter().any(|p| p.contains("not verified")));
        assert!(m.problems.iter().any(|p| p.contains("1 DNP3 tags use .Explicit")));
        assert!(m.problems.iter().any(|p| p.contains("1 DNP3 tags operate outputs")));
    }

    #[test]
    fn udp_is_a_transport_of_the_device_and_a_missing_host_is_excluded_with_the_reason() {
        let map = |ch: Json| map_dnp3(&object(ch), &Obj::new(), "C/D");
        let m = map(json!({"x.CHANNEL_PROTOCOL": "UDP", "x.CHANNEL_DESTINATION_HOST": "192.0.2.1"})).ok().unwrap();
        assert_eq!((m.host.as_str(), m.port, &m.params["transport"]), ("192.0.2.1", 20000, &json!("udp")));
        assert!(m.problems.iter().any(|p| p.contains("params.local_port")));
        let reason = |ch: Json| match map(ch) {
            Err(e) => e.0,
            Ok(_) => panic!("mapped"),
        };
        assert!(reason(json!({})).contains("no destination host"));
        assert!(reason(json!({"x.CHANNEL_DESTINATION_HOST": "255.255.255.255"})).contains("no destination host"));
    }

    #[test]
    fn a_serial_master_keeps_its_line_and_waits_for_a_transport() {
        assert_eq!(excluded_driver_reason("DNP Client Serial"), None);
        assert!(driver_mapper("DNP Client Serial").is_some() && driver_mapper("DNP3 Master Serial").is_some());
        let ch = object(json!({
            "servermain.CHANNEL_SERIAL_COMMUNICATIONS_COM_ID": 3,
            "servermain.CHANNEL_SERIAL_COMMUNICATIONS_BAUD_RATE": 9600,
        }));
        let m = map_dnp3_serial(&ch, &object(json!({"dnp.DEVICE_SERVER_ADDRESS": 10})), "C/D").ok().unwrap();
        assert_eq!((m.driver, m.host.as_str(), m.port), ("dnp3", "COM3", 0));
        assert_eq!(
            Json::Object(m.params),
            json!({"master_address": 3, "outstation_address": 10, "integrity_interval_s": 3600,
                   "transport": "unmapped", "com_port": "COM3", "baudrate": 9600, "bytesize": 8, "parity": "N", "stopbits": 1})
        );
        assert!(m.problems.iter().any(|p| p.contains("not mapped to a transport yet")));
        // behind a terminal server it is DNP3 over TCP
        let ch = object(json!({
            "servermain.CHANNEL_SERIAL_COMMUNICATIONS_PHYSICAL_MEDIUM": 3,
            "servermain.CHANNEL_ETHERNET_COMMUNICATIONS_IP": "192.0.2.9",
            "servermain.CHANNEL_ETHERNET_COMMUNICATIONS_PORT": 4001,
        }));
        let m = map_dnp3_serial(&ch, &Obj::new(), "C/D").ok().unwrap();
        assert_eq!((m.host.as_str(), m.port, &m.params["transport"]), ("192.0.2.9", 4001, &json!("tcp")));
        assert_eq!(m.source["kep_medium"], json!("tcp"));
        assert!(!m.problems.iter().any(|p| p.contains("transport yet") || p.contains("baud rate")), "{:?}", m.problems);
    }

    #[test]
    fn the_advanced_tags_plugin_is_reported_by_name_and_other_unknown_drivers_stay_generic() {
        assert!(excluded_driver_reason("Advanced Tags").unwrap().contains("derived tag"));
        assert!(excluded_driver_reason("advanced tags").is_some());
        assert_eq!(excluded_driver_reason("Profibus DP"), None);
    }
}
