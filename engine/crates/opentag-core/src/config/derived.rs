//! Derived tags (docs/spec/derived-tags.md, RFC 0006 §9.4): the `derived` list of a project v2.
//!
//! This module is **schema and validation only**. The evaluation (the plain-expression path and the QuickJS path) is
//! `opentag-streams::derived`, because it needs the script engine; what it cannot know here (whether an expression
//! parses) it reports when the engine is built, never at load. What a load can decide without evaluating anything is
//! decided here: names, the shape of each kind, that the inputs exist, that no virtual device is a real one, and that
//! the graph is a DAG no deeper than [`MAX_DEPTH`].
//!
//! A derived tag lives on a **virtual device** `Channel/Device` of the tag store; [`virtual_channels`] gives the
//! consumers (MQTT, OPC UA, the REST values routes) the same `Channel` / `Device` / `Tag` model as for a PLC, so none of
//! them has a second code path. The device has the driver name [`DRIVER`], which no driver registers: it is never polled.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::models::{name_rule_problems, underscore_names, Channel, DType, Device, Tag};

/// The `driver` of a virtual device (never registered, never polled).
pub const DRIVER: &str = "derived";
/// The longest chain of derived tags above a PLC tag.
pub const MAX_DEPTH: usize = 8;
pub const MAX_DERIVED: usize = 10_000;
pub const MAX_INPUTS: usize = 64;
pub const MAX_EXPRESSION_BYTES: usize = 4 * 1024;
pub const MAX_SCRIPT_BYTES: usize = 64 * 1024;
const MIN_INTERVAL_MS: i64 = 50;
const MAX_INTERVAL_MS: i64 = 86_400_000;
/// The default period of an `interval` trigger, and of a totalizer or a window without a trigger.
pub const DEFAULT_INTERVAL_MS: i64 = 1000;
/// The shortest and the longest time window (D-570).
pub const MIN_WINDOW_MS: i64 = 1000;
pub const MAX_WINDOW_MS: i64 = 7 * 86_400_000;
/// A sliding window keeps one sample per evaluation: at most this many per tag (`window_ms / every_ms`)...
pub const MAX_WINDOW_SAMPLES: i64 = 10_000;
/// ...and this many over all the sliding windows of a node (16 bytes a sample: 16 MB at most).
pub const MAX_NODE_WINDOW_SAMPLES: i64 = 1_000_000;
/// The windows that are kept across a restart hold at most this many samples together (D-774): their file is written as a whole,
/// and with this many it has about 3 MB.
pub const MAX_KEPT_WINDOW_SAMPLES: i64 = 100_000;
const DAY_MS: i64 = 86_400_000;

/// Words an input cannot be named, because the expression language uses them.
const RESERVED: &[&str] = &[
    "true",
    "false",
    "null",
    "undefined",
    "NaN",
    "Infinity",
    "ctx",
    "var",
    "let",
    "const",
    "function",
    "return",
    "if",
    "else",
    "for",
    "while",
    "do",
    "new",
    "this",
    "typeof",
    "in",
    "of",
    "delete",
    "void",
    "class",
    "async",
    "await",
    "yield",
    "switch",
    "case",
    "break",
    "continue",
    "throw",
    "try",
    "catch",
    "finally",
    "import",
    "export",
    "default",
    "with",
    "super",
    "enum",
    "eval",
    "arguments",
];

fn d_true() -> bool {
    true
}

/// The `derived` section of the node settings: where totalizers keep their totals (D-571) and windows their samples (D-774).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DerivedNodeCfg {
    /// The state file; unset: `derived-state.json` next to the outbox (`saf.path`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_file: Option<String>,
    /// How often the totals are written. A crash of the node loses at most this much accumulation.
    #[serde(default = "d_persist_interval")]
    pub persist_interval_s: u64,
    /// How often the samples of the windows that persist are written. A crash loses at most this much of them, or longer when
    /// they are many (`opentag_streams::derived::window_file`).
    #[serde(default = "d_window_persist_interval")]
    pub window_persist_interval_s: u64,
}

pub const DEFAULT_PERSIST_INTERVAL_S: u64 = 10;
pub const DEFAULT_WINDOW_PERSIST_INTERVAL_S: u64 = 60;

fn d_window_persist_interval() -> u64 {
    DEFAULT_WINDOW_PERSIST_INTERVAL_S
}

fn d_persist_interval() -> u64 {
    DEFAULT_PERSIST_INTERVAL_S
}

impl Default for DerivedNodeCfg {
    fn default() -> Self {
        Self {
            state_file: None,
            persist_interval_s: DEFAULT_PERSIST_INTERVAL_S,
            window_persist_interval_s: DEFAULT_WINDOW_PERSIST_INTERVAL_S,
        }
    }
}

impl DerivedNodeCfg {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.state_file.as_deref().is_some_and(|p| p.trim().is_empty()) {
            return Err("derived.state_file: must not be empty".into());
        }
        if !(1..=3600).contains(&self.persist_interval_s) {
            return Err(format!("derived.persist_interval_s: {} is not between 1 and 3600", self.persist_interval_s));
        }
        if !(10..=3600).contains(&self.window_persist_interval_s) {
            return Err(format!(
                "derived.window_persist_interval_s: {} is not between 10 and 3600",
                self.window_persist_interval_s
            ));
        }
        Ok(())
    }

    /// The file, relative paths resolving from the working directory as `saf.path` does.
    pub fn file(&self, saf_path: &str) -> std::path::PathBuf {
        match &self.state_file {
            Some(p) => p.into(),
            None => std::path::Path::new(saf_path).with_file_name("derived-state.json"),
        }
    }

    /// The file with the samples of the windows: beside the state file and named after it (`derived-state.windows.json`).
    pub fn window_file(&self, saf_path: &str) -> std::path::PathBuf {
        self.file(saf_path).with_extension("windows.json")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DerivedKind {
    #[default]
    Expression,
    Script,
    Totalizer,
    /// An aggregate of one input over a time window (D-570).
    Window,
}

/// What a window tag computes over the good samples of its window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowAgg {
    Avg,
    Min,
    Max,
    Sum,
    /// How many good samples the window holds.
    Count,
    /// The change of the input from the oldest to the newest good sample of the window, per `per`.
    Rate,
}

impl WindowAgg {
    pub fn as_str(self) -> &'static str {
        match self {
            WindowAgg::Avg => "avg",
            WindowAgg::Min => "min",
            WindowAgg::Max => "max",
            WindowAgg::Sum => "sum",
            WindowAgg::Count => "count",
            WindowAgg::Rate => "rate",
        }
    }
}

/// How the window moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowMode {
    /// The last `window_ms` before now, recomputed at every evaluation.
    #[default]
    Sliding,
    /// Consecutive windows of `window_ms`; the output is the last window that ended.
    Tumbling,
}

/// Where the windows of a tumbling window begin (D-774).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowAlign {
    /// At the first evaluation of the tag.
    #[default]
    Start,
    /// At round times of the clock in the tag's `time_zone`: on the hour, at midnight, on Monday.
    Clock,
}

fn is_start(a: &WindowAlign) -> bool {
    *a == WindowAlign::Start
}

fn is_sliding(m: &WindowMode) -> bool {
    *m == WindowMode::Sliding
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityMode {
    /// The worst input quality; the expression is not evaluated when an input is not good.
    #[default]
    Propagate,
    /// Evaluated whatever the inputs' quality; the expression asks `good(a)` / `quality(a)`.
    Expression,
}

/// The time unit of a totalizer's rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Per {
    Second,
    Minute,
    Hour,
    Day,
}

impl Per {
    pub fn seconds(self) -> f64 {
        match self {
            Per::Second => 1.0,
            Per::Minute => 60.0,
            Per::Hour => 3600.0,
            Per::Day => 86_400.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DerivedTrigger {
    OnChange,
    Interval { every_ms: i64 },
}

/// One derived tag (the project's `derived` list).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DerivedSpec {
    pub id: String,
    /// `Channel/Device/Tag` (the tag part may hold `.` groups).
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default = "d_true")]
    pub enabled: bool,
    pub dtype: DType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default)]
    pub kind: DerivedKind,
    /// `name -> tag path` (a project tag or another derived tag).
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    /// Totalizer: the input that is the rate, the unit of that rate and the optional reset input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per: Option<Per>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset: Option<String>,
    /// Keep the total of a totalizer (default true; D-571) or the samples of a window (default false; D-774) across restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persist: Option<bool>,
    /// Window: what is computed, over how long (`window_ms`), and how the window moves (D-570).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregate: Option<WindowAgg>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "is_sliding")]
    pub window_mode: WindowMode,
    /// Tumbling window: where the windows begin, and for `clock` in which time zone (IANA name; UTC when it is left out).
    #[serde(default, skip_serializing_if = "is_start")]
    pub window_align: WindowAlign,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
    #[serde(default, skip_serializing_if = "is_propagate")]
    pub quality: QualityMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<DerivedTrigger>,
}

fn is_propagate(q: &QualityMode) -> bool {
    *q == QualityMode::Propagate
}

impl DerivedSpec {
    /// `Channel/Device` and the tag name; `None` when the path does not have the three parts.
    pub fn split_path(&self) -> Option<(&str, &str, &str)> {
        split_tag_path(&self.path)
    }

    /// The virtual device id `Channel/Device`.
    pub fn device_id(&self) -> Option<String> {
        self.split_path().map(|(c, d, _)| format!("{c}/{d}"))
    }

    /// The trigger in force: the given one, else `interval` for a totalizer or a window and `on_change` for the rest.
    pub fn effective_trigger(&self) -> DerivedTrigger {
        self.trigger.unwrap_or(match self.kind {
            DerivedKind::Totalizer | DerivedKind::Window => DerivedTrigger::Interval { every_ms: DEFAULT_INTERVAL_MS },
            _ => DerivedTrigger::OnChange,
        })
    }

    /// Whether a totalizer keeps its total across restarts (the default).
    pub fn persists(&self) -> bool {
        self.kind == DerivedKind::Totalizer && self.persist.unwrap_or(true)
    }

    /// Whether a window keeps its samples across restarts (not unless it says so).
    pub fn keeps_window(&self) -> bool {
        self.kind == DerivedKind::Window && self.persist == Some(true)
    }

    /// The samples a sliding window of this tag can hold (0 for any other tag): `window_ms / every_ms`, rounded up.
    pub fn window_samples(&self) -> i64 {
        if self.kind != DerivedKind::Window || self.window_mode != WindowMode::Sliding {
            return 0;
        }
        let every = match self.effective_trigger() {
            DerivedTrigger::Interval { every_ms } => every_ms.max(1),
            DerivedTrigger::OnChange => DEFAULT_INTERVAL_MS,
        };
        let w = self.window_ms.unwrap_or(0);
        (w + every - 1) / every + 1
    }

    /// Every rule that needs only this tag. `at` is the prefix of an error (`derived[2] (flow-total)`).
    pub fn validate(&self, at: &str) -> Result<(), String> {
        let err = |field: &str, msg: &str| Err(format!("{at}.{field}: {msg}"));
        if !valid_id(&self.id) {
            return Err(format!("{at}.id: {:?} must be a slug of 1 to 40 characters [a-z0-9-]", self.id));
        }
        if self.split_path().is_none() {
            return err("path", "must be Channel/Device/Tag (three non-empty parts separated by '/')");
        }
        if let Some(d) = &self.description {
            if d.chars().count() > 512 || d.chars().any(|c| c.is_control()) {
                return err("description", "at most 512 printable characters");
            }
        }
        if let Some(u) = &self.unit {
            if u.chars().count() > 32 || u.chars().any(|c| c.is_control()) {
                return err("unit", "at most 32 printable characters");
            }
        }
        if self.inputs.len() > MAX_INPUTS {
            return err("inputs", &format!("at most {MAX_INPUTS} inputs"));
        }
        for (name, path) in &self.inputs {
            if !valid_identifier(name) || RESERVED.contains(&name.as_str()) {
                return err(
                    &format!("inputs.{name}"),
                    "an input name is an identifier [A-Za-z_][A-Za-z0-9_]{0,31} that is not a word of the language",
                );
            }
            if split_tag_path(path).is_none() {
                return err(&format!("inputs.{name}"), &format!("{path:?} is not a tag path Channel/Device/Tag"));
            }
        }
        if let Some(DerivedTrigger::Interval { every_ms }) = self.trigger {
            if !(MIN_INTERVAL_MS..=MAX_INTERVAL_MS).contains(&every_ms) {
                return err(
                    "trigger.every_ms",
                    &format!("{every_ms} is outside {MIN_INTERVAL_MS} to {MAX_INTERVAL_MS} ms"),
                );
            }
        }
        if matches!(self.dtype, DType::Bcd16 | DType::Bcd32 | DType::Date) {
            // D-470: these say how a device stores a value; a calculation gives a number, a bool or text
            return err(
                "dtype",
                &format!(
                    "a derived tag cannot be {}: use an integer or float dtype (or string for a date and time)",
                    self.dtype.as_str()
                ),
            );
        }
        match self.kind {
            DerivedKind::Expression => {
                let Some(e) = &self.expression else { return err("expression", "an expression tag needs one") };
                if e.trim().is_empty() || e.len() > MAX_EXPRESSION_BYTES {
                    return err("expression", &format!("1 to {MAX_EXPRESSION_BYTES} bytes"));
                }
                self.no_other(at, &["script", "rate", "per", "reset"])?;
            }
            DerivedKind::Script => {
                let Some(s) = &self.script else { return err("script", "a script tag needs one") };
                if s.trim().is_empty() || s.len() > MAX_SCRIPT_BYTES {
                    return err("script", &format!("1 to {MAX_SCRIPT_BYTES} bytes"));
                }
                self.no_other(at, &["expression", "rate", "per", "reset"])?;
            }
            DerivedKind::Totalizer => {
                let Some(rate) = &self.rate else { return err("rate", "a totalizer names the input that is its rate") };
                if !self.inputs.contains_key(rate) {
                    return err("rate", &format!("{rate:?} is not one of the inputs"));
                }
                if self.per.is_none() {
                    return err("per", "a totalizer needs the time unit of its rate (second, minute, hour, day)");
                }
                if let Some(reset) = &self.reset {
                    if !self.inputs.contains_key(reset) {
                        return err("reset", &format!("{reset:?} is not one of the inputs"));
                    }
                    if reset == rate {
                        return err("reset", "the reset input cannot be the rate input");
                    }
                }
                if !matches!(
                    self.dtype,
                    DType::Float32 | DType::Float64 | DType::Int32 | DType::Uint32 | DType::Int64 | DType::Uint64
                ) {
                    return err("dtype", "a totalizer is a float or a 32 or 64 bit integer");
                }
                self.no_other(at, &["expression", "script", "aggregate", "window_ms", "window_mode"])?;
            }
            DerivedKind::Window => {
                let Some(agg) = self.aggregate else {
                    return err("aggregate", "a window tag needs one: avg, min, max, sum, count or rate");
                };
                let Some(w) = self.window_ms else { return err("window_ms", "a window tag needs its window in ms") };
                if !(MIN_WINDOW_MS..=MAX_WINDOW_MS).contains(&w) {
                    return err("window_ms", &format!("{w} is outside {MIN_WINDOW_MS} to {MAX_WINDOW_MS} ms"));
                }
                if self.inputs.len() != 1 {
                    return err("inputs", "a window tag has exactly one input: the tag it aggregates");
                }
                if agg == WindowAgg::Rate && self.per.is_none() {
                    return err("per", "a rate needs the time unit of its result (second, minute, hour, day)");
                }
                if agg != WindowAgg::Rate && self.per.is_some() {
                    return err("per", "only the rate aggregate has a time unit");
                }
                match self.trigger {
                    Some(DerivedTrigger::OnChange) => {
                        return err(
                            "trigger",
                            "a window is evaluated on a timer (an on_change window would not age while the input stays still): use an interval trigger",
                        )
                    }
                    Some(DerivedTrigger::Interval { every_ms }) if every_ms > w => {
                        return err("trigger.every_ms", &format!("{every_ms} ms is longer than the window ({w} ms)"));
                    }
                    _ => {}
                }
                if self.quality != QualityMode::Propagate {
                    return err(
                        "quality",
                        "a window has its own quality rule (bad samples are left out; a window with no good sample is bad)",
                    );
                }
                if !matches!(
                    self.dtype,
                    DType::Int8
                        | DType::Uint8
                        | DType::Int16
                        | DType::Uint16
                        | DType::Int32
                        | DType::Uint32
                        | DType::Int64
                        | DType::Uint64
                        | DType::Float32
                        | DType::Float64
                ) {
                    return err("dtype", "a window tag is a number: an integer or a float dtype");
                }
                let samples = self.window_samples();
                if samples > MAX_WINDOW_SAMPLES {
                    return err(
                        "window_ms",
                        &format!(
                            "a sliding window of {w} ms every {} ms holds {samples} samples; at most {MAX_WINDOW_SAMPLES} (use a longer interval, a shorter window or a tumbling window)",
                            match self.effective_trigger() {
                                DerivedTrigger::Interval { every_ms } => every_ms,
                                DerivedTrigger::OnChange => DEFAULT_INTERVAL_MS,
                            }
                        ),
                    );
                }
                self.validate_alignment(at, w)?;
                self.no_other(at, &["expression", "script", "rate", "reset"])?;
            }
        }
        if !matches!(self.kind, DerivedKind::Totalizer | DerivedKind::Window) && self.persist.is_some() {
            return err("persist", "only a totalizer and a window can keep what they have across restarts");
        }
        if self.kind != DerivedKind::Window && (self.window_align != WindowAlign::Start || self.time_zone.is_some()) {
            return err("window_align", "window_align and time_zone belong to a window tag");
        }
        if self.kind != DerivedKind::Window
            && (self.aggregate.is_some() || self.window_ms.is_some() || self.window_mode != WindowMode::Sliding)
        {
            return err("window_ms", "aggregate, window_ms and window_mode belong to a window tag");
        }
        if self.kind != DerivedKind::Totalizer && self.kind != DerivedKind::Window && self.per.is_some() {
            return err("per", "only a totalizer and a window rate have a time unit");
        }
        if self.kind != DerivedKind::Totalizer && self.inputs.is_empty() {
            return err("inputs", "a derived tag needs at least one input");
        }
        Ok(())
    }

    /// A window that follows the clock begins at midnight or at an even part of a day, or on Monday (D-774).
    fn validate_alignment(&self, at: &str, window_ms: i64) -> Result<(), String> {
        let err = |field: &str, msg: &str| Err(format!("{at}.{field}: {msg}"));
        if self.window_align == WindowAlign::Start {
            return match self.time_zone {
                Some(_) => err("time_zone", "only a window that follows the clock has one: set window_align to clock"),
                None => Ok(()),
            };
        }
        if self.window_mode != WindowMode::Tumbling {
            return err("window_align", "a sliding window has no begin to align: use window_mode tumbling");
        }
        if window_ms != 7 * DAY_MS && DAY_MS % window_ms != 0 {
            return err(
                "window_ms",
                "a window that follows the clock divides a day evenly (1, 5, 10 or 15 minutes, 1, 2, 3, 4, 6, 8 or 12 hours, a day), or is 7 days long",
            );
        }
        if let Some(zone) = &self.time_zone {
            if !super::models::is_known_zone(zone) {
                return err("time_zone", &format!("{zone:?} is not an IANA time zone name like Europe/Berlin"));
            }
        }
        Ok(())
    }

    fn no_other(&self, at: &str, fields: &[&str]) -> Result<(), String> {
        for f in fields {
            let set = match *f {
                "expression" => self.expression.is_some(),
                "script" => self.script.is_some(),
                "rate" => self.rate.is_some(),
                "per" => self.per.is_some(),
                "reset" => self.reset.is_some(),
                "persist" => self.persist.is_some(),
                _ => false,
            };
            if set {
                return Err(format!("{at}.{f}: not used by a {:?} tag", self.kind).replace('"', ""));
            }
        }
        Ok(())
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 40 && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_identifier(s: &str) -> bool {
    let mut b = s.bytes();
    matches!(b.next(), Some(c) if c.is_ascii_alphabetic() || c == b'_')
        && s.len() <= 32
        && b.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// `Channel/Device/Tag` -> its three parts (the tag part may contain `/` only if the project's tag does).
pub fn split_tag_path(path: &str) -> Option<(&str, &str, &str)> {
    let mut it = path.splitn(3, '/');
    let (c, d, t) = (it.next()?, it.next()?, it.next()?);
    (!c.is_empty() && !d.is_empty() && !t.is_empty()).then_some((c, d, t))
}

/// The rules of the list alone (run with the project): each tag, unique ids and paths, the count, the graph.
pub fn validate_derived(list: &[DerivedSpec]) -> Result<(), String> {
    if list.len() > MAX_DERIVED {
        return Err(format!("derived: at most {MAX_DERIVED} derived tags per node (got {})", list.len()));
    }
    let mut ids = HashSet::new();
    let mut paths = HashSet::new();
    for (i, s) in list.iter().enumerate() {
        let at = format!("derived[{i}] ({})", s.id);
        s.validate(&at)?;
        if !ids.insert(s.id.as_str()) {
            return Err(format!("{at}.id: {:?} is used by another derived tag", s.id));
        }
        if !paths.insert(s.path.as_str()) {
            return Err(format!("{at}.path: {:?} is the path of another derived tag", s.path));
        }
    }
    let samples: i64 = list.iter().filter(|s| s.enabled).map(DerivedSpec::window_samples).sum();
    if samples > MAX_NODE_WINDOW_SAMPLES {
        return Err(format!(
            "derived: the sliding windows of this node would hold {samples} samples; at most {MAX_NODE_WINDOW_SAMPLES} (16 MB): use longer intervals, shorter windows or tumbling windows"
        ));
    }
    let kept: i64 = list.iter().filter(|s| s.enabled && s.keeps_window()).map(|s| s.window_samples().max(1)).sum();
    if kept > MAX_KEPT_WINDOW_SAMPLES {
        return Err(format!(
            "derived: the windows with persist would keep {kept} samples in their file; at most {MAX_KEPT_WINDOW_SAMPLES}: use longer intervals, shorter windows or tumbling windows, or keep fewer of them"
        ));
    }
    order(list).map(|_| ())
}

/// The tags in an order where every input comes before its users, and each tag's depth (0 = fed by PLC tags only).
/// A cycle or a depth above [`MAX_DEPTH`] is an error whose text names the tags.
pub fn order(list: &[DerivedSpec]) -> Result<Vec<(usize, usize)>, String> {
    let by_path: HashMap<&str, usize> = list.iter().enumerate().map(|(i, s)| (s.path.as_str(), i)).collect();
    let deps: Vec<Vec<usize>> = list
        .iter()
        .map(|s| {
            let mut v: Vec<usize> = s.inputs.values().filter_map(|p| by_path.get(p.as_str()).copied()).collect();
            v.sort_unstable();
            v.dedup();
            v
        })
        .collect();
    // 0 = new, 1 = on the stack, 2 = done
    let mut state = vec![0u8; list.len()];
    let mut depth = vec![0usize; list.len()];
    let mut out = Vec::with_capacity(list.len());
    for start in 0..list.len() {
        if state[start] != 0 {
            continue;
        }
        // iterative depth-first search: (node, next dependency to visit)
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        state[start] = 1;
        while let Some(&mut (n, ref mut next)) = stack.last_mut() {
            if let Some(&d) = deps[n].get(*next) {
                *next += 1;
                match state[d] {
                    0 => {
                        state[d] = 1;
                        stack.push((d, 0));
                    }
                    1 => {
                        let from = stack.iter().position(|(x, _)| *x == d).unwrap_or(0);
                        let mut names: Vec<&str> = stack[from..].iter().map(|(x, _)| list[*x].id.as_str()).collect();
                        names.push(list[d].id.as_str());
                        return Err(format!("derived tags form a cycle: {}", names.join(" -> ")));
                    }
                    _ => {}
                }
            } else {
                depth[n] = deps[n].iter().map(|d| depth[*d] + 1).max().unwrap_or(0);
                if depth[n] + 1 > MAX_DEPTH {
                    return Err(format!(
                        "derived tag {:?} is {} derived tags above a PLC tag; the limit is {MAX_DEPTH}",
                        list[n].id,
                        depth[n] + 1
                    ));
                }
                state[n] = 2;
                out.push((n, depth[n]));
                stack.pop();
            }
        }
    }
    Ok(out)
}

/// The tag paths of the project's enabled tags of enabled devices of enabled channels.
fn project_paths(channels: &[Channel]) -> HashSet<String> {
    let mut set = HashSet::new();
    for ch in channels.iter().filter(|c| c.enabled) {
        for dev in ch.devices.iter().filter(|d| d.enabled) {
            for t in dev.tags.iter().filter(|t| t.enabled) {
                set.insert(format!("{}/{}/{}", ch.name, dev.name, t.name));
            }
        }
    }
    set
}

/// The rules that need the project's devices: the virtual device is not a device of the project, names follow the
/// naming rules, an input exists, a path is not a project tag. Returns warnings.
pub fn check_derived(list: &[DerivedSpec], channels: &[Channel]) -> Result<Vec<String>, String> {
    let mut warnings = Vec::new();
    if list.is_empty() {
        return Ok(warnings);
    }
    let real: HashSet<String> =
        channels.iter().flat_map(|c| c.devices.iter().map(|d| format!("{}/{}", c.name, d.name))).collect();
    let tags = project_paths(channels);
    let derived: HashSet<&str> = list.iter().map(|s| s.path.as_str()).collect();
    // D-471: an input is one value; the array tags of the project, by path
    let mut arrays: std::collections::HashMap<String, Vec<u32>> = std::collections::HashMap::new();
    for d in channels.iter().flat_map(|c| c.devices.iter()) {
        for t in &d.tags {
            if let Ok(Some(dims)) = super::arrays::tag_dims(&d.driver, t) {
                arrays.insert(format!("{}/{}", d.id, t.name), dims);
            }
        }
    }
    for (i, s) in list.iter().enumerate() {
        let at = format!("derived[{i}] ({})", s.id);
        if let Some(dev) = s.device_id() {
            if real.contains(&dev) {
                return Err(format!(
                    "{at}.path: {dev:?} is a device of the project; a derived tag lives on a virtual device of its own (one writer per device)"
                ));
            }
        }
        if tags.contains(&s.path) {
            return Err(format!("{at}.path: {:?} is a tag of the project", s.path));
        }
        for (name, path) in &s.inputs {
            if !tags.contains(path) && !derived.contains(path.as_str()) {
                return Err(format!("{at}.inputs.{name}: {path:?} is not a tag of the project or a derived tag"));
            }
            if let Some(dims) = arrays.get(path.as_str()) {
                return Err(format!("{at}.inputs.{name}: {}", super::arrays::single_value_refusal(path, dims)));
            }
            if path == &s.path {
                return Err(format!("derived tags form a cycle: {} -> {}", s.id, s.id));
            }
        }
    }
    let synthetic = virtual_channels(list);
    let mut problems = underscore_names(&synthetic);
    problems.extend(name_rule_problems(&synthetic));
    if let Some(p) = problems.first() {
        return Err(format!(
            "derived: {p}{}",
            if problems.len() > 1 { format!(" (+{} more)", problems.len() - 1) } else { String::new() }
        ));
    }
    for ch in &synthetic {
        if super::models::reserved_word(&ch.name, &super::models::RESERVED_CHANNEL_NAMES).is_some() {
            return Err(format!("derived: the channel name {:?} is reserved for system tags", ch.name));
        }
    }
    let disabled = list.iter().filter(|s| !s.enabled).count();
    if disabled > 0 {
        warnings.push(format!("{disabled} derived tag(s) are disabled"));
    }
    Ok(warnings)
}

/// The virtual channels, devices and tags of the enabled derived tags in the same model as a PLC's, for every consumer
/// of `Channel`: MQTT, OPC UA, the REST values routes. A virtual device has [`DRIVER`], no host, and one tag per derived
/// tag whose `address` is the tag's `id`. A channel of the project with a virtual device is a channel of its own here
/// (the caller merges by name).
pub fn virtual_channels(list: &[DerivedSpec]) -> Vec<Channel> {
    let mut channels: BTreeMap<String, BTreeMap<String, Vec<Tag>>> = BTreeMap::new();
    for s in list.iter().filter(|s| s.enabled) {
        let Some((c, d, t)) = s.split_path() else { continue };
        let mut tag = Tag::new(t, &s.id, s.dtype);
        tag.description = s.description.clone();
        tag.scan_ms = None;
        channels.entry(c.to_string()).or_default().entry(d.to_string()).or_default().push(tag);
    }
    channels
        .into_iter()
        .map(|(c, devs)| Channel {
            name: c.clone(),
            enabled: true,
            description: None,
            devices: devs
                .into_iter()
                .map(|(d, tags)| {
                    let mut dev = Device::new(&format!("{c}/{d}"), &c, &d, DRIVER, "", 0, tags);
                    dev.scan_ms = 1000;
                    dev
                })
                .collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(v: serde_json::Value) -> DerivedSpec {
        serde_json::from_value(v).unwrap()
    }

    fn expr(id: &str, path: &str, inputs: &[(&str, &str)], e: &str) -> DerivedSpec {
        spec(json!({"id": id, "path": path, "dtype": "float64",
                    "inputs": inputs.iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<serde_json::Map<_, _>>(),
                    "expression": e}))
    }

    fn plant() -> Vec<Channel> {
        let tags = |names: &[&str]| names.iter().map(|n| Tag::new(n, "400001", DType::Float32)).collect::<Vec<_>>();
        vec![Channel {
            name: "Plant A".into(),
            enabled: true,
            description: None,
            devices: vec![Device::new(
                "Plant A/PLC1",
                "Plant A",
                "PLC1",
                "modbus_tcp",
                "192.0.2.1",
                502,
                tags(&["FLOW_1", "FLOW_2"]),
            )],
        }]
    }

    #[test]
    fn a_plain_expression_tag_is_valid_and_round_trips() {
        let s = expr(
            "flow-total",
            "Derived/Calc/FLOW_TOTAL",
            &[("a", "Plant A/PLC1/FLOW_1"), ("b", "Plant A/PLC1/FLOW_2")],
            "a + b",
        );
        validate_derived(std::slice::from_ref(&s)).unwrap();
        assert_eq!(check_derived(std::slice::from_ref(&s), &plant()).unwrap(), Vec::<String>::new());
        let back: DerivedSpec = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        assert_eq!(s.effective_trigger(), DerivedTrigger::OnChange);
        assert_eq!(s.device_id().as_deref(), Some("Derived/Calc"));
    }

    #[test]
    fn each_field_rule_has_a_text_that_says_where() {
        let ok = || expr("t1", "D/C/T", &[("a", "Plant A/PLC1/FLOW_1")], "a");
        let bad = |f: &dyn Fn(&mut DerivedSpec)| {
            let mut s = ok();
            f(&mut s);
            s.validate("derived[0] (t1)").unwrap_err()
        };
        assert!(bad(&|s| s.id = "Bad Id".into()).contains("derived[0] (t1).id"));
        assert!(bad(&|s| s.path = "only/two".into()).contains(".path: must be Channel/Device/Tag"));
        assert!(bad(&|s| s.expression = None).contains(".expression: an expression tag needs one"));
        assert!(bad(&|s| s.expression = Some("  ".into())).contains(".expression"));
        assert!(bad(&|s| s.script = Some("return 1".into())).contains(".script: not used"));
        assert!(bad(&|s| {
            s.inputs.insert("class".into(), "Plant A/PLC1/FLOW_2".into());
        })
        .contains("inputs.class"));
        assert!(bad(&|s| {
            s.inputs.insert("1x".into(), "Plant A/PLC1/FLOW_2".into());
        })
        .contains("inputs.1x"));
        assert!(bad(&|s| {
            s.inputs.insert("b".into(), "nonsense".into());
        })
        .contains("inputs.b"));
        assert!(bad(&|s| s.inputs.clear()).contains("at least one input"));
        assert!(bad(&|s| s.trigger = Some(DerivedTrigger::Interval { every_ms: 10 })).contains("trigger.every_ms"));
        assert!(bad(&|s| s.unit = Some("x".repeat(40))).contains(".unit"));
        let many: BTreeMap<String, String> =
            (0..65).map(|i| (format!("i{i}"), "Plant A/PLC1/FLOW_1".to_string())).collect();
        assert!(bad(&|s| s.inputs = many.clone()).contains("at most 64 inputs"));
    }

    #[test]
    fn a_totalizer_needs_its_rate_unit_and_inputs() {
        let t = |v: serde_json::Value| {
            let mut base = json!({"id": "tot", "path": "D/C/TOTAL", "dtype": "float64", "kind": "totalizer",
                                  "inputs": {"flow": "Plant A/PLC1/FLOW_1", "rst": "Plant A/PLC1/FLOW_2"}, "rate": "flow", "per": "hour"});
            base.as_object_mut().unwrap().extend(v.as_object().unwrap().clone());
            spec(base).validate("derived[0] (tot)")
        };
        assert!(t(json!({})).is_ok());
        assert!(t(json!({"reset": "rst"})).is_ok());
        assert!(t(json!({"rate": "nope"})).unwrap_err().contains(".rate"));
        assert!(t(json!({"reset": "flow"})).unwrap_err().contains(".reset"));
        assert!(t(json!({"reset": "nope"})).unwrap_err().contains(".reset"));
        assert!(t(json!({"dtype": "string"})).unwrap_err().contains(".dtype"));
        assert!(t(json!({"dtype": "int8"})).unwrap_err().contains("a totalizer is a float"));
        for d in ["bcd16", "bcd32", "date"] {
            let e = spec(json!({"id": "x", "path": "D/C/X", "dtype": d, "expression": "a", "inputs": {"a": "S/D/T"}}))
                .validate("derived[0]")
                .unwrap_err();
            assert!(e.contains(".dtype") && e.contains(&format!("cannot be {d}")), "{e}");
        }
        for d in ["int8", "uint8"] {
            spec(json!({"id": "x", "path": "D/C/X", "dtype": d, "expression": "a", "inputs": {"a": "S/D/T"}}))
                .validate("derived[0]")
                .unwrap();
        }
        assert!(t(json!({"expression": "1"})).unwrap_err().contains(".expression"));
        let mut s = spec(json!({"id": "tot", "path": "D/C/TOTAL", "dtype": "float64", "kind": "totalizer",
                                "inputs": {"flow": "Plant A/PLC1/FLOW_1"}, "rate": "flow", "per": "minute"}));
        assert_eq!(s.effective_trigger(), DerivedTrigger::Interval { every_ms: 1000 });
        s.per = None;
        assert!(s.validate("x").unwrap_err().contains(".per"));
    }

    #[test]
    fn a_window_tag_names_its_aggregate_window_and_one_input() {
        let w = |v: serde_json::Value| {
            let mut base = json!({"id": "w", "path": "D/C/W", "dtype": "float64", "kind": "window",
                                  "inputs": {"t": "Plant A/PLC1/FLOW_1"}, "aggregate": "avg", "window_ms": 60000});
            base.as_object_mut().unwrap().extend(v.as_object().unwrap().clone());
            spec(base).validate("derived[0] (w)")
        };
        assert!(w(json!({})).is_ok());
        assert!(w(json!({"window_mode": "tumbling"})).is_ok());
        assert!(w(json!({"trigger": {"kind": "interval", "every_ms": 500}})).is_ok());
        assert!(w(json!({"aggregate": null})).unwrap_err().contains(".aggregate"));
        assert!(w(json!({"window_ms": null})).unwrap_err().contains(".window_ms"));
        assert!(w(json!({"window_ms": 999})).unwrap_err().contains("outside 1000 to"));
        assert!(w(json!({"window_ms": 700_000_000})).unwrap_err().contains("outside"));
        assert!(w(json!({"inputs": {"a": "Plant A/PLC1/FLOW_1", "b": "Plant A/PLC1/FLOW_2"}}))
            .unwrap_err()
            .contains("exactly one input"));
        assert!(w(json!({"trigger": {"kind": "on_change"}})).unwrap_err().contains("evaluated on a timer"));
        assert!(w(json!({"trigger": {"kind": "interval", "every_ms": 70000}}))
            .unwrap_err()
            .contains("longer than the window"));
        assert!(w(json!({"quality": "expression"})).unwrap_err().contains("own quality rule"));
        for d in ["bool", "string", "bcd16", "date"] {
            assert!(w(json!({"dtype": d})).unwrap_err().contains(".dtype"), "{d}");
        }
        assert!(w(json!({"expression": "1"})).unwrap_err().contains(".expression"));
        // a rate has its unit, the others none
        assert!(w(json!({"aggregate": "rate"})).unwrap_err().contains(".per: a rate needs"));
        assert!(w(json!({"aggregate": "rate", "per": "minute"})).is_ok());
        assert!(w(json!({"per": "minute"})).unwrap_err().contains("only the rate aggregate"));
        // the sample cap of one sliding window: 1 day at 1 s is 86 401 samples
        assert!(w(json!({"window_ms": 86_400_000})).unwrap_err().contains("holds 86401 samples; at most 10000"));
        assert!(
            w(json!({"window_ms": 86_400_000, "window_mode": "tumbling"})).is_ok(),
            "a tumbling window holds no samples"
        );
        assert!(w(json!({"window_ms": 86_400_000, "trigger": {"kind": "interval", "every_ms": 10_000}})).is_ok());
        // the other kinds refuse the window fields
        let e =
            spec(json!({"id": "x", "path": "D/C/X", "dtype": "float64", "expression": "a", "inputs": {"a": "S/D/T"},
                            "window_ms": 1000}))
            .validate("d")
            .unwrap_err();
        assert!(e.contains("belong to a window tag"), "{e}");
        assert_eq!(
            spec(json!({"id": "w", "path": "D/C/W", "dtype": "float64", "kind": "window", "inputs": {"t": "S/D/T"},
                        "aggregate": "max", "window_ms": 5000}))
            .effective_trigger(),
            DerivedTrigger::Interval { every_ms: 1000 }
        );
    }

    #[test]
    fn the_sliding_windows_of_a_node_have_a_sample_budget() {
        let w = |i: usize| {
            spec(json!({"id": format!("w{i}"), "path": format!("D/C/W{i}"), "dtype": "float64", "kind": "window",
                        "inputs": {"t": "Plant A/PLC1/FLOW_1"}, "aggregate": "avg", "window_ms": 9_000_000,
                        "trigger": {"kind": "interval", "every_ms": 1000}}))
        };
        // 9 000 s at 1 s is 9 001 samples a tag: 111 of them fit in a million, 112 do not
        let ok: Vec<_> = (0..111).map(w).collect();
        validate_derived(&ok).unwrap();
        let too_many: Vec<_> = (0..112).map(w).collect();
        let e = validate_derived(&too_many).unwrap_err();
        assert!(e.contains("sliding windows of this node would hold 1008112 samples"), "{e}");
    }

    #[test]
    fn the_windows_that_are_kept_across_a_restart_have_a_smaller_budget_of_their_own() {
        // 10 000 samples each: eleven are fine in memory and too many for the file
        let list = |n: usize, persist: bool| -> Vec<DerivedSpec> {
            (0..n)
                .map(|i| {
                    let mut s = spec(json!({"id": format!("w{i}"), "path": format!("D/C/w{i}"), "dtype": "float64",
                        "kind": "window", "inputs": {"x": "P/D/x"}, "aggregate": "avg", "window_ms": 9_999_000}));
                    s.persist = persist.then_some(true);
                    s
                })
                .collect()
        };
        validate_derived(&list(11, false)).unwrap();
        validate_derived(&list(10, true)).unwrap();
        let e = validate_derived(&list(11, true)).unwrap_err();
        assert!(e.contains("with persist") && e.contains("100000"), "{e}");
    }

    #[test]
    fn a_window_that_follows_the_clock_is_tumbling_and_divides_a_day_or_is_a_week() {
        let w = |extra: serde_json::Value| {
            let mut v = json!({"id": "w", "path": "D/C/w", "dtype": "float64", "kind": "window", "inputs": {"x": "P/D/x"},
                "aggregate": "avg", "window_ms": 3_600_000, "window_mode": "tumbling", "window_align": "clock"});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            spec(v).validate("derived[0]")
        };
        w(json!({})).unwrap();
        w(json!({"time_zone": "Asia/Kolkata"})).unwrap();
        for ms in [60_000, 900_000, 28_800_000, 86_400_000, 604_800_000] {
            w(json!({"window_ms": ms})).unwrap();
        }
        for ms in [7_000 * 1000, 2 * 86_400_000, 5 * 3_600_000] {
            assert!(w(json!({"window_ms": ms})).unwrap_err().contains(".window_ms"), "{ms}");
        }
        assert!(w(json!({"window_mode": "sliding"})).unwrap_err().contains(".window_align"));
        assert!(w(json!({"time_zone": "Mars/Base"})).unwrap_err().contains("Mars/Base"));
        assert!(w(json!({"window_align": "start", "time_zone": "UTC"})).unwrap_err().contains(".time_zone"));
        let mut e = expr("e", "D/C/e", &[("a", "P/D/a")], "a");
        e.window_align = WindowAlign::Clock;
        assert!(e.validate("d").unwrap_err().contains("window_align"));
    }

    #[test]
    fn a_totalizer_may_opt_out_of_persistence_and_an_expression_may_not_ask_for_it() {
        let mut t = spec(json!({"id": "tot", "path": "D/C/T", "dtype": "float64", "kind": "totalizer",
                                "inputs": {"flow": "Plant A/PLC1/FLOW_1"}, "rate": "flow", "per": "hour"}));
        assert!(t.persists(), "persisted unless said otherwise");
        t.persist = Some(false);
        t.validate("d").unwrap();
        assert!(!t.persists());
        let text = serde_json::to_string(&t).unwrap();
        assert!(text.contains("\"persist\":false"), "{text}");
        let e = expr("a", "D/C/A", &[("x", "Plant A/PLC1/FLOW_1")], "x");
        assert!(!e.persists());
        let mut e2 = e.clone();
        e2.persist = Some(true);
        assert!(e2.validate("d").unwrap_err().contains("persist"));
    }

    #[test]
    fn unknown_fields_are_refused() {
        let e = serde_json::from_value::<DerivedSpec>(
            json!({"id": "a", "path": "D/C/T", "dtype": "float64", "expresion": "1"}),
        )
        .unwrap_err();
        assert!(e.to_string().contains("unknown field"), "{e}");
    }

    #[test]
    fn ids_and_paths_are_unique() {
        let a = expr("a", "D/C/A", &[("x", "Plant A/PLC1/FLOW_1")], "x");
        let mut b = a.clone();
        b.path = "D/C/B".into();
        assert!(validate_derived(&[a.clone(), b]).unwrap_err().contains("used by another"));
        let mut c = a.clone();
        c.id = "c".into();
        assert!(validate_derived(&[a, c]).unwrap_err().contains("path of another"));
    }

    #[test]
    fn a_cycle_is_a_load_error_that_names_it() {
        let a = expr("a", "D/C/A", &[("x", "D/C/B")], "x");
        let b = expr("b", "D/C/B", &[("x", "D/C/A")], "x");
        assert_eq!(validate_derived(&[a, b]).unwrap_err(), "derived tags form a cycle: a -> b -> a");
        // the tag naming itself
        let me = expr("me", "D/C/ME", &[("x", "D/C/ME")], "x");
        assert!(check_derived(&[me], &plant()).unwrap_err().contains("cycle: me -> me"));
        // a longer loop with a tail in front of it
        let t = expr("t", "D/C/T", &[("x", "Plant A/PLC1/FLOW_1")], "x");
        let p = expr("p", "D/C/P", &[("x", "D/C/T"), ("y", "D/C/R")], "x");
        let q = expr("q", "D/C/Q", &[("x", "D/C/P")], "x");
        let r = expr("r", "D/C/R", &[("x", "D/C/Q")], "x");
        assert_eq!(validate_derived(&[t, p, q, r]).unwrap_err(), "derived tags form a cycle: p -> r -> q -> p");
    }

    #[test]
    fn a_chain_of_eight_is_allowed_and_nine_is_not() {
        let chain = |n: usize| -> Vec<DerivedSpec> {
            (0..n)
                .map(|i| {
                    let input = if i == 0 { "Plant A/PLC1/FLOW_1".to_string() } else { format!("D/C/T{}", i - 1) };
                    expr(&format!("t{i}"), &format!("D/C/T{i}"), &[("x", &input)], "x")
                })
                .collect()
        };
        let ok = chain(8);
        validate_derived(&ok).unwrap();
        let order = order(&ok).unwrap();
        assert_eq!(order.iter().map(|(i, _)| *i).collect::<Vec<_>>(), (0..8).collect::<Vec<_>>(), "inputs first");
        assert_eq!(order.last().unwrap().1, 7);
        let err = validate_derived(&chain(9)).unwrap_err();
        assert!(err.contains("\"t8\" is 9 derived tags above a PLC tag; the limit is 8"), "{err}");
    }

    #[test]
    fn the_project_decides_the_rest() {
        let ch = plant();
        let bad = |s: DerivedSpec| check_derived(&[s], &ch).unwrap_err();
        assert!(bad(expr("a", "Plant A/PLC1/NEW", &[("x", "Plant A/PLC1/FLOW_1")], "x"))
            .contains("is a device of the project"));
        assert!(bad(expr("a", "D/C/T", &[("x", "Plant A/PLC1/NOPE")], "x")).contains("derived[0] (a).inputs.x"));
        assert!(bad(expr("a", "_D/C/T", &[("x", "Plant A/PLC1/FLOW_1")], "x")).contains("starts with '_'"));
        assert!(bad(expr("a", "D/C.x/T", &[("x", "Plant A/PLC1/FLOW_1")], "x")).contains("contains"));
        assert!(bad(expr("a", "_System/C/T", &[("x", "Plant A/PLC1/FLOW_1")], "x")).contains("_System"));
        // a new device under a project channel is fine
        let ok = expr("a", "Plant A/_x/T", &[("x", "Plant A/PLC1/FLOW_1")], "x");
        assert!(check_derived(&[ok], &ch).is_err(), "underscore");
        let ok = expr("a", "Plant A/Calc/T", &[("x", "Plant A/PLC1/FLOW_1")], "x");
        assert!(check_derived(&[ok], &ch).is_ok());
    }

    #[test]
    fn an_array_tag_is_not_an_input() {
        // D-471: by the address suffix or by the tag's own field
        let mut ch = plant();
        ch[0].devices[0].tags.push(Tag::new("ROW", "400010[4]", DType::Int16));
        ch[0].devices[0].tags.push(Tag { array: Some(vec![2, 3]), ..Tag::new("GRID", "400020", DType::Int16) });
        let e = check_derived(&[expr("a", "D/C/T", &[("x", "Plant A/PLC1/ROW")], "x")], &ch).unwrap_err();
        assert!(e.contains("inputs.x: Plant A/PLC1/ROW is an array [4]: this needs a tag with a single value"), "{e}");
        let e = check_derived(&[expr("a", "D/C/T", &[("x", "Plant A/PLC1/GRID")], "x")], &ch).unwrap_err();
        assert!(e.contains("is an array [2][3]"), "{e}");
        assert!(check_derived(&[expr("a", "D/C/T", &[("x", "Plant A/PLC1/FLOW_1")], "x")], &ch).is_ok());
    }

    #[test]
    fn virtual_channels_use_the_plc_model() {
        let a = expr("a", "Derived/Calc/Sum", &[("x", "Plant A/PLC1/FLOW_1")], "x");
        let b = expr("b", "Derived/Calc/Totals.Flow", &[("x", "Plant A/PLC1/FLOW_1")], "x");
        let mut c = expr("c", "Plant A/Calc2/Z", &[("x", "Plant A/PLC1/FLOW_1")], "x");
        let mut off = expr("off", "Derived/Calc/Off", &[("x", "Plant A/PLC1/FLOW_1")], "x");
        off.enabled = false;
        c.description = Some("zed".into());
        let v = virtual_channels(&[a, b, c, off]);
        assert_eq!(v.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["Derived", "Plant A"]);
        let d = &v[0].devices[0];
        assert_eq!((d.id.as_str(), d.driver.as_str(), d.tags.len()), ("Derived/Calc", DRIVER, 2));
        assert_eq!(d.tags.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["Sum", "Totals.Flow"]);
        assert_eq!(v[1].devices[0].tags[0].description.as_deref(), Some("zed"));
    }
}
