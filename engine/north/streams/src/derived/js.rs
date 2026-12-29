//! The script host of derived tags (RFC 0006 §9.1, §9.2, D-210): QuickJS through `rquickjs`, on **one dedicated OS thread**
//! that is never a tokio worker, so a runaway script cannot stall polling, the tag store or the API.
//!
//! Every script (one derived tag) has its **own runtime and context**, so the 16 MiB heap limit and `ctx.state` are
//! per tag and nothing is shared between two tags. A script is a function `(<inputs>, ctx) => value`; an expression tag
//! is the same function with the expression as its body. Limits, all enforced inside the engine:
//!
//! - **wall time** per call and a **tick budget** (QuickJS calls the interrupt handler every 10 000 VM operations; a
//!   tick is one such call, so the default budget of 1 000 000 ticks is far above the 50 ms wall limit and stops only
//!   what the wall time would stop anyway on a slow host);
//! - **heap** (`set_memory_limit`) and **stack** (`set_max_stack_size`);
//! - **output** size, and the size of `ctx.state` (64 KiB serialised);
//! - after a limit error the runtime and context are **built again** (a script holds no reference past a failed call),
//!   and a script that fails 10 calls in a row is **suspended** for 60 s.
//!
//! Sandbox: `eval`, `Function` and the constructors that reach it are removed or replaced by a thrower, `Date` and
//! `Math.random` are deterministic (the evaluation time, a PRNG seeded from the tag id), there is no `fetch`, `require`,
//! timer or `process`, and the host exposes exactly the globals of [`ALLOWED_GLOBALS`] (a test compares them). This
//! crate does not depend on a driver crate or on the `writes` feature (`no_write_path.rs` of `opentag-north`): a script cannot write.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opentag_core::config::streams::ScriptLimits;
use opentag_core::sync::lock;
use opentag_core::time::{Digits, Timestamp, Zone};
use rquickjs::{Context, Function, Runtime};
use tokio::sync::oneshot;

/// The limits of the host, from the node's `streams.script` section.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JsLimits {
    pub wall: Duration,
    pub ticks: u64,
    pub memory: usize,
    pub stack: usize,
    pub output_max: usize,
    /// Failures in a row that suspend a script, and for how long.
    pub suspend_after: u32,
    pub suspend_for: Duration,
    /// Scripts per host (each has a runtime of about 200 KiB).
    pub max_scripts: usize,
}

impl From<&ScriptLimits> for JsLimits {
    fn from(l: &ScriptLimits) -> Self {
        JsLimits {
            wall: Duration::from_millis(l.wall_ms.max(1) as u64),
            ticks: l.call_budget.max(1) as u64,
            memory: (l.memory_mib.max(1) as usize) << 20,
            stack: 256 * 1024,
            output_max: l.output_max_bytes.max(1024) as usize,
            suspend_after: 10,
            suspend_for: Duration::from_secs(60),
            max_scripts: 1000,
        }
    }
}

impl Default for JsLimits {
    fn default() -> Self {
        (&ScriptLimits::default()).into()
    }
}

/// The globals a script can reach (everything else is deleted by the prelude); a test enumerates them.
pub const ALLOWED_GLOBALS: &[&str] = &[
    "Array",
    "ArrayBuffer",
    "BigInt",
    "BigInt64Array",
    "BigUint64Array",
    "Boolean",
    "DataView",
    "Date",
    "Error",
    "EvalError",
    "Float32Array",
    "Float64Array",
    "Infinity",
    "Int16Array",
    "Int32Array",
    "Int8Array",
    "JSON",
    "Map",
    "Math",
    "NaN",
    "Number",
    "Object",
    "Promise",
    "Proxy",
    "RangeError",
    "ReferenceError",
    "Reflect",
    "RegExp",
    "Set",
    "String",
    "Symbol",
    "SyntaxError",
    "TypeError",
    "URIError",
    "Uint16Array",
    "Uint32Array",
    "Uint8Array",
    "Uint8ClampedArray",
    "WeakMap",
    "WeakSet",
    "abs",
    "avg",
    "between",
    "bit",
    "bits",
    "ceil",
    "clamp",
    "count",
    "exp",
    "floor",
    "good",
    "isFinite",
    "isNaN",
    "ln",
    "log10",
    "max",
    "min",
    "parseFloat",
    "parseInt",
    "pow",
    "round",
    "scale",
    "sign",
    "sqrt",
    "sum",
    "trunc",
    "undefined",
];

/// What the script is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A JavaScript expression of the inputs.
    Expression(String),
    /// A function body.
    Body(String),
    /// A stream shape: a file with one `export default function (frame, ctx)` (RFC 0006 §9.3).
    Shape(String),
}

#[derive(Debug, Clone)]
pub struct ScriptSpec {
    pub inputs: Vec<String>,
    pub source: Source,
    /// Seeds `Math.random`.
    pub seed: u32,
    /// A stream script that keeps `ctx.state` across restarts (RFC 0006 section 9.4): the host checks that the state
    /// is plain JSON after every call and hands it back in [`ShapeOut::state`].
    pub persist: Option<PersistSpec>,
}

/// The persistence of a stream script's `ctx.state`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PersistSpec {
    /// The state to start from (a JSON object); the host keeps the last good one and starts a rebuilt script from it.
    pub initial: Option<String>,
}

/// An argument or a result of a script.
#[derive(Debug, Clone, PartialEq)]
pub enum JsVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct JsOut {
    pub value: JsVal,
    /// `{value, quality}` returned by a script: the quality it asked for.
    pub quality: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum JsError {
    /// The script threw, or returned something that is not a value.
    Failed(String),
    /// A limit stopped it (wall time, ticks, heap, stack, output, state size): the context was rebuilt.
    Limit(String),
    /// Too many failures in a row: not run until `until`.
    Suspended,
}

impl std::fmt::Display for JsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JsError::Failed(m) | JsError::Limit(m) => f.write_str(m),
            JsError::Suspended => f.write_str("the script is suspended after repeated failures"),
        }
    }
}

/// What a stream script's payload is, which decides the content type and how it is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadKind {
    Text,
    Json,
    Bytes,
}

/// One message a stream script made.
#[derive(Debug, Clone, PartialEq)]
pub struct ShapeMsg {
    pub kind: PayloadKind,
    pub payload: Vec<u8>,
    pub topic: Option<String>,
    pub key: Option<String>,
    pub headers: Vec<(String, String)>,
    pub content_type: Option<String>,
    pub file: Option<String>,
    pub table: Option<String>,
}

/// What one call of a stream script returned: its messages and what it logged (level, text).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ShapeOut {
    pub messages: Vec<ShapeMsg>,
    pub logs: Vec<(String, String)>,
    /// `ctx.state` as JSON after the call (only for a script that persists).
    pub state: Option<String>,
}

pub type ScriptId = u64;

enum Job {
    Compile { id: ScriptId, spec: ScriptSpec, reply: Sender<Result<(), String>> },
    Call { id: ScriptId, now_ms: i64, args: Vec<JsVal>, reply: oneshot::Sender<Result<JsOut, JsError>> },
    Shape { id: ScriptId, now_ms: i64, frame: String, reply: Sender<Result<ShapeOut, JsError>> },
    Drop(ScriptId),
}

/// The thread that runs the scripts, and the handle to it. Dropping the host stops the thread after its queue.
pub struct ScriptHost {
    tx: Sender<Job>,
    next: AtomicU64,
    limits: JsLimits,
    count: Mutex<usize>,
}

impl ScriptHost {
    pub fn new(limits: JsLimits) -> ScriptHost {
        let (tx, rx) = channel();
        std::thread::Builder::new()
            .name("opentag-script".into())
            .spawn(move || Worker { limits, scripts: HashMap::new() }.run(rx))
            .expect("the script thread starts");
        ScriptHost { tx, next: AtomicU64::new(1), limits, count: Mutex::new(0) }
    }

    /// Compile a script (blocks for the compile: well under a millisecond). The error says where, with line and column
    /// of the user's text where QuickJS gives them.
    pub fn compile(&self, spec: ScriptSpec) -> Result<ScriptId, String> {
        {
            let mut n = lock(&self.count);
            if *n >= self.limits.max_scripts {
                return Err(format!("at most {} script tags per node", self.limits.max_scripts));
            }
            *n += 1;
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (reply, rx) = channel();
        let sent = self.tx.send(Job::Compile { id, spec, reply });
        let out = match sent {
            Ok(()) => rx.recv().unwrap_or_else(|_| Err("the script thread stopped".into())),
            Err(_) => Err("the script thread stopped".into()),
        };
        if out.is_err() {
            *lock(&self.count) -= 1;
        }
        out.map(|()| id)
    }

    /// Run a script with `args` (the inputs in order) at the evaluation time `now_ms` (the script's `Date.now()`).
    pub async fn call(&self, id: ScriptId, now_ms: i64, args: Vec<JsVal>) -> Result<JsOut, JsError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Job::Call { id, now_ms, args, reply })
            .map_err(|_| JsError::Failed("the script thread stopped".into()))?;
        rx.await.map_err(|_| JsError::Failed("the script thread stopped".into()))?
    }

    /// Run a stream script on `frame` (its JSON) and wait for the answer on this thread: the shape step of a stream is
    /// synchronous, and the script's own wall time (`limits.wall`) bounds the wait.
    pub fn shape_blocking(&self, id: ScriptId, now_ms: i64, frame: String) -> Result<ShapeOut, JsError> {
        let (reply, rx) = channel();
        self.tx
            .send(Job::Shape { id, now_ms, frame, reply })
            .map_err(|_| JsError::Failed("the script thread stopped".into()))?;
        // the queue may hold other scripts' calls (each at most one wall time): a generous bound, not a limit
        rx.recv_timeout(self.limits.wall * 20 + Duration::from_secs(2))
            .map_err(|_| JsError::Failed("the script host did not answer".into()))?
    }

    pub fn forget(&self, id: ScriptId) {
        let _ = self.tx.send(Job::Drop(id));
        let mut n = lock(&self.count);
        *n = n.saturating_sub(1);
    }
}

// ----------------------------------------------------------------------------------------------- the thread

struct Script {
    spec: ScriptSpec,
    live: Option<Live>,
    fails: u32,
    suspended_until: Option<Instant>,
}

struct Live {
    // the runtime must outlive the context
    _rt: Runtime,
    ctx: Context,
    deadline: Arc<Mutex<Option<Instant>>>,
    ticks_left: Arc<AtomicU64>,
}

struct Worker {
    limits: JsLimits,
    scripts: HashMap<ScriptId, Script>,
}

impl Worker {
    fn run(mut self, rx: Receiver<Job>) {
        for job in rx {
            match job {
                Job::Compile { id, spec, reply } => {
                    let r = Live::build(&spec, &self.limits).map(|live| {
                        self.scripts.insert(id, Script { spec, live: Some(live), fails: 0, suspended_until: None });
                    });
                    let _ = reply.send(r);
                }
                Job::Call { id, now_ms, args, reply } => {
                    let r = match self.scripts.get_mut(&id) {
                        Some(s) => s.call(&self.limits, now_ms, &args),
                        None => Err(JsError::Failed("no such script".into())),
                    };
                    let _ = reply.send(r);
                }
                Job::Shape { id, now_ms, frame, reply } => {
                    let r = match self.scripts.get_mut(&id) {
                        Some(s) => s.shape(&self.limits, now_ms, &frame),
                        None => Err(JsError::Failed("no such script".into())),
                    };
                    let _ = reply.send(r);
                }
                Job::Drop(id) => {
                    self.scripts.remove(&id);
                }
            }
        }
    }
}

impl Script {
    fn call(&mut self, limits: &JsLimits, now_ms: i64, args: &[JsVal]) -> Result<JsOut, JsError> {
        self.guarded(limits, |live| live.call(limits, now_ms, args))
    }

    fn shape(&mut self, limits: &JsLimits, now_ms: i64, frame: &str) -> Result<ShapeOut, JsError> {
        let out = self.guarded(limits, |live| live.shape(limits, now_ms, frame))?;
        // a script built again after a limit error starts from the last state that was good
        if let (Some(p), Some(state)) = (&mut self.spec.persist, &out.state) {
            p.initial = Some(state.clone());
        }
        Ok(out)
    }

    /// The suspension, the rebuild after a limit and the failure count that every call goes through.
    fn guarded<T>(&mut self, limits: &JsLimits, run: impl FnOnce(&Live) -> Result<T, JsError>) -> Result<T, JsError> {
        if let Some(until) = self.suspended_until {
            if Instant::now() < until {
                return Err(JsError::Suspended);
            }
            self.suspended_until = None;
            self.fails = 0;
        }
        if self.live.is_none() {
            // a limit error dropped the context: build it again
            self.live = Some(Live::build(&self.spec, limits).map_err(JsError::Failed)?);
        }
        let live = self.live.as_ref().expect("built above");
        let r = run(live);
        match &r {
            Ok(_) => self.fails = 0,
            Err(e) => {
                self.fails += 1;
                if matches!(e, JsError::Limit(_)) {
                    self.live = None;
                }
                if self.fails >= limits.suspend_after {
                    self.suspended_until = Some(Instant::now() + limits.suspend_for);
                }
            }
        }
        r
    }
}

/// The part of the script run before the user's function: the hardening, the deterministic `Date` and `Math.random`,
/// the derived-tag functions, and `ctx`. Every global not in [`ALLOWED_GLOBALS`] is deleted at the end.
fn prelude(seed: u32) -> String {
    format!(
        r#"
(function (g) {{
  "use strict";
  const thrower = function () {{ throw new TypeError("code generation from strings is disabled"); }};
  const reach = [Function, (async function () {{}}).constructor, (function* () {{}}).constructor,
                 (async function* () {{}}).constructor];
  for (const F of reach) {{
    Object.defineProperty(F.prototype, "constructor", {{ value: thrower, writable: false, configurable: false }});
  }}
  g.eval = undefined; delete g.eval;
  let NOW = 0;
  g.__setNow = (ms) => {{ NOW = ms; }};
  const D = Date;
  function FakeDate(...a) {{
    if (!new.target) return new D(NOW).toString();
    return a.length ? new D(...a) : new D(NOW);
  }}
  FakeDate.prototype = D.prototype;
  FakeDate.now = () => NOW;
  FakeDate.parse = D.parse;
  FakeDate.UTC = D.UTC;
  Object.defineProperty(D.prototype, "constructor", {{ value: FakeDate, writable: true, configurable: true }});
  g.Date = FakeDate;
  let s = {seed}>>>0;
  Math.random = () => {{
    s = (s + 0x6D2B79F5) >>> 0;
    let t = s;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  }};
  const skip = (a) => a.filter((x) => typeof x === "number" ? !Number.isNaN(x) : typeof x === "boolean" ? true : false)
                       .map(Number);
  const i64 = (x, what) => {{
    const t = Math.trunc(x);
    if (!Number.isFinite(t) || Math.abs(t) >= 9223372036854775808) throw new RangeError(what + ": " + x + " is not a 64-bit integer");
    return BigInt(t);
  }};
  const Mmin = Math.min, Mmax = Math.max, Mabs = Math.abs;
  g.avg = (...a) => {{ const v = skip(a); if (!v.length) throw new RangeError("avg: no value to average"); return v.reduce((p, c) => p + c, 0) / v.length; }};
  g.min = (...a) => {{ const v = skip(a); if (!v.length) throw new RangeError("min: no value"); return v.reduce((p, c) => Mmin(p, c)); }};
  g.max = (...a) => {{ const v = skip(a); if (!v.length) throw new RangeError("max: no value"); return v.reduce((p, c) => Mmax(p, c)); }};
  g.sum = (...a) => skip(a).reduce((p, c) => p + c, 0);
  g.count = (...a) => a.filter((x) => !!x && x === x).length;
  g.abs = (x) => Mabs(x);
  g.sign = (x) => (x === 0 || x !== x ? +x : Math.sign(x));
  g.sqrt = (x) => Math.sqrt(x);
  g.pow = (x, y) => x ** y;
  g.exp = (x) => Math.exp(x);
  g.ln = (x) => Math.log(x);
  g.log10 = (x) => Math.log10(x);
  g.round = (x, d = 0) => {{
    if (!(d >= 0 && d <= 15) || d !== Math.trunc(d)) throw new RangeError("round: digits must be an integer from 0 to 15 (got " + d + ")");
    if (x === 0 || x !== x) return x;
    const p = 10 ** d;
    return Math.sign(x) * Math.round(Mabs(x) * p) / p;
  }};
  g.floor = (x) => Math.floor(x);
  g.ceil = (x) => Math.ceil(x);
  g.trunc = (x) => Math.trunc(x);
  g.clamp = (x, lo, hi) => {{
    if (lo > hi) throw new RangeError("clamp: the lower limit " + lo + " is above the upper limit " + hi);
    return x !== x ? x : Mmin(Mmax(x, lo), hi);
  }};
  g.scale = (x, il, ih, ol, oh) => {{
    if (il === ih) throw new RangeError("scale: the input range is empty");
    return ol + (x - il) * (oh - ol) / (ih - il);
  }};
  g.bit = (x, n) => {{
    const k = i64(n, "bit");
    if (k < 0n || k > 63n) throw new RangeError("bit: the bit number " + k + " is outside 0 to 63");
    return ((BigInt.asUintN(64, i64(x, "bit")) >> k) & 1n) === 1n;
  }};
  g.bits = (x, lo, w) => {{
    const l = i64(lo, "bits"), n = i64(w, "bits"), v = i64(x, "bits");
    if (l < 0n || l > 63n || n < 1n || n > 64n || l + n > 64n) throw new RangeError("bits: bits " + l + ".." + (l + n - 1n) + " are outside 0 to 63");
    return Number((BigInt.asUintN(64, v) >> l) & ((1n << n) - 1n));
  }};
  g.between = (x, lo, hi) => lo <= x && x <= hi;
  g.good = (x) => x === x && x !== null && x !== undefined;
  const state = {{}};
  const ctx = Object.freeze({{
    get now() {{ return new D(NOW); }},
    state: state,
    log: Object.freeze({{ debug() {{}}, info() {{}}, warn() {{}}, error() {{}} }}),
    units: Object.freeze({{ convert() {{ throw new Error("ctx.units.convert is not available in a derived tag"); }} }}),
  }});
  g.__ctx = ctx;
  g.__run = (nowMs, argsJson) => {{
    NOW = nowMs;
    const a = JSON.parse(argsJson).map(([t, v]) => (t === "n" ? Number(v) : t === "b" ? v === "1" : t === "z" ? null : v));
    let r = g.__derive(...a, g.__ctx);
    if (JSON.stringify(state).length > 65536) throw new RangeError("ctx.state is larger than 64 KiB");
    let q = null;
    if (r !== null && typeof r === "object") {{
      if (!("value" in r)) throw new TypeError("the result is an object without a value: return a number, string, boolean or {{value, quality}}");
      q = r.quality === undefined ? null : String(r.quality); r = r.value;
    }}
    const t = typeof r;
    if (r === null || r === undefined) return JSON.stringify(["z", "", q]);
    if (t === "number") return JSON.stringify(["n", String(r), q]);
    if (t === "boolean") return JSON.stringify(["b", r ? "1" : "0", q]);
    if (t === "string") return JSON.stringify(["s", r, q]);
    throw new TypeError("the result is a " + t + ", not a number, string or boolean");
  }};
}})(globalThis);
"#
    )
}

/// After the user's function is defined: delete every global that is not allowed (the host functions are kept).
const LOCKDOWN: &str = r#"
(function (g) {
  const keep = new Set(%KEEP%);
  for (const k of Object.getOwnPropertyNames(g)) {
    if (!keep.has(k)) { try { delete g[k]; } catch (e) {} }
  }
})(globalThis);
"#;

fn lockdown() -> String {
    let mut keep: Vec<String> = ALLOWED_GLOBALS.iter().map(|s| format!("{s:?}")).collect();
    keep.extend(
        ["globalThis", "__derive", "__run", "__run_shape", "__units_convert", "__time_local", "__ctx", "__setNow"]
            .map(|s| format!("{s:?}")),
    );
    LOCKDOWN.replace("%KEEP%", &format!("[{}]", keep.join(",")))
}

/// Number of lines the generated text puts before the user's text (so an error line can be translated back).
fn wrap(spec: &ScriptSpec) -> Result<(String, usize), String> {
    let params = spec.inputs.join(", ");
    let sep = if params.is_empty() { "" } else { ", " };
    Ok(match &spec.source {
        Source::Expression(e) => {
            (format!("globalThis.__derive = function ({params}{sep}ctx) {{\"use strict\"; return (\n{e}\n);\n}};\n"), 1)
        }
        Source::Body(b) => {
            (format!("globalThis.__derive = function ({params}{sep}ctx) {{\"use strict\";\n{b}\n}};\n"), 1)
        }
        Source::Shape(src) => (shape_module(src)?, 0),
    })
}

/// A stream script is one file with one `export default`: it becomes the assignment of that function, on the same
/// line, so an error's line is the user's own. Any other `import` or `export` is refused (there are no modules).
fn shape_module(src: &str) -> Result<String, String> {
    let mut found = false;
    let mut out = String::with_capacity(src.len() + 32);
    for (n, line) in src.lines().enumerate() {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix("export default") {
            if found {
                return Err(format!("line {}: a script has one `export default`", n + 1));
            }
            found = true;
            let lead = &line[..line.len() - t.len()];
            out.push_str(&format!("{lead}globalThis.__derive ={rest}\n"));
        } else if t.starts_with("import ") || t.starts_with("import{") || t.starts_with("export ") {
            return Err(format!("line {}: a script is one file: no import and no export but `export default`", n + 1));
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !found {
        return Err("a script needs `export default function (frame, ctx) { ... }`".into());
    }
    Ok(out)
}

/// The runtime of a stream script: `ctx` (state, log, tags of the frame, units, text helpers, emit) and `__run_shape`,
/// which calls the user's function and turns what it returns into messages.
const SHAPE_PRELUDE: &str = r#"
(function (g) {
  "use strict";
  const state = {};
  const utf8Encode = (s) => {
    const out = [];
    for (const ch of String(s)) {
      const c = ch.codePointAt(0);
      if (c < 0x80) out.push(c);
      else if (c < 0x800) out.push(0xc0 | (c >> 6), 0x80 | (c & 63));
      else if (c < 0x10000) out.push(0xe0 | (c >> 12), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
      else out.push(0xf0 | (c >> 18), 0x80 | ((c >> 12) & 63), 0x80 | ((c >> 6) & 63), 0x80 | (c & 63));
    }
    return new Uint8Array(out);
  };
  const utf8Decode = (b) => {
    let s = "";
    for (let i = 0; i < b.length;) {
      const c = b[i++];
      let cp;
      if (c < 0x80) cp = c;
      else if (c < 0xe0) cp = ((c & 31) << 6) | (b[i++] & 63);
      else if (c < 0xf0) { const x = (b[i++] & 63) << 6; cp = ((c & 15) << 12) | x | (b[i++] & 63); }
      else { const x = (b[i++] & 63) << 12, y = (b[i++] & 63) << 6; cp = ((c & 7) << 18) | x | y | (b[i++] & 63); }
      s += String.fromCodePoint(cp);
    }
    return s;
  };
  const hex = (b) => Array.from(b, (x) => x.toString(16).padStart(2, "0")).join("");
  const T = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  const base64 = (b) => {
    let o = "";
    for (let i = 0; i < b.length; i += 3) {
      const n = (b[i] << 16) | ((b[i + 1] || 0) << 8) | (b[i + 2] || 0);
      o += T[(n >> 18) & 63] + T[(n >> 12) & 63] + (i + 1 < b.length ? T[(n >> 6) & 63] : "=") + (i + 2 < b.length ? T[n & 63] : "=");
    }
    return o;
  };
  const fromBase64 = (s) => {
    const clean = String(s).replace(/=+$/, "");
    const out = [];
    let bits = 0, acc = 0;
    for (const ch of clean) {
      const v = T.indexOf(ch);
      if (v < 0) throw new RangeError("fromBase64: not base64");
      acc = (acc << 6) | v; bits += 6;
      if (bits >= 8) { bits -= 8; out.push((acc >> bits) & 255); }
    }
    return new Uint8Array(out);
  };
  const glob = (p) => {
    const q = String(p);
    let re = "";
    for (let i = 0; i < q.length; i++) {
      const c = q[i];
      if (c === "*" && q[i + 1] === "*") { re += ".*"; i++; }
      else if (c === "*") re += "[^/]*";
      else if (c === "?") re += ".";
      else if ("\\^$.|+()[]{}".indexOf(c) >= 0) re += "\\" + c;
      else re += c;
    }
    return new RegExp("^" + re + "$");
  };
  let persist = false, lastGood = "{}";
  const restore = () => {
    for (const k of Object.keys(state)) delete state[k];
    const o = JSON.parse(lastGood);
    for (const k of Object.keys(o)) state[k] = o[k];
  };
  // what is wrong with `v` as saved state (plain JSON data), or null
  const unsavable = (v, path, seen, depth) => {
    const t = typeof v;
    if (v === null || v === undefined || t === "string" || t === "boolean") return null;
    if (t === "number") return Number.isFinite(v) ? null : path + " is " + v + ", which JSON cannot hold";
    if (t !== "object") return path + " is a " + t + ", which JSON cannot hold";
    if (depth > 64) return path + " is nested deeper than 64 levels";
    if (seen.indexOf(v) >= 0) return path + " refers back to one of the objects around it (a cycle)";
    seen.push(v);
    let why = null;
    if (Array.isArray(v)) {
      for (let i = 0; i < v.length && why === null; i++) why = unsavable(v[i], path + "[" + i + "]", seen, depth + 1);
    } else {
      const proto = Object.getPrototypeOf(v);
      if (proto !== Object.prototype && proto !== null) {
        why = path + " is a " + ((v.constructor && v.constructor.name) || "special object") + ", not plain data (use numbers, strings, booleans, arrays and plain objects)";
      } else {
        for (const k of Object.keys(v)) { why = unsavable(v[k], path + "." + k, seen, depth + 1); if (why !== null) break; }
      }
    }
    seen.pop();
    return why;
  };
  g.__persist_on = (initJson) => {
    persist = true;
    if (initJson) { const o = JSON.parse(initJson); for (const k of Object.keys(o)) state[k] = o[k]; }
    lastGood = JSON.stringify(state);
  };
  g.__run_shape = (nowMs, frameJson) => {
    g.__setNow(nowMs);
    const frame = JSON.parse(frameJson);
    const samples = frame.samples || [];
    const emitted = [], logs = [];
    const log = (lvl) => (m, d) => { if (logs.length < 20) logs.push([lvl, String(m) + (d === undefined ? "" : " " + JSON.stringify(d))]); };
    const ctx = Object.freeze({
      get now() { return new Date(nowMs); },
      stream: Object.freeze({ id: frame.stream, name: frame.stream }),
      tags: Object.freeze({
        get: (p) => samples.find((x) => x.path === p),
        find: (p) => { const re = glob(p); return samples.filter((x) => re.test(x.path)).slice(0, 10000); },
      }),
      state,
      log: Object.freeze({ debug: log("debug"), info: log("info"), warn: log("warn"), error: log("error") }),
      units: Object.freeze({ convert: (v, a, b) => g.__units_convert(Number(v), String(a), String(b)) }),
      time: Object.freeze({ local: (t, zone) => g.__time_local(t instanceof Date ? t.toISOString() : String(t), String(zone)) }),
      text: Object.freeze({ utf8Encode, utf8Decode, hex, base64, fromBase64 }),
      emit: (m) => { emitted.push(m); },
    });
    const r = g.__derive(frame, ctx);
    if (r !== null && r !== undefined && typeof r.then === "function") throw new TypeError("a shape must not be async");
    let stateJson = null;
    if (persist) {
      const why = unsavable(state, "ctx.state", [], 0);
      if (why !== null) { restore(); throw new TypeError("ctx.state cannot be saved (persist: true): " + why + "; the state went back to the last one saved"); }
      stateJson = JSON.stringify(state);
      if (stateJson.length > 65536) { restore(); throw new RangeError("ctx.state is larger than 64 KiB"); }
      lastGood = stateJson;
    } else if (JSON.stringify(state).length > 65536) throw new RangeError("ctx.state is larger than 64 KiB");
    const list = [];
    const add = (x) => { if (x === null || x === undefined) return; if (Array.isArray(x)) x.forEach(add); else list.push(x); };
    add(emitted); add(r);
    if (list.length > 1000) throw new RangeError("a shape made " + list.length + " messages; the limit is 1000");
    const str = (v, what) => { if (v === undefined || v === null) return null; if (typeof v !== "string") throw new TypeError(what + " must be a string"); return v; };
    const norm = (x) => {
      const isMsg = typeof x === "object" && !(x instanceof Uint8Array) && Object.prototype.hasOwnProperty.call(x, "payload");
      const m = isMsg ? x : { payload: x };
      const p = m.payload;
      let k, v;
      if (typeof p === "string") { k = "t"; v = p; }
      else if (p instanceof Uint8Array) { k = "b"; v = base64(p); }
      else if (p !== undefined && p !== null) { k = "j"; v = JSON.stringify(p); if (v === undefined) throw new TypeError("the payload cannot be turned into JSON"); }
      else throw new TypeError("a message has no payload");
      const headers = [];
      if (m.headers) for (const h of Object.keys(m.headers)) headers.push([h, String(m.headers[h])]);
      return { k, v, topic: str(m.topic, "topic"), key: str(m.key, "key"), headers, ct: str(m.contentType, "contentType"), file: str(m.file, "file"), table: str(m.table, "table") };
    };
    return JSON.stringify({ messages: list.map(norm), logs, state: stateJson });
  };
})(globalThis);
"#;

/// `ctx.time.local`: an ISO 8601 time as the wall clock of a time zone writes it, the text of the template filter `local`.
fn local_time(at: &str, zone: &str) -> Result<String, String> {
    let t = Timestamp::parse(at).map_err(|_| format!("time.local: {at:?} is not an ISO 8601 time"))?;
    let zone: Zone = zone.parse().map_err(|_| format!("time.local: unknown time zone {zone:?}"))?;
    Ok(zone.at(t).rfc3339(Digits::Millis))
}

impl Live {
    fn build(spec: &ScriptSpec, limits: &JsLimits) -> Result<Live, String> {
        let rt = Runtime::new().map_err(|e| e.to_string())?;
        rt.set_memory_limit(limits.memory);
        rt.set_max_stack_size(limits.stack);
        let deadline = Arc::new(Mutex::new(None::<Instant>));
        let ticks_left = Arc::new(AtomicU64::new(u64::MAX));
        {
            let (d, t) = (deadline.clone(), ticks_left.clone());
            rt.set_interrupt_handler(Some(Box::new(move || {
                if t.fetch_sub(1, Ordering::Relaxed) <= 1 {
                    return true;
                }
                d.lock().map(|g| g.is_some_and(|at| Instant::now() > at)).unwrap_or(true)
            })));
        }
        let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
        let (text, offset) = wrap(spec)?;
        ctx.with(|c| {
            let units = Function::new(c.clone(), |cx: rquickjs::Ctx<'_>, v: f64, from: String, to: String| {
                crate::units::convert(v, &from, &to).map_err(|m| rquickjs::Exception::throw_message(&cx, &m))
            })
            .map_err(|e| e.to_string())?;
            c.globals().set("__units_convert", units).map_err(|e| e.to_string())?;
            let local = Function::new(c.clone(), |cx: rquickjs::Ctx<'_>, at: String, zone: String| {
                local_time(&at, &zone).map_err(|m| rquickjs::Exception::throw_message(&cx, &m))
            })
            .map_err(|e| e.to_string())?;
            c.globals().set("__time_local", local).map_err(|e| e.to_string())?;
            c.eval::<(), _>(prelude(spec.seed)).map_err(|e| format!("script prelude: {}", describe(&c, e, 0)))?;
            c.eval::<(), _>(SHAPE_PRELUDE).map_err(|e| format!("script prelude: {}", describe(&c, e, 0)))?;
            if let (Source::Shape(_), Some(p)) = (&spec.source, &spec.persist) {
                let on: Function = c.globals().get("__persist_on").map_err(|e| e.to_string())?;
                on.call::<_, ()>((p.initial.clone().unwrap_or_default(),))
                    .map_err(|e| format!("the saved state: {}", describe(&c, e, 0)))?;
            }
            c.eval::<(), _>(text).map_err(|e| describe(&c, e, offset))?;
            c.eval::<(), _>(lockdown()).map_err(|e| format!("script lockdown: {}", describe(&c, e, 0)))?;
            Ok::<(), String>(())
        })?;
        Ok(Live { _rt: rt, ctx, deadline, ticks_left })
    }

    /// Run `__run_shape` on a frame under the same limits as a derived tag's call.
    fn shape(&self, limits: &JsLimits, now_ms: i64, frame: &str) -> Result<ShapeOut, JsError> {
        *lock(&self.deadline) = Some(Instant::now() + limits.wall);
        self.ticks_left.store(limits.ticks, Ordering::Relaxed);
        let started = Instant::now();
        let r = self.ctx.with(|c| {
            let f: Function = c.globals().get("__run_shape").map_err(|e| e.to_string())?;
            f.call::<_, String>((now_ms as f64, frame.to_string())).map_err(|e| describe(&c, e, 0))
        });
        *lock(&self.deadline) = None;
        match r {
            Ok(text) => {
                let out = parse_shape(&text).map_err(JsError::Failed)?;
                // the state travels in the same text: it has its own 64 KiB limit, not the output's
                let own = text.len().saturating_sub(out.state.as_ref().map_or(0, |s| s.len() + 16));
                if own > limits.output_max {
                    return Err(JsError::Limit(format!(
                        "the result is larger than the limit of {} bytes",
                        limits.output_max
                    )));
                }
                Ok(out)
            }
            Err(m) => Err(self.classify(started, &m, limits)),
        }
    }

    fn classify(&self, started: Instant, m: &str, limits: &JsLimits) -> JsError {
        let limit = started.elapsed() >= limits.wall
            || self.ticks_left.load(Ordering::Relaxed) <= 1
            || m.contains("interrupted")
            || m.contains("out of memory")
            || m.contains("stack overflow")
            || m.contains("Maximum call stack")
            || m.contains("64 KiB")
            || m.contains("non-error");
        if limit {
            JsError::Limit(limit_text(m, limits))
        } else {
            JsError::Failed(m.to_string())
        }
    }

    fn call(&self, limits: &JsLimits, now_ms: i64, args: &[JsVal]) -> Result<JsOut, JsError> {
        let json = serde_json::Value::Array(
            args.iter()
                .map(|a| match a {
                    JsVal::Null => serde_json::json!(["z", ""]),
                    JsVal::Bool(b) => serde_json::json!(["b", if *b { "1" } else { "0" }]),
                    JsVal::Num(n) => serde_json::json!(["n", js_number(*n)]),
                    JsVal::Str(s) => serde_json::json!(["s", s]),
                })
                .collect(),
        )
        .to_string();
        *lock(&self.deadline) = Some(Instant::now() + limits.wall);
        self.ticks_left.store(limits.ticks, Ordering::Relaxed);
        let started = Instant::now();
        let r = self.ctx.with(|c| {
            let f: Function = c.globals().get("__run").map_err(|e| e.to_string())?;
            f.call::<_, String>((now_ms as f64, json)).map_err(|e| describe(&c, e, 0))
        });
        *lock(&self.deadline) = None;
        match r {
            Ok(text) if text.len() > limits.output_max => {
                Err(JsError::Limit(format!("the result is larger than the limit of {} bytes", limits.output_max)))
            }
            Ok(text) => parse_out(&text).map_err(JsError::Failed),
            Err(m) => {
                let limit = started.elapsed() >= limits.wall
                    || self.ticks_left.load(Ordering::Relaxed) <= 1
                    || m.contains("interrupted")
                    || m.contains("out of memory")
                    || m.contains("stack overflow")
                    || m.contains("Maximum call stack")
                    || m.contains("64 KiB")
                    // an allocation failure can surface as a throw of something that is not an error object; the context
                    // is built again either way
                    || m.contains("non-error");
                if limit {
                    Err(JsError::Limit(limit_text(&m, limits)))
                } else {
                    Err(JsError::Failed(m))
                }
            }
        }
    }
}

fn limit_text(m: &str, l: &JsLimits) -> String {
    if m.contains("out of memory") {
        format!("the script used more than {} MiB", l.memory >> 20)
    } else if m.contains("stack overflow") || m.contains("Maximum call stack") {
        "the script recursed too deeply (stack limit)".to_string()
    } else if m.contains("64 KiB") {
        m.to_string()
    } else if m.contains("non-error") {
        format!(
            "the script stopped, most likely at the memory limit of {} MiB (it threw a value that is not an error)",
            l.memory >> 20
        )
    } else {
        format!("the script ran longer than {} ms or {} ticks and was stopped", l.wall.as_millis(), l.ticks)
    }
}

/// A number as JavaScript's `Number("...")` reads it back.
fn js_number(n: f64) -> String {
    if n.is_nan() {
        "NaN".into()
    } else if n.is_infinite() {
        if n > 0.0 { "Infinity" } else { "-Infinity" }.into()
    } else {
        format!("{n:e}")
    }
}

fn parse_out(text: &str) -> Result<JsOut, String> {
    let v: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let t = v[0].as_str().unwrap_or("z");
    let s = v[1].as_str().unwrap_or("");
    let value = match t {
        "n" => JsVal::Num(match s {
            "NaN" => f64::NAN,
            "Infinity" => f64::INFINITY,
            "-Infinity" => f64::NEG_INFINITY,
            other => other.parse().map_err(|_| format!("the result {other:?} is not a number"))?,
        }),
        "b" => JsVal::Bool(s == "1"),
        "s" => JsVal::Str(s.to_string()),
        _ => JsVal::Null,
    };
    Ok(JsOut { value, quality: v[2].as_str().map(str::to_string) })
}

fn parse_shape(text: &str) -> Result<ShapeOut, String> {
    use base64::Engine as _;
    let v: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let opt = |m: &serde_json::Value, k: &str| m[k].as_str().map(str::to_string);
    let mut out = ShapeOut::default();
    for m in v["messages"].as_array().into_iter().flatten() {
        let body = m["v"].as_str().unwrap_or_default();
        let (kind, payload) = match m["k"].as_str() {
            Some("b") => (
                PayloadKind::Bytes,
                base64::engine::general_purpose::STANDARD.decode(body).map_err(|e| format!("payload: {e}"))?,
            ),
            Some("j") => (PayloadKind::Json, body.as_bytes().to_vec()),
            _ => (PayloadKind::Text, body.as_bytes().to_vec()),
        };
        out.messages.push(ShapeMsg {
            kind,
            payload,
            topic: opt(m, "topic"),
            key: opt(m, "key"),
            headers: m["headers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|h| Some((h[0].as_str()?.to_string(), h[1].as_str()?.to_string())))
                .collect(),
            content_type: opt(m, "ct"),
            file: opt(m, "file"),
            table: opt(m, "table"),
        });
    }
    out.state = v["state"].as_str().map(str::to_string);
    for l in v["logs"].as_array().into_iter().flatten() {
        out.logs.push((l[0].as_str().unwrap_or("info").to_string(), l[1].as_str().unwrap_or_default().to_string()));
    }
    Ok(out)
}

/// The text of a pending exception: message, and `line N, column M` of the user's own text where the engine says.
fn describe(ctx: &rquickjs::Ctx<'_>, e: rquickjs::Error, offset: usize) -> String {
    if !matches!(e, rquickjs::Error::Exception) {
        return e.to_string();
    }
    let v = ctx.catch();
    let Some(ex) = v.as_exception() else {
        return v.as_string().and_then(|s| s.to_string().ok()).unwrap_or_else(|| "the script threw a non-error".into());
    };
    let msg = ex.message().unwrap_or_else(|| "error".into());
    let stack = ex.stack().unwrap_or_default();
    // QuickJS puts `at <anonymous> (eval_script:LINE:COL)` in the stack; line 1 of the generated text is ours
    let at = stack
        .lines()
        .find_map(|l| {
            let tail = l.rsplit(':').collect::<Vec<_>>();
            let (col, line) =
                (tail.first()?.trim_end_matches(')').parse::<usize>().ok()?, tail.get(1)?.parse::<usize>().ok()?);
            Some((line.saturating_sub(offset).max(1), col))
        })
        .map(|(l, c)| format!(" (line {l}, column {c})"))
        .unwrap_or_default();
    format!("{msg}{at}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> ScriptHost {
        ScriptHost::new(JsLimits::default())
    }

    fn spec(inputs: &[&str], source: Source) -> ScriptSpec {
        ScriptSpec { inputs: inputs.iter().map(|s| s.to_string()).collect(), source, seed: 7, persist: None }
    }

    fn run(h: &ScriptHost, id: ScriptId, args: Vec<JsVal>) -> Result<JsOut, JsError> {
        futures_block(h.call(id, 1_000, args))
    }

    fn futures_block<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(f)
    }

    fn num(v: f64) -> JsVal {
        JsVal::Num(v)
    }

    #[test]
    fn an_expression_and_a_body_run_with_their_inputs() {
        let h = host();
        let e = h.compile(spec(&["a", "b"], Source::Expression("a * 2 + b".into()))).unwrap();
        assert_eq!(run(&h, e, vec![num(3.0), num(1.0)]).unwrap().value, num(7.0));
        let b = h
            .compile(spec(&["a"], Source::Body("ctx.state.n = (ctx.state.n ?? 0) + a; return ctx.state.n;".into())))
            .unwrap();
        assert_eq!(run(&h, b, vec![num(2.0)]).unwrap().value, num(2.0));
        assert_eq!(run(&h, b, vec![num(5.0)]).unwrap().value, num(7.0), "ctx.state is kept between calls");
        let q = h.compile(spec(&["a"], Source::Body("return {value: a, quality: 'stale'};".into()))).unwrap();
        let o = run(&h, q, vec![num(1.0)]).unwrap();
        assert_eq!((o.value, o.quality.as_deref()), (num(1.0), Some("stale")));
    }

    #[test]
    fn results_of_every_type_and_nan() {
        let h = host();
        let id = h.compile(spec(&["a"], Source::Expression("a".into()))).unwrap();
        for v in [JsVal::Bool(true), JsVal::Str("x\"y".into()), num(f64::INFINITY), num(-0.5), num(1e300), JsVal::Null]
        {
            assert_eq!(run(&h, id, vec![v.clone()]).unwrap().value, v);
        }
        assert!(matches!(run(&h, id, vec![num(f64::NAN)]).unwrap().value, JsVal::Num(n) if n.is_nan()));
        let obj = h.compile(spec(&[], Source::Expression("({})".into()))).unwrap();
        assert!(matches!(run(&h, obj, vec![]), Err(JsError::Failed(m)) if m.contains("without a value")));
    }

    #[test]
    fn the_functions_of_the_spec_exist_in_the_script() {
        let h = host();
        let id = h
            .compile(spec(&["a"], Source::Expression("[avg(a, 3), round(2.5), round(-2.5), bit(5, 2), bits(0xABCD, 4, 8), scale(a, 0, 10, 0, 100), clamp(a, 0, 1)].join()".into())))
            .unwrap();
        assert_eq!(run(&h, id, vec![num(5.0)]).unwrap().value, JsVal::Str("4,3,-3,true,188,50,1".into()));
    }

    #[test]
    fn syntax_errors_say_where_in_the_users_text() {
        let h = host();
        let e = h.compile(spec(&["a"], Source::Expression("a +\n* 2".into()))).unwrap_err();
        assert!(e.contains("line 2"), "{e}");
        let e = h.compile(spec(&["a"], Source::Body("let x = 1;\nreturn x +;".into()))).unwrap_err();
        assert!(e.contains("line 2"), "{e}");
        // a reference error is found when it runs
        let id = h.compile(spec(&["a"], Source::Expression("a + nosuch".into()))).unwrap();
        assert!(matches!(run(&h, id, vec![num(1.0)]), Err(JsError::Failed(m)) if m.contains("nosuch")));
    }

    #[test]
    fn dynamic_code_is_impossible() {
        let h = host();
        for src in [
            "eval('1')",
            "new Function('return 1')()",
            "(function(){}).constructor('return 1')()",
            "[].constructor.constructor('return 1')()",
            "(async function(){}).constructor('return 1')",
            "Reflect.construct(Function, ['return 1'])()",
            "globalThis.Function('return 1')()",
            "Object.getPrototypeOf(function(){}).constructor('return 1')()",
        ] {
            let id = h.compile(spec(&[], Source::Expression(src.into())));
            let r = id.map_err(JsError::Failed).and_then(|id| run(&h, id, vec![]));
            assert!(r.is_err(), "{src} must fail, got {r:?}");
        }
    }

    #[test]
    fn nothing_but_the_allowed_globals_is_reachable() {
        let h = host();
        let id = h
            .compile(spec(&[], Source::Expression("Object.getOwnPropertyNames(globalThis).sort().join(',')".into())))
            .unwrap();
        let JsVal::Str(names) = run(&h, id, vec![]).unwrap().value else { panic!("a string") };
        let have: Vec<&str> = names.split(',').collect();
        let mut allowed: Vec<&str> = ALLOWED_GLOBALS.to_vec();
        allowed.extend([
            "globalThis",
            "__derive",
            "__run",
            "__run_shape",
            "__units_convert",
            "__time_local",
            "__ctx",
            "__setNow",
        ]);
        let extra: Vec<&&str> = have.iter().filter(|n| !allowed.contains(n)).collect();
        assert!(extra.is_empty(), "globals outside the allow-list: {extra:?}");
        for banned in [
            "fetch",
            "require",
            "process",
            "setTimeout",
            "setInterval",
            "XMLHttpRequest",
            "WebAssembly",
            "SharedArrayBuffer",
            "Atomics",
            "Intl",
            "import",
            "console",
            "print",
            "std",
            "os",
            "eval",
            "Function",
        ] {
            assert!(!have.contains(&banned), "{banned} is reachable");
        }
        for banned in
            ["fetch", "require", "process", "setTimeout", "console", "print", "WebAssembly", "Intl", "Atomics"]
        {
            let id = h.compile(spec(&[], Source::Expression(format!("typeof {banned}")))).unwrap();
            assert_eq!(run(&h, id, vec![]).unwrap().value, JsVal::Str("undefined".into()), "{banned}");
        }
    }

    #[test]
    fn date_and_random_are_deterministic() {
        let h = host();
        let id = h
            .compile(spec(
                &[],
                Source::Expression(
                    "[Date.now(), new Date().getTime(), ctx.now.getTime(), new Date(5).getTime()].join()".into(),
                ),
            ))
            .unwrap();
        assert_eq!(run(&h, id, vec![]).unwrap().value, JsVal::Str("1000,1000,1000,5".into()));
        let seq = |seed: u32| {
            let h = host();
            let id = h
                .compile(ScriptSpec {
                    inputs: vec![],
                    source: Source::Expression("[Math.random(), Math.random()].join()".into()),
                    seed,
                    persist: None,
                })
                .unwrap();
            let JsVal::Str(s) = run(&h, id, vec![]).unwrap().value else { panic!() };
            s
        };
        assert_eq!(seq(7), seq(7), "the same seed gives the same numbers");
        assert_ne!(seq(7), seq(8));
    }

    #[test]
    fn an_endless_loop_is_stopped_at_the_wall_time_and_the_host_goes_on() {
        let h = ScriptHost::new(JsLimits { wall: Duration::from_millis(30), ..JsLimits::default() });
        let spin = h.compile(spec(&[], Source::Body("while (true) {}".into()))).unwrap();
        let ok = h.compile(spec(&["a"], Source::Expression("a + 1".into()))).unwrap();
        let t = Instant::now();
        let r = run(&h, spin, vec![]);
        assert!(matches!(&r, Err(JsError::Limit(m)) if m.contains("longer than 30 ms")), "{r:?}");
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        // another script and the same one (a fresh context) still run
        assert_eq!(run(&h, ok, vec![num(1.0)]).unwrap().value, num(2.0));
        assert!(run(&h, spin, vec![]).is_err());
    }

    #[test]
    fn a_catastrophic_regex_is_stopped() {
        let h = ScriptHost::new(JsLimits { wall: Duration::from_millis(50), ..JsLimits::default() });
        let id = h
            .compile(spec(
                &[],
                Source::Expression("/^(a+)+$/.test('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa!')".into()),
            ))
            .unwrap();
        let t = Instant::now();
        assert!(matches!(run(&h, id, vec![]), Err(JsError::Limit(_))));
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    }

    #[test]
    fn a_memory_bomb_stops_at_the_heap_limit() {
        let h = ScriptHost::new(JsLimits { memory: 4 << 20, ..JsLimits::default() });
        let id = h
            .compile(spec(&[], Source::Body("const a = []; while (true) a.push(new Array(1000).fill(1));".into())))
            .unwrap();
        let r = run(&h, id, vec![]);
        assert!(
            matches!(&r, Err(JsError::Limit(m)) if m.contains("more than 4 MiB") || m.contains("memory limit") || m.contains("longer than")),
            "{r:?}"
        );
        let big = h.compile(spec(&[], Source::Expression("'x'.repeat(1 << 30).length".into()))).unwrap();
        assert!(run(&h, big, vec![]).is_err());
    }

    #[test]
    fn deep_recursion_is_a_stack_error_not_a_crash() {
        let h = host();
        let id =
            h.compile(spec(&[], Source::Body("function f(n) { return f(n + 1) + 1; } return f(0);".into()))).unwrap();
        let r = run(&h, id, vec![]);
        assert!(matches!(&r, Err(JsError::Limit(m)) if m.contains("stack")), "{r:?}");
    }

    #[test]
    fn a_huge_result_and_a_huge_state_are_refused() {
        let h = ScriptHost::new(JsLimits { output_max: 2048, ..JsLimits::default() });
        let out = h.compile(spec(&[], Source::Expression("'x'.repeat(100000)".into()))).unwrap();
        assert!(matches!(run(&h, out, vec![]), Err(JsError::Limit(m)) if m.contains("larger than the limit")));
        let h = host();
        let st = h.compile(spec(&[], Source::Body("ctx.state.big = 'x'.repeat(70000); return 1;".into()))).unwrap();
        assert!(matches!(run(&h, st, vec![]), Err(JsError::Limit(m)) if m.contains("64 KiB")));
    }

    #[test]
    fn prototype_pollution_stays_in_the_tag() {
        let h = host();
        let a = h
            .compile(spec(&[], Source::Body("Object.prototype.leak = 1; Array.prototype.leak = 2; return 0;".into())))
            .unwrap();
        let b = h
            .compile(spec(&[], Source::Expression("({}).leak === undefined && [].leak === undefined".into())))
            .unwrap();
        run(&h, a, vec![]).unwrap();
        assert_eq!(run(&h, b, vec![]).unwrap().value, JsVal::Bool(true), "another tag's context is untouched");
    }

    #[test]
    fn a_script_that_keeps_failing_is_suspended_then_runs_again() {
        let h = ScriptHost::new(JsLimits {
            suspend_after: 3,
            suspend_for: Duration::from_millis(100),
            ..JsLimits::default()
        });
        let id =
            h.compile(spec(&["a"], Source::Body("if (a < 0) throw new Error('negative'); return a;".into()))).unwrap();
        for _ in 0..3 {
            assert!(matches!(run(&h, id, vec![num(-1.0)]), Err(JsError::Failed(m)) if m.contains("negative")));
        }
        assert_eq!(run(&h, id, vec![num(1.0)]), Err(JsError::Suspended), "suspended even for a good input");
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(run(&h, id, vec![num(1.0)]).unwrap().value, num(1.0));
    }

    #[test]
    fn the_number_of_scripts_is_capped() {
        let h = ScriptHost::new(JsLimits { max_scripts: 2, ..JsLimits::default() });
        let a = h.compile(spec(&[], Source::Expression("1".into()))).unwrap();
        h.compile(spec(&[], Source::Expression("2".into()))).unwrap();
        assert!(h.compile(spec(&[], Source::Expression("3".into()))).unwrap_err().contains("at most 2 script tags"));
        h.forget(a);
        h.compile(spec(&[], Source::Expression("3".into()))).unwrap();
    }
}
