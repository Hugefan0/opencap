//! KEPServerEX-compatible tag CSV import and export (FR-2, FR-9).
//!
//! KEPServerEX users keep a device's tag list as a CSV file (Tag Management, "Export CSV" / "Import CSV").
//! [`parse_kep_csv`] and [`render_kep_csv`] read and write that file so tags can be edited in a spreadsheet and
//! moved between KEPServerEX and opentag.
//!
//! Header written (this exact spelling and order, comma separated, CRLF line ends, a quoted field where needed):
//! `Tag Name,Address,Data Type,Respect Data Type,Client Access,Scan Rate,Scaling,Raw Low,Raw High,Scaled Low,`
//! `Scaled High,Scaled Data Type,Clamp Low,Clamp High,Eng Units,Description,Negate Value`.
//!
//! - `Data Type`: Default, String, Boolean, Char, Byte, Short, Word, Long, DWord, Float, Double, BCD, LBCD, Date,
//!   LLong, QWord, mapped as in the importer (`kep_import`, [`super::dtype_support`]): Char, Byte, BCD, LBCD and Date
//!   become int8, uint8, bcd16, bcd32 and date where the device's driver reads them; elsewhere Char and Byte become
//!   int16 / uint16 with a warning and BCD / LBCD / Date are imported **disabled** with their real dtype. Default
//!   takes the device's default type (without one the row fails). An array type (`Word Array`, `Float Array`, ...)
//!   becomes the element type with `array: [n]` or `[rows, cols]`, the size being read from the address
//!   (`400001 [10]`, `N7:0 [2][5]`, [`super::kep_arrays`], D-508); a row whose array has no size the driver can
//!   read fails with the reason.
//! - `Client Access`: `RO` written, as KEPServerEX does. `R/W` is imported as read-only with a warning (an import never
//!   creates a write grant, RFC 0002 §14.2). The long forms `Read Only` and `Read/Write`, which opentag wrote until 3.0,
//!   are read, too.
//! - `Scan Rate`: milliseconds, empty or 0 = the device's rate. `Scaling`: empty (or `None`), `Linear` or `Square Root`
//!   with `Raw Low/High`, `Scaled Low/High`, `Clamp Low/High`, `Negate Value`, `Eng Units`.
//! - `Address`: as KEPServerEX writes it. That of an `iec104` device becomes opentag's form ([`super::kep_iec104`]).
//! - `Tag Name`: a group path is dot-joined, which is also opentag's tag name.
//! - Tolerated on read: a UTF-8 BOM, column order, column-name case and spaces, extra columns, missing optional
//!   columns, blank lines. `Tag Name`, `Address` and `Data Type` are required.
//! - opentag extension: an `Enabled` column is appended **only** when a tag is disabled, so a disabled tag
//!   survives write then read; delete the column before importing the file into KEPServerEX.
//!
//! The header and the spellings are those of exports in public repositories (#168, D-073).
//!
//! A row that cannot be imported is reported with its line number; the other rows are still checked.

use std::collections::HashMap;

use super::drivers::KNOWN_DRIVERS;
use super::dtype_support::{kep_code_dtype, kep_note_type_name, KepTypeNote};
use super::kep_arrays::{address_with_dims, element_code, split_array_address, ARRAY_TYPES};
use super::kep_iec104::{self, Kep104};
use super::models::{DType, Scale, ScaleType, Tag, RESERVED_GROUP};
use crate::text::csv_field;

pub const COLUMNS: [&str; 17] = [
    "Tag Name",
    "Address",
    "Data Type",
    "Respect Data Type",
    "Client Access",
    "Scan Rate",
    "Scaling",
    "Raw Low",
    "Raw High",
    "Scaled Low",
    "Scaled High",
    "Scaled Data Type",
    "Clamp Low",
    "Clamp High",
    "Eng Units",
    "Description",
    "Negate Value",
];
/// opentag extension, written only when a tag is disabled.
pub const ENABLED_COLUMN: &str = "Enabled";
const REQUIRED: [&str; 3] = ["Tag Name", "Address", "Data Type"];

/// KEPServerEX type names with the codes of the JSON export (`kep_import`). The array types are
/// [`ARRAY_TYPES`], matched in `row_to_tag`.
const KEP_TYPES: [(&str, i64); 16] = [
    ("default", -1),
    ("string", 0),
    ("boolean", 1),
    ("char", 2),
    ("byte", 3),
    ("short", 4),
    ("word", 5),
    ("long", 6),
    ("dword", 7),
    ("float", 8),
    ("double", 9),
    ("bcd", 10),
    ("lbcd", 11),
    ("date", 12),
    ("llong", 13),
    ("qword", 14),
];

/// dtype -> the KEPServerEX name written for it.
pub fn dtype_to_kep(d: DType) -> &'static str {
    match d {
        DType::Bool => "Boolean",
        DType::Int16 => "Short",
        DType::Uint16 => "Word",
        DType::Int32 => "Long",
        DType::Uint32 => "DWord",
        DType::Int64 => "LLong",
        DType::Uint64 => "QWord",
        DType::Float32 => "Float",
        DType::Float64 => "Double",
        DType::String => "String",
        DType::Int8 => "Char",
        DType::Uint8 => "Byte",
        DType::Bcd16 => "BCD",
        DType::Bcd32 => "LBCD",
        DType::Date => "Date",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowError {
    pub line: usize,
    pub message: String,
}

impl std::fmt::Display for RowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

#[derive(Debug, Default, Clone)]
pub struct Reading {
    pub tags: Vec<Tag>,
    pub warnings: Vec<String>,
    pub errors: Vec<RowError>,
}

/// Why a driver rejects the tag's address (with default parameters), `None` when it accepts it or cannot say.
pub type AddressCheck<'a> = &'a dyn Fn(&str, &Tag) -> Option<String>;

fn norm(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn flag(text: &str, what: &str) -> Result<bool, String> {
    match text.trim().to_lowercase().as_str() {
        "1" | "yes" | "true" | "y" | "on" => Ok(true),
        "0" | "no" | "false" | "n" | "off" | "" => Ok(false),
        _ => Err(format!("{what} must be 0/1 or yes/no, got {}", crate::pyfmt::py_repr_str(text))),
    }
}

fn number(text: &str, what: &str, default: f64) -> Result<f64, String> {
    let t = text.trim();
    if t.is_empty() {
        return Ok(default);
    }
    let value: f64 = t.parse().map_err(|_| format!("{what} {} is not a number", crate::pyfmt::py_repr_str(text)))?;
    if !value.is_finite() {
        return Err(format!("{what} {} is not finite", crate::pyfmt::py_repr_str(text)));
    }
    Ok(value)
}

fn q(s: &str) -> String {
    crate::pyfmt::py_repr_str(s)
}

#[allow(clippy::too_many_lines)]
fn row_to_tag(
    row: &HashMap<&str, String>,
    line: usize,
    driver: &str,
    default_dtype: Option<DType>,
    warnings: &mut Vec<String>,
    check: AddressCheck<'_>,
) -> Result<Tag, String> {
    let get = |k: &str| row.get(k).map(String::as_str).unwrap_or("");
    let mut warn = |msg: String| warnings.push(format!("line {line}: {msg}"));
    let name = get("Tag Name").trim().to_string();
    let mut address = get("Address").trim().to_string();
    let mut array: Option<Vec<u32>> = None;
    if name.is_empty() {
        return Err("empty Tag Name".into());
    }
    if address.is_empty() {
        return Err(format!("tag {} has no Address", q(&name)));
    }
    if name.split('.').any(str::is_empty) {
        return Err(format!("Tag Name {} has an empty group level", q(&name)));
    }
    if name.split('.').next().unwrap_or("").to_lowercase() == RESERVED_GROUP.to_lowercase() {
        return Err(format!("Tag Name {} uses the reserved group name {}", q(&name), q(RESERVED_GROUP)));
    }

    let type_text = get("Data Type").trim().to_string();
    let mut enabled = true;
    let dtype;
    let mut ntype = norm(&type_text);
    if driver == "iec104" {
        let kep = kep_iec104::convert(&address);
        if ntype.is_empty() || ntype == "default" {
            if let Some((n, _)) = kep.default_type().and_then(|t| KEP_TYPES.iter().find(|(_, c)| *c == t)) {
                ntype = (*n).to_string();
            }
        }
        match kep {
            Kep104::Reads { address: ours, .. } => address = ours,
            other if other.disabled() => {
                warn(format!("tag {}: {}", q(&name), other.says()));
                enabled = false;
            }
            // opentag's own form, or one that the check below names
            _ => {}
        }
    }
    if ntype.is_empty() || ntype == "default" {
        dtype = default_dtype
            .ok_or_else(|| format!("tag {}: Data Type 'Default' and no device default type to use", q(&name)))?;
    } else {
        if type_text.contains('[') {
            return Err(format!(
                "tag {}: unknown Data Type {} (an array's size is in its Address)",
                q(&name),
                q(&type_text)
            ));
        }
        let named = KEP_TYPES.iter().find(|(n, _)| *n == ntype).map(|(_, c)| *c);
        let array_base = ARRAY_TYPES
            .iter()
            .find(|(n, _)| norm(n) == ntype)
            .map(|(_, c)| *c)
            .or_else(|| named.and_then(element_code));
        let code = array_base.or(named);
        let Some((d, note)) = code.and_then(|c| kep_code_dtype(c, driver)) else {
            return Err(format!("tag {}: unknown Data Type {}", q(&name), q(&type_text)));
        };
        if array_base.is_some() {
            let (base, dims) = split_array_address(driver, &address)
                .map_err(|why| format!("tag {}: {} is not imported as an array: {why}", q(&name), q(&type_text)))?;
            address = base;
            array = Some(dims);
        }
        let kep_name = kep_note_type_name(code.unwrap_or(-1));
        dtype = d;
        match note {
            Some(KepTypeNote::Widened) => warn(format!(
                "tag {}: KEPServerEX {kep_name} imported as {} (the {driver} driver reads no 8-bit dtype); verify",
                q(&name),
                dtype.as_str()
            )),
            Some(KepTypeNote::NotRead) => {
                warn(format!(
                    "tag {}: KEPServerEX {kep_name} ({}) is not read by the {driver} driver; imported disabled",
                    q(&name),
                    dtype.as_str()
                ));
                enabled = false;
            }
            None => {}
        }
    }
    if let Some(v) = row.get(ENABLED_COLUMN) {
        if !v.trim().is_empty() {
            enabled = enabled && flag(v, "Enabled")?;
        }
    }

    let access = norm(get("Client Access"));
    if matches!(access.as_str(), "r/w" | "rw" | "read/write" | "readwrite" | "read write") {
        warn(format!(
            "tag {}: Client Access {} imported as read-only (opentag never writes from an import, RFC 0002)",
            q(&name),
            q(get("Client Access"))
        ));
    } else if !matches!(access.as_str(), "" | "ro" | "r" | "read only" | "readonly") {
        warn(format!("tag {}: unknown Client Access {}; imported as read-only", q(&name), q(get("Client Access"))));
    }

    let scan_text = get("Scan Rate").trim();
    let mut scan_ms: Option<i64> = None;
    if !scan_text.is_empty() {
        let f: f64 = scan_text
            .parse()
            .map_err(|_| format!("tag {}: Scan Rate {} is not a number of milliseconds", q(&name), q(scan_text)))?;
        if !f.is_finite() {
            return Err(format!("tag {}: Scan Rate {} is not a number of milliseconds", q(&name), q(scan_text)));
        }
        let v = f.trunc() as i64;
        if v < 0 {
            return Err(format!("tag {}: negative Scan Rate {}", q(&name), q(scan_text)));
        }
        scan_ms = Some(v).filter(|v| *v != 0);
    }

    let scaling = norm(get("Scaling"));
    let kind = match scaling.as_str() {
        "" | "none" => None,
        "linear" => Some(ScaleType::Linear),
        "square root" | "sqrt" => Some(ScaleType::Sqrt),
        _ => {
            return Err(format!("tag {}: unknown Scaling {} (None, Linear, Square Root)", q(&name), q(get("Scaling"))))
        }
    };
    let mut scale: Option<Box<Scale>> = None;
    if let Some(kind) = kind {
        let units = get("Eng Units").trim().to_string();
        let d = Scale::default();
        // D-780; Double, KEPServerEX's default, is what a scale gives anyway
        let type_text = get("Scaled Data Type").trim().to_string();
        let ntype = norm(&type_text);
        let scaled =
            match KEP_TYPES.iter().find(|(n, _)| *n == ntype).and_then(|(_, c)| kep_code_dtype(*c, "simulator")) {
                _ if ntype.is_empty() => None,
                Some((DType::Float64, _)) => None,
                Some((t, _)) if t.is_number() && dtype.is_number() => Some(t),
                _ => {
                    warn(format!("tag {}: Scaled Data Type {} is not used; Double is", q(&name), q(&type_text)));
                    None
                }
            };
        let s = Scale {
            kind,
            raw_lo: number(get("Raw Low"), "Raw Low", d.raw_lo)?,
            raw_hi: number(get("Raw High"), "Raw High", d.raw_hi)?,
            eng_lo: number(get("Scaled Low"), "Scaled Low", d.eng_lo)?,
            eng_hi: number(get("Scaled High"), "Scaled High", d.eng_hi)?,
            clamp_lo: flag(get("Clamp Low"), "Clamp Low")?,
            clamp_hi: flag(get("Clamp High"), "Clamp High")?,
            negate: flag(get("Negate Value"), "Negate Value")?,
            units: Some(units).filter(|u| !u.is_empty()),
            dtype: scaled,
        };
        if s.raw_hi == s.raw_lo {
            warn(format!("tag {}: scaling Raw High equals Raw Low; every read will be bad_decode", q(&name)));
        }
        scale = Some(Box::new(s));
    }

    let description = get("Description").trim().to_string();
    let tag = Tag {
        name: name.clone(),
        address: address.clone(),
        dtype,
        scan_ms,
        scale,
        enabled,
        description: Some(description).filter(|d| !d.is_empty()),
        write: None,
        array,
    };
    if let Some(reason) = check(driver, &tag) {
        warn(format!("tag {}: address {} is not valid for driver {driver}: {reason}", q(&name), q(&address)));
    }
    Ok(tag)
}

/// CSV records with the 1-based number of the first physical line of each. Quoted fields may hold line breaks, `""` is
/// a quote, `\r\n`, `\n` and `\r` end a record.
type Records = Vec<(usize, Vec<String>)>;

fn records(text: &str) -> Result<Records, (usize, String)> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    let mut fields: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut after_quote = false; // a closing quote was just read
    let mut line = 1usize; // physical line being read
    let mut start_line = 1usize;
    let mut started = false; // anything read in this record
    while let Some(c) = chars.next() {
        if in_quotes {
            match c {
                '"' => {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        field.push('"');
                    } else {
                        in_quotes = false;
                        after_quote = true;
                    }
                }
                '\r' => {
                    field.push('\r');
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                        field.push('\n');
                    }
                    line += 1;
                }
                '\n' => {
                    line += 1;
                    field.push('\n');
                }
                other => field.push(other),
            }
            continue;
        }
        match c {
            '"' if field.is_empty() && !after_quote => {
                in_quotes = true;
                started = true;
            }
            ',' => {
                fields.push(std::mem::take(&mut field));
                after_quote = false;
                started = true;
            }
            '\r' | '\n' => {
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                if started || !field.is_empty() || !fields.is_empty() {
                    fields.push(std::mem::take(&mut field));
                    out.push((start_line, std::mem::take(&mut fields)));
                } else {
                    out.push((start_line, Vec::new())); // a blank line
                }
                line += 1;
                start_line = line;
                after_quote = false;
                started = false;
            }
            other => {
                if after_quote {
                    // text after a closing quote is kept as part of the field, not refused
                    after_quote = false;
                }
                field.push(other);
                started = true;
            }
        }
    }
    // an unterminated quote runs to the end of the data
    if in_quotes || started || !field.is_empty() || !fields.is_empty() {
        fields.push(field);
        out.push((start_line, fields));
    }
    Ok(out)
}

fn header(fields: &[String], errors: &mut Vec<RowError>, line: usize) -> Option<Vec<&'static str>> {
    let all: Vec<&'static str> = COLUMNS.iter().copied().chain([ENABLED_COLUMN]).collect();
    let head: Vec<&'static str> =
        fields.iter().map(|f| all.iter().copied().find(|c| norm(c) == norm(f)).unwrap_or("")).collect();
    let missing: Vec<&str> = REQUIRED.iter().copied().filter(|c| !head.contains(c)).collect();
    if !missing.is_empty() {
        errors.push(RowError { line, message: format!("header lacks required column(s): {}", missing.join(", ")) });
        return None;
    }
    let mut dupes: Vec<&str> =
        head.iter().copied().filter(|c| !c.is_empty() && head.iter().filter(|h| *h == c).count() > 1).collect();
    dupes.sort_unstable();
    dupes.dedup();
    if !dupes.is_empty() {
        errors.push(RowError { line, message: format!("header repeats column(s): {}", dupes.join(", ")) });
        return None;
    }
    Some(head)
}

/// Parse CSV text for `driver`. Never fails as a whole: see [`Reading::errors`].
pub fn parse_kep_csv(text: &str, driver: &str, default_dtype: Option<&str>, check: AddressCheck<'_>) -> Reading {
    let mut out = Reading::default();
    if !KNOWN_DRIVERS.contains(&driver) {
        out.errors.push(RowError {
            line: 0,
            message: format!("unknown driver {} (one of: {})", q(driver), KNOWN_DRIVERS.join(", ")),
        });
        return out;
    }
    let default = match default_dtype {
        None => None,
        Some(d) => match DType::parse(d) {
            Some(d) => Some(d),
            None => {
                out.errors.push(RowError {
                    line: 0,
                    message: format!(
                        "unknown default type {} (one of: {})",
                        q(d),
                        DType::ALL.map(|d| d.as_str()).join(", ")
                    ),
                });
                return out;
            }
        },
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let recs = match records(text) {
        Ok(r) => r,
        Err((line, msg)) => {
            out.errors.push(RowError { line, message: format!("not valid CSV: {msg}") });
            return out;
        }
    };
    let mut head: Option<Vec<&'static str>> = None;
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (line, fields) in recs {
        if fields.iter().all(|f| f.trim().is_empty()) {
            continue;
        }
        let Some(h) = &head else {
            match header(&fields, &mut out.errors, line) {
                Some(h) => head = Some(h),
                None => return out,
            }
            continue;
        };
        if fields.len() > h.len() && fields[h.len()..].iter().any(|f| !f.trim().is_empty()) {
            out.errors.push(RowError { line, message: format!("{} fields, the header has {}", fields.len(), h.len()) });
            continue;
        }
        let mut row: HashMap<&str, String> = HashMap::new();
        for (i, col) in h.iter().enumerate() {
            if !col.is_empty() {
                row.insert(col, fields.get(i).cloned().unwrap_or_default());
            }
        }
        match row_to_tag(&row, line, driver, default, &mut out.warnings, check) {
            Err(message) => out.errors.push(RowError { line, message }),
            Ok(tag) => {
                if let Some(first) = seen.get(&tag.name) {
                    out.errors.push(RowError {
                        line,
                        message: format!("duplicate Tag Name {} (first on line {first})", q(&tag.name)),
                    });
                    continue;
                }
                seen.insert(tag.name.clone(), line);
                out.tags.push(tag);
            }
        }
    }
    if head.is_none() && out.errors.is_empty() {
        out.errors.push(RowError { line: 1, message: "empty file: no header line".into() });
    }
    out
}

// --- write ----------------------------------------------------------------------------------

/// The shortest text that reads back as the same float; whole numbers without `.0`.
fn num(x: f64) -> String {
    if x.is_finite() && x == x.trunc() && x.abs() < 1e15 {
        format!("{}", x as i64)
    } else {
        format!("{x:?}")
    }
}

fn row(tag: &Tag, with_enabled: bool) -> Vec<String> {
    let s = tag.scale.as_ref();
    let flag = |b: bool| if b { "1" } else { "0" }.to_string();
    let mut r = vec![
        tag.name.clone(),
        match &tag.array {
            Some(dims) => address_with_dims(&tag.address, dims),
            None => tag.address.clone(),
        },
        match tag.array {
            Some(_) => format!("{} Array", dtype_to_kep(tag.dtype)),
            None => dtype_to_kep(tag.dtype).to_string(),
        },
        "1".into(),
        "RO".into(),
        tag.scan_ms.filter(|m| *m != 0).map(|m| m.to_string()).unwrap_or_default(),
        s.map_or("", |s| if s.kind == ScaleType::Linear { "Linear" } else { "Square Root" }).to_string(),
        s.map(|s| num(s.raw_lo)).unwrap_or_default(),
        s.map(|s| num(s.raw_hi)).unwrap_or_default(),
        s.map(|s| num(s.eng_lo)).unwrap_or_default(),
        s.map(|s| num(s.eng_hi)).unwrap_or_default(),
        s.map(|s| dtype_to_kep(s.dtype.unwrap_or(DType::Float64)).to_string()).unwrap_or_default(),
        s.map(|s| flag(s.clamp_lo)).unwrap_or_default(),
        s.map(|s| flag(s.clamp_hi)).unwrap_or_default(),
        s.and_then(|s| s.units.clone()).unwrap_or_default(),
        tag.description.clone().unwrap_or_default(),
        s.map(|s| flag(s.negate)).unwrap_or_default(),
    ];
    if with_enabled {
        r.push(flag(tag.enabled));
    }
    r
}

/// The CSV text (UTF-8, CRLF, no BOM).
pub fn render_kep_csv(tags: &[Tag]) -> String {
    let with_enabled = tags.iter().any(|t| !t.enabled);
    let mut head: Vec<&str> = COLUMNS.to_vec();
    if with_enabled {
        head.push(ENABLED_COLUMN);
    }
    let mut out = format!("{}\r\n", head.iter().map(|c| csv_field(c)).collect::<Vec<_>>().join(","));
    for tag in tags {
        out.push_str(&row(tag, with_enabled).iter().map(|c| csv_field(c)).collect::<Vec<_>>().join(","));
        out.push_str("\r\n");
    }
    out
}

/// A tag as the JSON tag list of `tags import` writes it: required fields, and the others only when they
/// differ from their defaults.
pub fn tag_json_without_defaults(tag: &Tag) -> serde_json::Value {
    use serde_json::{json, Map, Value};
    let mut o = Map::new();
    o.insert("name".into(), json!(tag.name));
    o.insert("address".into(), json!(tag.address));
    o.insert("dtype".into(), json!(tag.dtype.as_str()));
    if let Some(dims) = &tag.array {
        o.insert("array".into(), json!(dims));
    }
    if let Some(ms) = tag.scan_ms {
        o.insert("scan_ms".into(), json!(ms));
    }
    if let Some(s) = &tag.scale {
        let d = Scale::default();
        let mut so = Map::new();
        if s.kind != d.kind {
            so.insert("type".into(), json!("sqrt"));
        }
        for (k, v, dv) in [
            ("raw_lo", s.raw_lo, d.raw_lo),
            ("raw_hi", s.raw_hi, d.raw_hi),
            ("eng_lo", s.eng_lo, d.eng_lo),
            ("eng_hi", s.eng_hi, d.eng_hi),
        ] {
            if v != dv {
                so.insert(k.into(), json!(v));
            }
        }
        for (k, v) in [("clamp_lo", s.clamp_lo), ("clamp_hi", s.clamp_hi), ("negate", s.negate)] {
            if v {
                so.insert(k.into(), json!(true));
            }
        }
        if let Some(u) = &s.units {
            so.insert("units".into(), json!(u));
        }
        if let Some(d) = s.dtype {
            so.insert("dtype".into(), json!(d.as_str()));
        }
        o.insert("scale".into(), Value::Object(so));
    }
    if !tag.enabled {
        o.insert("enabled".into(), json!(false));
    }
    if let Some(d) = &tag.description {
        o.insert("description".into(), json!(d));
    }
    Value::Object(o)
}
