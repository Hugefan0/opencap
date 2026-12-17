//! Derived tags (docs/spec/derived-tags.md, RFC 0006 §9.4): tags computed from other tags of the node.
//!
//! - [`expr`]: the plain-expression path (no script context, microseconds);
//! - [`js`]: the QuickJS host (sandbox, limits, one dedicated thread);
//! - [`DerivedSet`]: the compiled tags in dependency order, the quality and timestamp rules, the totalizer, the
//!   coercion to the tag's `dtype` (pure: it reads values it is given and returns what to write);
//! - [`DerivedTask`]: the task that watches the tag store, evaluates what changed after each cycle and on a timer, and
//!   is the **one writer** of the virtual devices that hold the derived tags.
//!
//! A derived tag never reaches a PLC: this crate has no driver crate in its tree (`tests/no_write_path.rs`).

pub mod expr;
pub mod js;
pub mod state;
pub mod window;

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use opencap_core::config::derived::{
    order, split_tag_path, DerivedKind, DerivedSpec, DerivedTrigger, Per, QualityMode, WindowAgg, WindowMode,
    DEFAULT_INTERVAL_MS,
};
use opencap_core::config::streams::ScriptLimits;
use opencap_core::config::DType;
use opencap_core::store::{Change, DeviceWriter, TagLayout, TagStore};
use opencap_core::value::{Clock, Quality, TagValue, Value};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use self::expr::{Dv, Plain};
use self::js::{JsError, JsLimits, JsVal, ScriptHost, ScriptId, ScriptSpec, Source};

/// What one input of a derived tag looks like at the evaluation.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    pub value: Option<Value>,
    pub quality: Quality,
    pub ts: Option<DateTime<Utc>>,
}

impl Reading {
    /// Never read: `stale`, no value.
    pub fn never() -> Reading {
        Reading { value: None, quality: Quality::Stale, ts: None }
    }

    pub fn of(tv: &TagValue) -> Reading {
        Reading { value: tv.value.clone(), quality: tv.quality, ts: tv.source_ts }
    }
}

/// What an evaluation produced, ready for the tag store.
#[derive(Debug, Clone, PartialEq)]
pub struct Out {
    pub value: Option<Value>,
    pub quality: Quality,
    pub ts: Option<DateTime<Utc>>,
    /// Why an evaluation failed (the quality is then `bad_decode`).
    pub error: Option<String>,
}

impl Out {
    fn bad(quality: Quality, ts: Option<DateTime<Utc>>, error: Option<String>) -> Out {
        Out { value: None, quality, ts, error }
    }

    /// As the store takes it: a bad one keeps the last value there.
    pub fn to_tag_value(&self) -> TagValue {
        if self.quality == Quality::Good {
            TagValue::new(self.value.clone(), Quality::Good, self.ts)
        } else {
            TagValue::bad(self.quality, self.ts)
        }
    }
}

/// The order of the qualities for "the worst of the inputs" (docs/spec/derived-tags.md section 3).
fn rank(q: Quality) -> u8 {
    match q {
        Quality::Good => 0,
        Quality::Stale => 1,
        Quality::BadDecode => 2,
        Quality::BadConfig => 3,
        Quality::BadComm => 4,
    }
}

fn worst(readings: &[Reading]) -> Quality {
    readings
        .iter()
        .map(|r| if r.quality == Quality::Good && r.value.is_none() { Quality::Stale } else { r.quality })
        .max_by_key(|q| rank(*q))
        .unwrap_or(Quality::Good)
}

fn newest(readings: &[Reading]) -> Option<DateTime<Utc>> {
    readings.iter().filter_map(|r| r.ts).max()
}

// ------------------------------------------------------------------------------------------------- results

/// The value an evaluation returned, before it is made the tag's `dtype`.
#[derive(Debug, Clone, PartialEq)]
enum Res {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
}

fn num_text(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e21 {
        format!("{n:.0}")
    } else {
        n.to_string()
    }
}

/// Make `r` a value of `dtype`: a number is rounded half away from zero for an integer type and must fit it.
fn coerce(dtype: DType, r: &Res) -> Result<Value, String> {
    let finite = |n: f64| -> Result<f64, String> {
        if n.is_finite() {
            Ok(n)
        } else {
            Err(format!("the result is {}, not a finite number", num_text(n).to_lowercase()))
        }
    };
    let int = |lo: f64, hi: f64| -> Result<f64, String> {
        let n = match r {
            Res::Num(n) => finite(*n)?,
            Res::Bool(b) => f64::from(u8::from(*b)),
            Res::Str(_) => return Err("the result is text, not a number".into()),
            Res::Null => return Err("the expression gave no value".into()),
        };
        let rounded = if n.fract() == 0.0 { n } else { n.signum() * n.abs().round() };
        if rounded < lo || rounded > hi {
            return Err(format!("the result {} does not fit {}", num_text(n), dtype.as_str()));
        }
        Ok(rounded)
    };
    Ok(match dtype {
        DType::Bool => match r {
            Res::Bool(b) => Value::Bool(*b),
            Res::Num(n) if n.is_nan() => return Err("the result is nan, not a boolean".into()),
            Res::Num(n) => Value::Bool(*n != 0.0),
            Res::Str(_) => return Err("the result is text, not a boolean".into()),
            Res::Null => return Err("the expression gave no value".into()),
        },
        DType::Int8 => Value::Int(int(f64::from(i8::MIN), f64::from(i8::MAX))? as i64),
        DType::Uint8 => Value::Int(int(0.0, f64::from(u8::MAX))? as i64),
        // refused when the project is loaded (D-470); never a value here
        DType::Bcd16 | DType::Bcd32 | DType::Date => {
            return Err(format!("a derived tag cannot be {}", dtype.as_str()));
        }
        DType::Int16 => Value::Int(int(f64::from(i16::MIN), f64::from(i16::MAX))? as i64),
        DType::Uint16 => Value::Int(int(0.0, f64::from(u16::MAX))? as i64),
        DType::Int32 => Value::Int(int(f64::from(i32::MIN), f64::from(i32::MAX))? as i64),
        DType::Uint32 => Value::Int(int(0.0, f64::from(u32::MAX))? as i64),
        DType::Int64 => Value::Int(int(-9_223_372_036_854_775_808.0, 9_223_372_036_854_774_784.0)? as i64),
        DType::Uint64 => Value::from_u64(int(0.0, 18_446_744_073_709_549_568.0)? as u64),
        DType::Float32 => match r {
            Res::Num(n) => {
                let f = finite(*n)? as f32;
                if !f.is_finite() {
                    return Err(format!("the result {} does not fit float32", num_text(*n)));
                }
                Value::Float(f64::from(f))
            }
            Res::Bool(b) => Value::Float(f64::from(u8::from(*b))),
            Res::Str(_) => return Err("the result is text, not a number".into()),
            Res::Null => return Err("the expression gave no value".into()),
        },
        DType::Float64 => match r {
            Res::Num(n) => Value::Float(finite(*n)?),
            Res::Bool(b) => Value::Float(f64::from(u8::from(*b))),
            Res::Str(_) => return Err("the result is text, not a number".into()),
            Res::Null => return Err("the expression gave no value".into()),
        },
        DType::String => match r {
            Res::Str(s) => Value::Str(s.clone()),
            Res::Num(n) => Value::Str(num_text(*n)),
            Res::Bool(b) => Value::Str(b.to_string()),
            Res::Null => return Err("the expression gave no value".into()),
        },
    })
}

fn quality_named(name: &str) -> Result<Quality, String> {
    Ok(match name {
        "good" => Quality::Good,
        "stale" | "uncertain" => Quality::Stale,
        "bad" | "bad_comm" => Quality::BadComm,
        "bad_config" => Quality::BadConfig,
        "bad_decode" => Quality::BadDecode,
        other => {
            return Err(format!(
                "the script returned the quality {other:?}; use good, stale, bad_comm, bad_config or bad_decode"
            ))
        }
    })
}

// ------------------------------------------------------------------------------------------------- the set

/// The numbers of one tag (the API shows them).
#[derive(Default)]
pub struct TagStats {
    pub evaluations: AtomicU64,
    pub errors: AtomicU64,
    last_error: Mutex<Option<(DateTime<Utc>, String)>>,
    path: Mutex<&'static str>,
}

impl TagStats {
    pub fn last_error(&self) -> Option<(DateTime<Utc>, String)> {
        self.last_error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// `plain`, `script` or `totalizer`; empty when the tag could not be built.
    pub fn engine(&self) -> &'static str {
        *self.path.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fail(&self, at: DateTime<Utc>, message: String) -> bool {
        self.errors.fetch_add(1, Ordering::Relaxed);
        let mut g = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
        let log = g.as_ref().is_none_or(|(t, _)| at - *t >= chrono::Duration::seconds(60));
        *g = Some((at, message));
        log
    }
}

/// The running state of a totalizer; kept across a reload by the caller, and across a restart when the totalizer
/// persists (`state`, D-571).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TotState {
    pub total: f64,
    last_t: Option<DateTime<Utc>>,
    last_rate: Option<f64>,
    last_reset: bool,
    /// What the total is a total *of* (the rate input's path and its unit): a total is dropped when that changes.
    fp: String,
    /// Written to the state file.
    persist: bool,
    /// Read from the state file at start and not evaluated since (an opt-out of persistence drops it).
    from_file: bool,
}

pub type TotalStore = Arc<Mutex<HashMap<String, TotState>>>;

/// A window tag's samples and what they were taken for (a changed definition starts a new window).
pub struct WinEntry {
    fp: String,
    window: window::Window,
}

pub type WindowStore = Arc<Mutex<HashMap<String, WinEntry>>>;

/// The monotonic clock of the windows, in milliseconds from any fixed origin. A test injects its own.
pub type MonoClock = Arc<dyn Fn() -> i64 + Send + Sync>;

fn system_mono() -> MonoClock {
    let origin = std::time::Instant::now();
    Arc::new(move || i64::try_from(origin.elapsed().as_millis()).unwrap_or(i64::MAX))
}

/// What outlives one [`DerivedSet`]: the totals and the windows survive a reload of the configuration (the runtime
/// keeps this), the totals also a restart when they persist; the clock of the windows is injected.
#[derive(Clone)]
pub struct DerivedState {
    pub totals: TotalStore,
    pub windows: WindowStore,
    pub mono: MonoClock,
}

impl Default for DerivedState {
    fn default() -> Self {
        DerivedState { totals: Default::default(), windows: Default::default(), mono: system_mono() }
    }
}

enum Engine {
    Plain(Plain),
    Script(ScriptId),
    Totalizer { rate: usize, reset: Option<usize>, per: Per },
    Window { agg: WindowAgg, mode: WindowMode, span_ms: i64, period_ms: i64, per_s: f64 },
}

/// A tag that could not be built.
#[derive(Debug, Clone, PartialEq)]
pub struct BuildProblem {
    pub id: String,
    pub message: String,
}

struct Tag {
    spec: DerivedSpec,
    /// The inputs' paths, in `names` order.
    paths: Vec<String>,
    engine: Option<Engine>,
    stats: Arc<TagStats>,
    /// The `interval` period, when the trigger is one.
    every: Option<Duration>,
    /// What this tag's kept state (a total, a window) is for; see [`TotState`].
    fingerprint: String,
}

/// The tags in dependency order, with the script host they share.
pub struct DerivedSet {
    tags: Vec<Tag>,
    by_path: HashMap<String, usize>,
    host: Option<Arc<ScriptHost>>,
    state: DerivedState,
    problems: Vec<BuildProblem>,
}

/// What a tag's kept state is for: the input a total or a window reads and how it is read.
fn fingerprint_of(spec: &DerivedSpec, paths: &[String]) -> String {
    match spec.kind {
        DerivedKind::Totalizer => {
            let rate = spec.rate.as_deref().and_then(|r| spec.inputs.get(r)).map_or("", String::as_str);
            format!("rate={rate};per={}", spec.per.map_or("", |p| per_name(p)))
        }
        DerivedKind::Window => format!(
            "in={};agg={};mode={:?};window={};every={:?};per={}",
            paths.first().map_or("", String::as_str),
            spec.aggregate.map_or("", WindowAgg::as_str),
            spec.window_mode,
            spec.window_ms.unwrap_or(0),
            spec.effective_trigger(),
            spec.per.map_or("", |p| per_name(p)),
        ),
        _ => String::new(),
    }
}

/// What the total of the totalizer `spec` is a total of (the rate input's path and its unit): the key under which its state is
/// kept (see [`TotState`]); a reset of the total ([`state::reset_total`]) writes under the same key.
pub fn totalizer_fingerprint(spec: &DerivedSpec) -> String {
    fingerprint_of(spec, &[])
}

fn per_name(p: Per) -> &'static str {
    match p {
        Per::Second => "second",
        Per::Minute => "minute",
        Per::Hour => "hour",
        Per::Day => "day",
    }
}

/// A rebuilt set forgets the state of what the project no longer has (a deleted totalizer or window), and of a totalizer
/// that no longer persists when its total came from the state file: the user opted out, the old total is not theirs.
fn keep_state_of(specs: &[DerivedSpec], state: &DerivedState) {
    let ids = |kind: DerivedKind| -> std::collections::HashSet<&str> {
        specs.iter().filter(|s| s.kind == kind).map(|s| s.id.as_str()).collect()
    };
    let totalizers = ids(DerivedKind::Totalizer);
    let windows = ids(DerivedKind::Window);
    let no_persist: std::collections::HashSet<&str> =
        specs.iter().filter(|s| s.kind == DerivedKind::Totalizer && !s.persists()).map(|s| s.id.as_str()).collect();
    state
        .totals
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|id, st| totalizers.contains(id.as_str()) && !(st.from_file && no_persist.contains(id.as_str())));
    state.windows.lock().unwrap_or_else(|e| e.into_inner()).retain(|id, _| windows.contains(id.as_str()));
}

fn tag_seed(id: &str) -> u32 {
    id.bytes().fold(2_166_136_261u32, |h, b| (h ^ u32::from(b)).wrapping_mul(16_777_619))
}

impl DerivedSet {
    /// Compile `specs` (the enabled ones are run; a disabled one is only kept as a path so a user of it reads `stale`).
    /// `dtype_of(path)` is the dtype of an input tag, to keep a text input out of the plain path.
    pub fn build(
        specs: &[DerivedSpec],
        dtype_of: &dyn Fn(&str) -> Option<DType>,
        limits: &ScriptLimits,
        state: DerivedState,
    ) -> DerivedSet {
        let mut problems = Vec::new();
        let ordered = match order(specs) {
            Ok(o) => o,
            Err(e) => {
                // the loader refuses this; a caller that built a set from a draft gets every tag as a problem
                problems.extend(specs.iter().map(|s| BuildProblem { id: s.id.clone(), message: e.clone() }));
                return DerivedSet { tags: Vec::new(), by_path: HashMap::new(), host: None, state, problems };
            }
        };
        keep_state_of(specs, &state);
        let mut host: Option<Arc<ScriptHost>> = None;
        let mut tags: Vec<Tag> = Vec::new();
        let derived_dtype: HashMap<&str, DType> = specs.iter().map(|s| (s.path.as_str(), s.dtype)).collect();
        for (i, _) in ordered {
            let spec = &specs[i];
            if !spec.enabled {
                continue;
            }
            let names: Vec<String> = spec.inputs.keys().cloned().collect();
            let paths: Vec<String> = spec.inputs.values().cloned().collect();
            let stats = Arc::new(TagStats::default());
            let every = match spec.effective_trigger() {
                DerivedTrigger::Interval { every_ms } => Some(Duration::from_millis(every_ms as u64)),
                DerivedTrigger::OnChange => None,
            };
            let text_input = paths.iter().any(|p| {
                matches!(
                    dtype_of(p).or_else(|| derived_dtype.get(p.as_str()).copied()),
                    Some(DType::String | DType::Date) | None
                )
            });
            let built: Result<Engine, String> = match spec.kind {
                DerivedKind::Expression => {
                    let src = spec.expression.as_deref().unwrap_or_default();
                    let plain = (!text_input).then(|| expr::compile(src, &names)).flatten();
                    match plain {
                        Some(p) => Ok(Engine::Plain(p)),
                        None => script_engine(&mut host, limits, &names, Source::Expression(src.to_string()), &spec.id),
                    }
                }
                DerivedKind::Script => {
                    let src = spec.script.as_deref().unwrap_or_default();
                    script_engine(&mut host, limits, &names, Source::Body(src.to_string()), &spec.id)
                }
                DerivedKind::Totalizer => {
                    let idx = |n: &Option<String>| n.as_ref().and_then(|n| names.iter().position(|x| x == n));
                    match (idx(&spec.rate), spec.per) {
                        (Some(rate), Some(per)) => Ok(Engine::Totalizer { rate, reset: idx(&spec.reset), per }),
                        _ => Err("a totalizer needs its rate input and the unit of the rate".to_string()),
                    }
                }
                DerivedKind::Window => match (spec.aggregate, spec.window_ms, paths.first()) {
                    (Some(agg), Some(span_ms), Some(input)) => {
                        let numeric = !matches!(
                            dtype_of(input).or_else(|| derived_dtype.get(input.as_str()).copied()),
                            Some(DType::String | DType::Date)
                        );
                        if numeric {
                            Ok(Engine::Window {
                                agg,
                                mode: spec.window_mode,
                                span_ms,
                                period_ms: every.map_or(DEFAULT_INTERVAL_MS, |d| d.as_millis() as i64),
                                per_s: spec.per.map_or(1.0, Per::seconds),
                            })
                        } else {
                            Err(format!("a window aggregates numbers: {input} is text"))
                        }
                    }
                    _ => Err("a window tag needs its aggregate, its window and one input".to_string()),
                },
            };
            let engine = match built {
                Ok(e) => {
                    *stats.path.lock().unwrap_or_else(|e| e.into_inner()) = match &e {
                        Engine::Plain(_) => "plain",
                        Engine::Script(_) => "script",
                        Engine::Totalizer { .. } => "totalizer",
                        Engine::Window { .. } => "window",
                    };
                    Some(e)
                }
                Err(message) => {
                    stats.fail(Utc::now(), message.clone());
                    problems.push(BuildProblem { id: spec.id.clone(), message });
                    None
                }
            };
            let fingerprint = fingerprint_of(spec, &paths);
            tags.push(Tag { spec: spec.clone(), paths, engine, stats, every, fingerprint });
        }
        let by_path = tags.iter().enumerate().map(|(i, t)| (t.spec.path.clone(), i)).collect();
        DerivedSet { tags, by_path, host, state, problems }
    }

    pub fn problems(&self) -> &[BuildProblem] {
        &self.problems
    }

    pub fn len(&self) -> usize {
        self.tags.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tags.is_empty()
    }

    pub fn spec(&self, i: usize) -> &DerivedSpec {
        &self.tags[i].spec
    }

    pub fn stats(&self) -> Vec<(String, Arc<TagStats>)> {
        self.tags.iter().map(|t| (t.spec.id.clone(), t.stats.clone())).collect()
    }

    pub fn index_of_path(&self, path: &str) -> Option<usize> {
        self.by_path.get(path).copied()
    }

    /// Evaluate tag `i` with its inputs' readings (in the order of its `inputs`, sorted by name) at time `now`.
    pub async fn evaluate(&self, i: usize, inputs: &[Reading], now: DateTime<Utc>) -> Out {
        let t = &self.tags[i];
        t.stats.evaluations.fetch_add(1, Ordering::Relaxed);
        let out = self.run(t, inputs, now).await;
        if let Some(e) = &out.error {
            if t.stats.fail(now, e.clone()) {
                warn!(derived = %t.spec.id, error = %e, "derived.eval_failed");
            }
        }
        out
    }

    async fn run(&self, t: &Tag, inputs: &[Reading], now: DateTime<Utc>) -> Out {
        let Some(engine) = &t.engine else {
            let m = t.stats.last_error().map(|(_, m)| m);
            return Out::bad(Quality::BadConfig, None, m.or_else(|| Some("the tag could not be built".into())));
        };
        let ts = if t.every.is_some() || matches!(engine, Engine::Totalizer { .. } | Engine::Window { .. }) {
            Some(now)
        } else {
            newest(inputs)
        };
        if let Engine::Window { agg, mode, span_ms, period_ms, per_s } = engine {
            return self.windowed(t, &inputs[0], (*agg, *mode, *span_ms, *period_ms, *per_s), ts);
        }
        let worst = worst(inputs);
        if t.spec.quality == QualityMode::Propagate && worst != Quality::Good {
            if let Engine::Totalizer { .. } = engine {
                // the time of a bad period is not integrated: restart from the next good evaluation
                let mut g = self.state.totals.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(s) = g.get_mut(&t.spec.id) {
                    s.last_t = None;
                    s.last_rate = None;
                }
            }
            return Out::bad(worst, ts, None);
        }
        let result: Result<(Res, Option<Quality>), String> = match engine {
            Engine::Plain(p) => {
                let vals: Vec<Dv> = inputs.iter().map(plain_arg).collect();
                p.eval(&vals).map(|d| (dv_res(d), None))
            }
            Engine::Script(id) => {
                let args: Vec<JsVal> = inputs.iter().map(js_arg).collect();
                let host = self.host.as_ref().expect("a script tag has a host");
                match host.call(*id, now.timestamp_millis(), args).await {
                    Ok(o) => {
                        let q = o.quality.as_deref().map(quality_named).transpose();
                        match q {
                            Ok(q) => Ok((js_res(o.value), q)),
                            Err(e) => Err(e),
                        }
                    }
                    Err(JsError::Suspended) => {
                        return Out::bad(Quality::BadDecode, ts, Some(JsError::Suspended.to_string()))
                    }
                    Err(e) => Err(e.to_string()),
                }
            }
            Engine::Totalizer { rate, reset, per } => {
                self.totalize(t, inputs, *rate, *reset, *per, now).map(|n| (Res::Num(n), None))
            }
            Engine::Window { .. } => unreachable!("a window tag is evaluated above"),
        };
        match result {
            Ok((res, asked)) => match coerce(t.spec.dtype, &res) {
                Ok(v) => match asked {
                    Some(q) if q != Quality::Good => Out::bad(q, ts, None),
                    _ => Out { value: Some(v), quality: Quality::Good, ts, error: None },
                },
                Err(e) => Out::bad(Quality::BadDecode, ts, Some(e)),
            },
            Err(e) => Out::bad(Quality::BadDecode, ts, Some(e)),
        }
    }

    /// One evaluation of a window tag: sample the input at the monotonic time, ask the window.
    fn windowed(
        &self,
        t: &Tag,
        input: &Reading,
        (agg, mode, span_ms, period_ms, per_s): (WindowAgg, WindowMode, i64, i64, f64),
        ts: Option<DateTime<Utc>>,
    ) -> Out {
        let sample = match (&input.value, input.quality) {
            (Some(Value::Bool(b)), Quality::Good) => window::Sample::Good(f64::from(u8::from(*b))),
            (Some(Value::Str(_)), Quality::Good) => {
                return Out::bad(Quality::BadDecode, ts, Some("the input of a window has no numeric value".into()))
            }
            (Some(v), Quality::Good) => match v.as_f64().filter(|n| n.is_finite()) {
                Some(n) => window::Sample::Good(n),
                None => {
                    return Out::bad(Quality::BadDecode, ts, Some("the input of a window has no numeric value".into()))
                }
            },
            // a good reading with no value is a tag never read
            (None, Quality::Good) => window::Sample::Bad(Quality::Stale),
            (_, q) => window::Sample::Bad(q),
        };
        let now_ms = (self.state.mono)();
        let out = {
            let mut g = self.state.windows.lock().unwrap_or_else(|e| e.into_inner());
            let entry = g.entry(t.spec.id.clone()).or_insert_with(|| WinEntry {
                fp: t.fingerprint.clone(),
                window: window::Window::new(agg, mode, span_ms, period_ms, per_s),
            });
            if entry.fp != t.fingerprint {
                *entry = WinEntry {
                    fp: t.fingerprint.clone(),
                    window: window::Window::new(agg, mode, span_ms, period_ms, per_s),
                };
            }
            entry.window.push(now_ms, sample)
        };
        match out {
            window::WinOut::Value(n) => match coerce(t.spec.dtype, &Res::Num(n)) {
                Ok(v) => Out { value: Some(v), quality: Quality::Good, ts, error: None },
                Err(e) => Out::bad(Quality::BadDecode, ts, Some(e)),
            },
            window::WinOut::Bad(q) => Out::bad(q, ts, None),
        }
    }

    fn totalize(
        &self,
        t: &Tag,
        inputs: &[Reading],
        rate: usize,
        reset: Option<usize>,
        per: Per,
        now: DateTime<Utc>,
    ) -> Result<f64, String> {
        let rate_now = match plain_arg(&inputs[rate]) {
            Dv::Num(n) if n.is_finite() => n,
            Dv::Bool(b) => f64::from(u8::from(b)),
            _ => return Err("the rate input has no numeric value".into()),
        };
        let period = t.every.unwrap_or(Duration::from_millis(DEFAULT_INTERVAL_MS as u64));
        let mut g = self.state.totals.lock().unwrap_or_else(|e| e.into_inner());
        let s = g.entry(t.spec.id.clone()).or_default();
        if s.fp != t.fingerprint {
            if !s.fp.is_empty() {
                // the rate input or its unit was changed: the old total counted something else
                warn!(derived = %t.spec.id, was = %s.fp, now = %t.fingerprint, "derived.total_dropped");
            }
            *s = TotState { fp: t.fingerprint.clone(), ..Default::default() };
        }
        s.persist = t.spec.persists();
        s.from_file = false;
        let r = reset.is_some_and(|i| plain_arg(&inputs[i]).truthy());
        if r && !s.last_reset {
            s.total = 0.0;
        }
        s.last_reset = r;
        if let (Some(t0), Some(r0)) = (s.last_t, s.last_rate) {
            let dt = (now - t0).num_milliseconds() as f64 / 1000.0;
            // a gap of more than ten periods (the engine was stopped or starved) is not integrated
            if dt > 0.0 && dt <= 10.0 * period.as_secs_f64() {
                s.total += r0 * dt / per.seconds();
            }
        }
        s.last_t = Some(now);
        s.last_rate = Some(rate_now);
        Ok(s.total)
    }
}

fn script_engine(
    host: &mut Option<Arc<ScriptHost>>,
    limits: &ScriptLimits,
    names: &[String],
    source: Source,
    id: &str,
) -> Result<Engine, String> {
    let h = host.get_or_insert_with(|| Arc::new(ScriptHost::new(JsLimits::from(limits))));
    h.compile(ScriptSpec { inputs: names.to_vec(), source, seed: tag_seed(id) }).map(Engine::Script)
}

fn plain_arg(r: &Reading) -> Dv {
    match (&r.value, r.quality) {
        (Some(Value::Bool(b)), Quality::Good) => Dv::Bool(*b),
        (Some(v), Quality::Good) => Dv::Num(v.as_f64().unwrap_or(f64::NAN)),
        _ => Dv::Num(f64::NAN),
    }
}

fn js_arg(r: &Reading) -> JsVal {
    match (&r.value, r.quality) {
        (Some(Value::Bool(b)), Quality::Good) => JsVal::Bool(*b),
        (Some(Value::Str(s)), Quality::Good) => JsVal::Str(s.clone()),
        (Some(v), Quality::Good) => JsVal::Num(v.as_f64().unwrap_or(f64::NAN)),
        _ => JsVal::Num(f64::NAN),
    }
}

fn dv_res(d: Dv) -> Res {
    match d {
        Dv::Bool(b) => Res::Bool(b),
        Dv::Num(n) => Res::Num(n),
    }
}

fn js_res(v: JsVal) -> Res {
    match v {
        JsVal::Null => Res::Null,
        JsVal::Bool(b) => Res::Bool(b),
        JsVal::Num(n) => Res::Num(n),
        JsVal::Str(s) => Res::Str(s),
    }
}

// ------------------------------------------------------------------------------------------------- the task

/// What the API reads of the running tags.
#[derive(Clone, Default)]
pub struct DerivedShared {
    pub stats: Arc<Mutex<HashMap<String, Arc<TagStats>>>>,
    pub problems: Arc<Mutex<Vec<BuildProblem>>>,
    /// The state file of the persisted totalizers (D-571).
    pub persistence: Arc<Mutex<state::PersistStatus>>,
    /// Asks the running task to evaluate a tag now (after its total was reset, D-601).
    pub poke: Arc<Poke>,
}

/// Tags the API asks the task to evaluate at once, instead of at their next interval or input change.
#[derive(Default)]
pub struct Poke {
    ids: Mutex<BTreeSet<String>>,
    wake: tokio::sync::Notify,
}

impl Poke {
    /// Ask for tag `id` to be evaluated (a request made while no task runs is evaluated by the next one, which evaluates every
    /// tag when it starts).
    pub fn tag(&self, id: &str) {
        self.ids.lock().unwrap_or_else(|e| e.into_inner()).insert(id.to_string());
        self.wake.notify_one();
    }

    fn take(&self) -> BTreeSet<String> {
        std::mem::take(&mut *self.ids.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// The virtual devices of the derived tags and their writers.
pub struct DerivedTask {
    set: DerivedSet,
    store: Arc<TagStore>,
    clock: Clock,
    writers: HashMap<String, DeviceWriter>,
    /// Tag index -> (device id, tag name in the device).
    place: Vec<(String, String)>,
    /// Input path -> the on-change tags that read it.
    readers: HashMap<String, Vec<usize>>,
    last: Vec<Option<TagValue>>,
    due: Vec<Option<DateTime<Utc>>>,
    poke: Arc<Poke>,
}

impl DerivedTask {
    /// Register the virtual devices (one layout per `Channel/Device`) and build the tags. The tags start `stale` until
    /// the first pass of [`run`](Self::run).
    pub fn new(
        store: Arc<TagStore>,
        specs: &[DerivedSpec],
        dtype_of: &dyn Fn(&str) -> Option<DType>,
        limits: &ScriptLimits,
        state: DerivedState,
        clock: Clock,
        shared: Option<&DerivedShared>,
    ) -> DerivedTask {
        let set = DerivedSet::build(specs, dtype_of, limits, state);
        let mut layouts: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
        let mut place = Vec::new();
        for i in 0..set.len() {
            let spec = set.spec(i);
            let (c, d, t) = split_tag_path(&spec.path).expect("validated by the loader");
            let device = format!("{c}/{d}");
            layouts.entry(device.clone()).or_default().push(t.to_string());
            place.push((device, t.to_string()));
        }
        let writers: HashMap<String, DeviceWriter> = layouts
            .into_iter()
            .map(|(device, names)| {
                let w = store.register_layout(TagLayout::new(device.clone(), names));
                (device, w)
            })
            .collect();
        let mut readers: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, tag) in set.tags.iter().enumerate() {
            if tag.every.is_none() {
                for p in &tag.paths {
                    readers.entry(p.clone()).or_default().push(i);
                }
            }
        }
        if let Some(sh) = shared {
            *sh.stats.lock().unwrap_or_else(|e| e.into_inner()) = set.stats().into_iter().collect();
            *sh.problems.lock().unwrap_or_else(|e| e.into_inner()) = set.problems().to_vec();
        }
        let n = set.len();
        let poke = shared.map(|s| s.poke.clone()).unwrap_or_default();
        DerivedTask { set, store, clock, writers, place, readers, last: vec![None; n], due: vec![None; n], poke }
    }

    pub fn problems(&self) -> &[BuildProblem] {
        self.set.problems()
    }

    /// The virtual devices this task writes.
    pub fn devices(&self) -> Vec<String> {
        self.writers.keys().cloned().collect()
    }

    fn read(&self, path: &str, overlay: &HashMap<String, TagValue>) -> Reading {
        if let Some(tv) = overlay.get(path) {
            return Reading::of(tv);
        }
        let Some((c, d, t)) = split_tag_path(path) else { return Reading::never() };
        self.store.get(&format!("{c}/{d}"), t).map_or_else(Reading::never, |tv| Reading::of(&tv))
    }

    /// Evaluate `dirty` (and what it changes) in dependency order, and write the results, one batch per device.
    async fn pass(&mut self, mut dirty: BTreeSet<usize>, now: DateTime<Utc>) {
        let mut overlay: HashMap<String, TagValue> = HashMap::new();
        let mut written: HashMap<String, Vec<(String, TagValue)>> = HashMap::new();
        while let Some(i) = dirty.pop_first() {
            let inputs: Vec<Reading> = self.set.tags[i].paths.iter().map(|p| self.read(p, &overlay)).collect();
            let out = self.set.evaluate(i, &inputs, now).await;
            let tv = out.to_tag_value();
            let changed = match &self.last[i] {
                Some(prev) => !prev.same_reading(&tv),
                None => true,
            };
            if let Some(next) = self.set.tags[i].every {
                self.due[i] = Some(now + chrono::Duration::from_std(next).unwrap_or_default());
            }
            if !changed {
                continue;
            }
            self.last[i] = Some(tv.clone());
            let path = self.set.tags[i].spec.path.clone();
            if let Some(users) = self.readers.get(&path) {
                dirty.extend(users.iter().copied());
            }
            let (device, name) = self.place[i].clone();
            written.entry(device).or_default().push((name, tv.clone()));
            overlay.insert(path, tv);
        }
        for (device, values) in written {
            if let Some(w) = self.writers.get(&device) {
                w.update(values.iter().map(|(n, tv)| (n.as_str(), tv)));
            }
        }
    }

    /// Run until `shutdown`: a first pass over every tag, then each batch of input changes and each interval tag when it
    /// is due. Changes that arrive together are evaluated once.
    pub async fn run(mut self, shutdown: CancellationToken) {
        let mut rx = self.store.subscribe("derived");
        let poke = self.poke.clone();
        let all: BTreeSet<usize> = (0..self.set.len()).collect();
        let start = (self.clock)();
        self.pass(all, start).await;
        loop {
            let now = (self.clock)();
            let wait = self
                .due
                .iter()
                .flatten()
                .min()
                .map(|t| (*t - now).to_std().unwrap_or_default())
                .unwrap_or(Duration::from_secs(3600))
                .min(Duration::from_secs(3600));
            let mut dirty: BTreeSet<usize> = BTreeSet::new();
            tokio::select! {
                () = shutdown.cancelled() => break,
                c = rx.recv() => match c {
                    Some(c) => {
                        self.mark(c, &mut dirty);
                        // what is already queued is the same pass
                        while let Ok(c) = rx.try_recv() {
                            self.mark(c, &mut dirty);
                        }
                    }
                    None => break,
                },
                () = poke.wake.notified() => {
                    // a total was reset: its tag shows the new value now, not at its next interval
                    for id in poke.take() {
                        if let Some(i) = self.set.tags.iter().position(|t| t.spec.id == id) {
                            dirty.insert(i);
                        }
                    }
                }
                () = tokio::time::sleep(wait) => {}
            }
            let now = (self.clock)();
            for i in 0..self.set.len() {
                if self.due[i].is_some_and(|t| t <= now) || (self.due[i].is_none() && self.set.tags[i].every.is_some())
                {
                    dirty.insert(i);
                }
            }
            if !dirty.is_empty() {
                debug!(tags = dirty.len(), "derived.pass");
                self.pass(dirty, now).await;
            }
        }
    }

    fn mark(&self, change: Change, dirty: &mut BTreeSet<usize>) {
        match change {
            Change::Batch(b) => {
                if self.writers.contains_key(b.layout.device()) {
                    return; // our own writes: a chain settles inside one pass
                }
                for (ti, _) in &b.changes {
                    let Some(name) = b.layout.name(*ti) else { continue };
                    if let Some(users) = self.readers.get(&format!("{}/{}", b.layout.device(), name)) {
                        dirty.extend(users.iter().copied());
                    }
                }
            }
            Change::Lagged(_) => dirty.extend((0..self.set.len()).filter(|i| self.set.tags[*i].every.is_none())),
        }
    }
}

// ------------------------------------------------------------------------------------------------ check, preview

/// What compiling a definition found (the editor and the API show it before anything is stored).
#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    /// `plain`, `script` or `totalizer`.
    pub engine: &'static str,
    /// The first problem, with line and column of the user's text where the script engine gives them.
    pub error: Option<String>,
}

/// Compile one definition as the engine would (the plain path if it fits, else the script engine) and run it once on
/// dummy inputs, so a syntax error **and** a name that does not exist are found now, not at the first evaluation.
pub async fn check(spec: &DerivedSpec, dtype_of: &(dyn Fn(&str) -> Option<DType> + Sync)) -> Check {
    let mut one = spec.clone();
    one.enabled = true;
    // the inputs of a draft may be other derived tags that are not in this one-tag set: they are read as plain numbers
    let set = DerivedSet::build(std::slice::from_ref(&one), dtype_of, &ScriptLimits::default(), Default::default());
    if let Some(p) = set.problems().first() {
        return Check { engine: "", error: Some(p.message.clone()) };
    }
    let Some(t) = set.tags.first() else { return Check { engine: "", error: Some("the tag is empty".into()) } };
    let engine = t.stats.engine();
    if engine == "script" {
        let probe: Vec<Reading> = t
            .paths
            .iter()
            .map(|_| Reading { value: Some(Value::Float(1.0)), quality: Quality::Good, ts: Some(Utc::now()) })
            .collect();
        let out = set.evaluate(0, &probe, Utc::now()).await;
        if let Some(e) = out.error {
            // a name that is not defined, or a script that cannot run at all; a domain error of the numbers (a
            // division by zero) is not a fault of the definition
            if e.contains("not defined")
                || e.contains("SyntaxError")
                || e.contains("is not a function")
                || e.contains("without a value")
            {
                return Check { engine, error: Some(e) };
            }
        }
    }
    Check { engine, error: None }
}

/// One draft evaluated now: what the editor shows beside the expression.
pub async fn preview(
    spec: &DerivedSpec,
    inputs: &[(String, Reading)],
    dtype_of: &(dyn Fn(&str) -> Option<DType> + Sync),
    now: DateTime<Utc>,
) -> (Check, Option<Out>) {
    let c = check(spec, dtype_of).await;
    if c.error.is_some() {
        return (c, None);
    }
    let mut one = spec.clone();
    one.enabled = true;
    let set = DerivedSet::build(std::slice::from_ref(&one), dtype_of, &ScriptLimits::default(), Default::default());
    let readings: Vec<Reading> = set.tags[0]
        .paths
        .iter()
        .map(|p| inputs.iter().find(|(q, _)| q == p).map_or_else(Reading::never, |(_, r)| r.clone()))
        .collect();
    let out = set.evaluate(0, &readings, now).await;
    (c, Some(out))
}

impl DerivedShared {
    /// The numbers of tag `id` while a task is running.
    pub fn stats_of(&self, id: &str) -> Option<Arc<TagStats>> {
        self.stats.lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned()
    }
}

impl Reading {
    /// A reading from the JSON a values route gives (`{"value", "quality", "source_ts"}`).
    pub fn from_json(v: &serde_json::Value) -> Reading {
        let value = match v.get("value") {
            Some(serde_json::Value::Bool(b)) => Some(Value::Bool(*b)),
            Some(serde_json::Value::Number(n)) => n
                .as_i64()
                .map(Value::Int)
                .or_else(|| n.as_u64().map(Value::UInt))
                .or_else(|| n.as_f64().map(Value::Float)),
            Some(serde_json::Value::String(s)) => Some(Value::Str(s.clone())),
            _ => None,
        };
        let quality = match v.get("quality").and_then(|q| q.as_str()) {
            Some("good") => Quality::Good,
            Some("bad_comm") => Quality::BadComm,
            Some("bad_config") => Quality::BadConfig,
            Some("bad_decode") => Quality::BadDecode,
            _ => Quality::Stale,
        };
        let ts = v
            .get("source_ts")
            .and_then(|t| t.as_str())
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc));
        Reading { value, quality, ts }
    }

    /// The reading as the API shows an input.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({"value": self.value.as_ref().map(Value::to_json), "quality": self.quality.as_str(),
                           "source_ts": self.ts.map(opencap_core::value::py_isoformat)})
    }
}

impl Out {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({"value": self.value.as_ref().map(Value::to_json), "quality": self.quality.as_str(),
                           "source_ts": self.ts.map(opencap_core::value::py_isoformat), "error": self.error})
    }
}

#[cfg(test)]
mod tests;
