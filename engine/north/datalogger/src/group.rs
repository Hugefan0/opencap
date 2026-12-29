//! One log group at work: which tags it logs, when it fires and what the rows hold (`docs/spec/data-logger.md`
//! sections 3 and 4). Pure: readings come from a function, time is given.

use std::collections::HashMap;

use opentag_core::time::{Digits, Timestamp};

use opentag_core::config::logger::{CmpOp, CondMode, CondTerm, CondValue, Condition, Layout, LogGroup, LogTrigger};
use opentag_core::config::streams::QualityFilter;
use opentag_core::config::{Channel, DType};
use opentag_core::system_tags;
use opentag_core::value::{Quality, TagValue, Value};
use opentag_streams::catalog::{Catalog, Selector};

use crate::record::{Cell, ColType, Column, Record};

/// The largest integer a double holds exactly.
const EXACT: u64 = 1 << 53;

/// One tag a group logs.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub path: String,
    pub device: String,
    pub tag: String,
    /// The type of its wide column.
    pub column: ColType,
}

/// What was last logged of one item.
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    quality: Quality,
    value: Option<Value>,
}

/// One comparison of a condition, resolved against the running configuration.
#[derive(Debug, Clone)]
struct Term {
    device: String,
    tag: String,
    op: CmpOp,
    value: CondValue,
}

/// A condition of the group (spec section 4a), its tags resolved.
#[derive(Debug, Clone)]
enum Cond {
    Term(Term),
    And(Term, Term),
    Or(Term, Term),
}

impl Cond {
    fn terms(&self) -> Vec<&Term> {
        match self {
            Cond::Term(t) => vec![t],
            Cond::And(a, b) | Cond::Or(a, b) => vec![a, b],
        }
    }

    /// Does it hold? A tag that is not good (or not there, or of another kind than the value it is compared with) makes its
    /// term false, whatever the operator: bad quality is "the condition does not hold", never an error and never a row.
    fn holds(&self, values: &impl Readings) -> bool {
        match self {
            Cond::Term(t) => t.holds(values),
            Cond::And(a, b) => a.holds(values) && b.holds(values),
            Cond::Or(a, b) => a.holds(values) || b.holds(values),
        }
    }
}

impl Term {
    fn holds(&self, values: &impl Readings) -> bool {
        let Some(read) = values.read(&self.device, &self.tag) else { return false };
        let (Quality::Good, Some(v)) = (read.quality, read.value.as_ref()) else { return false };
        let ordered = |lhs: f64, rhs: f64| match self.op {
            _ if lhs.is_nan() => false,
            CmpOp::Eq => lhs == rhs,
            CmpOp::Ne => lhs != rhs,
            CmpOp::Lt => lhs < rhs,
            CmpOp::Le => lhs <= rhs,
            CmpOp::Gt => lhs > rhs,
            CmpOp::Ge => lhs >= rhs,
        };
        let equal = |same: bool| if self.op == CmpOp::Eq { same } else { self.op == CmpOp::Ne && !same };
        match (&self.value, v) {
            (CondValue::Number(n), v) => {
                let Some(lhs) = v.number() else { return false };
                n.as_f64().is_some_and(|rhs| ordered(lhs, rhs))
            }
            (CondValue::Bool(b), Value::Bool(x)) => equal(b == x),
            (CondValue::Bool(b), Value::Int(i)) => equal(*b == (*i != 0)),
            (CondValue::Bool(b), Value::UInt(u)) => equal(*b == (*u != 0)),
            (CondValue::Text(t), Value::Str(s)) => equal(t == s),
            _ => false,
        }
    }
}

/// What a trigger needs at run time, copied out of the spec.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Interval(i64),
    OnChange { deadband: f64, heartbeat_ms: Option<i64> },
    Condition { mode: CondMode, every_ms: i64 },
}

/// The window a group runs in (`run`): `start`, and with a `stop` the group goes on until it holds.
#[derive(Debug, Clone)]
struct Window {
    start: Cond,
    stop: Option<Cond>,
    open: bool,
    /// Whether `start` held at the last look: a window with a `stop` opens on the edge of `start`, not on its level.
    start_was: bool,
}

/// What the window says at a look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    Closed,
    Open,
    /// It opened at this look.
    Opened,
}

fn resolve_term(t: &CondTerm, types: &HashMap<String, (String, String, ColType)>) -> Result<Term, String> {
    let (device, tag, _) =
        types.get(&t.tag).ok_or_else(|| format!("the tag {} of a condition is not in the configuration", t.tag))?;
    Ok(Term { device: device.clone(), tag: tag.clone(), op: t.op, value: t.value.clone() })
}

fn resolve(c: &Condition, types: &HashMap<String, (String, String, ColType)>) -> Result<Cond, String> {
    Ok(match c {
        Condition::Term(t) => Cond::Term(resolve_term(t, types)?),
        Condition::And(a, b) => Cond::And(resolve_term(a, types)?, resolve_term(b, types)?),
        Condition::Or(a, b) => Cond::Or(resolve_term(a, types)?, resolve_term(b, types)?),
    })
}

#[derive(Debug)]
pub struct Group {
    spec: LogGroup,
    items: Vec<Item>,
    /// device id -> indices of its items.
    by_device: HashMap<String, Vec<usize>>,
    quality: QualityFilter,
    last: Vec<Option<Seen>>,
    /// Monotonic milliseconds of the last row.
    last_row: Option<i64>,
    kind: Kind,
    /// The condition of a `condition` trigger.
    when: Option<Cond>,
    /// Whether it held at the last look.
    when_held: bool,
    window: Option<Window>,
    /// The next timed firing: an interval group's, or a `while_true` group's while its condition holds.
    next_ms: Option<i64>,
}

/// The value of one tag of one device, as the tag store holds it.
pub trait Readings {
    fn read(&self, device: &str, tag: &str) -> Option<TagValue>;
}

impl<F: Fn(&str, &str) -> Option<TagValue>> Readings for F {
    fn read(&self, device: &str, tag: &str) -> Option<TagValue> {
        self(device, tag)
    }
}

/// `None` for an item whose tag is not in the running configuration (a wide column that stays empty).
fn read_item(item: &Item, values: &impl Readings) -> Option<TagValue> {
    if item.device.is_empty() {
        return None;
    }
    values.read(&item.device, &item.tag)
}

/// The tags the conditions of a group look at.
fn condition_tags(spec: &LogGroup) -> Vec<&str> {
    let trigger = match &spec.trigger {
        LogTrigger::Condition { when, .. } => Some(when),
        _ => None,
    };
    let run = spec.run.iter().flat_map(|run| [Some(&run.start), run.stop.as_ref()]);
    let mut out = Vec::new();
    for condition in std::iter::once(trigger).chain(run).flatten() {
        match condition {
            Condition::Term(t) => out.push(t.tag.as_str()),
            Condition::And(a, b) | Condition::Or(a, b) => out.extend([a.tag.as_str(), b.tag.as_str()]),
        }
    }
    out
}

/// Is `path` that of a system tag of the device `id`?
fn names_system_tag(path: &str, id: &str) -> bool {
    path.strip_prefix(id).and_then(|rest| rest.strip_prefix('/')).is_some_and(|tag| tag.starts_with('_'))
}

/// The wide column type of a tag: a scaled number is a float whatever it was on the wire. A `date` tag is a timestamp
/// column (D-470); the 8-bit and BCD dtypes are integers.
fn column_type(dtype: DType, scaled: bool) -> ColType {
    match dtype {
        DType::Bool => ColType::Bool,
        DType::String => ColType::Text,
        DType::Date => ColType::Time,
        DType::Float32 | DType::Float64 => ColType::Float,
        _ if scaled => ColType::Float,
        DType::Uint64 => ColType::Numeric,
        _ => ColType::Int,
    }
}

pub fn time_cell(t: Timestamp) -> String {
    t.rfc3339(Digits::Micros)
}

/// Never read since the start: there is nothing to say yet.
fn never_read(v: &TagValue) -> bool {
    v.quality == Quality::Stale && v.source_ts.is_none()
}

fn differs(prev: Option<&Seen>, now: &TagValue, deadband: f64) -> bool {
    if never_read(now) {
        return false;
    }
    let Some(prev) = prev else { return true };
    if prev.quality != now.quality {
        return true;
    }
    if now.quality != Quality::Good {
        return false;
    }
    let number = |v: &Value| match v {
        Value::Bool(_) => None,
        v => v.as_f64(),
    };
    match (&prev.value, &now.value) {
        (Some(a), Some(b)) => match (number(a), number(b)) {
            (Some(x), Some(y)) if x.is_nan() && y.is_nan() => false,
            (Some(x), Some(y)) => x.is_nan() || y.is_nan() || (y - x).abs() > deadband,
            _ => a != b,
        },
        (a, b) => a != b,
    }
}

fn finite(f: f64) -> Cell {
    f.is_finite().then(|| f.to_string())
}

/// `value` and `text` of a narrow row.
fn narrow_value(v: &Value) -> (Cell, Cell) {
    match v {
        Value::Bool(b) => (Some(u8::from(*b).to_string()), None),
        Value::Int(i) => (finite(*i as f64), (i.unsigned_abs() > EXACT).then(|| i.to_string())),
        Value::UInt(u) => (finite(*u as f64), (*u > EXACT).then(|| u.to_string())),
        Value::Float(f) => (finite(*f), None),
        Value::Str(s) => (None, Some(s.clone())),
        Value::List(_) => (None, Some(v.to_json().to_string())),
    }
}

/// The cell of a wide column; empty when the value is not of its kind.
fn wide_value(kind: ColType, v: &Value) -> Cell {
    match (kind, v) {
        (ColType::Bool, Value::Bool(b)) => Some(b.to_string()),
        (ColType::Bool, Value::Int(i)) => Some((*i != 0).to_string()),
        (ColType::Int, Value::Int(i)) => Some(i.to_string()),
        (ColType::Int, Value::UInt(u)) => i64::try_from(*u).ok().map(|i| i.to_string()),
        (ColType::Int, Value::Bool(b)) => Some(u8::from(*b).to_string()),
        (ColType::Int, Value::Float(f)) => {
            (f.is_finite() && f.fract() == 0.0 && f.abs() <= EXACT as f64).then(|| (*f as i64).to_string())
        }
        (ColType::Numeric, Value::UInt(u)) => Some(u.to_string()),
        (ColType::Numeric, Value::Int(i)) => (*i >= 0).then(|| i.to_string()),
        (ColType::Float, Value::Bool(b)) => Some(u8::from(*b).to_string()),
        (ColType::Float, v) => v.as_f64().and_then(finite),
        // a date tag's value is ISO 8601 text; the column is a timestamp
        (ColType::Time, Value::Str(s)) => opentag_core::dtypes::parse_date(s).map(time_cell),
        (ColType::Time, _) => None,
        (ColType::Text, Value::Str(s)) => Some(s.clone()),
        (ColType::Text, v) => Some(v.to_json().to_string()),
        _ => None,
    }
}

impl Group {
    /// Resolve the group's tags in the running channels (derived tags' virtual channels included).
    pub fn new(spec: LogGroup, channels: &[Channel]) -> Result<Group, String> {
        // path -> the device and the name in the tag store, and the column
        let mut types: HashMap<String, (String, String, ColType)> = HashMap::new();
        let system = spec.select.wants_system();
        let named = condition_tags(&spec);
        for ch in channels.iter().filter(|c| c.enabled) {
            for d in ch.devices.iter().filter(|d| d.enabled) {
                for t in d.tags.iter().filter(|t| t.enabled) {
                    // an array tag is one text column holding the JSON list (D-471): a column per element would
                    // change the table when the array's length does
                    let array = opentag_core::config::arrays::tag_dims(&d.driver, t).ok().flatten().is_some();
                    let column = if array {
                        ColType::Text
                    } else {
                        match t.scale_dtype() {
                            Some(d) => column_type(d, false),
                            None => column_type(t.dtype, t.scale.is_some()),
                        }
                    };
                    types.insert(format!("{}/{}", d.id, t.name), (d.id.clone(), t.name.clone(), column));
                }
                // most projects log none, and a device has some forty
                if system || named.iter().any(|tag| names_system_tag(tag, &d.id)) {
                    for t in system_tags::of_device(&ch.name, d) {
                        let column = column_type(t.dtype, false);
                        types.entry(format!("{}/{}", d.id, t.name)).or_insert((t.slot, t.slot_tag, column));
                    }
                }
            }
        }
        let item = |path: &str| {
            types.get(path).map(|(device, tag, column)| Item {
                path: path.to_string(),
                device: device.clone(),
                tag: tag.clone(),
                column: *column,
            })
        };
        let selector = Selector::new(&spec.select)?;
        let items: Vec<Item> = match spec.layout {
            // the order of `include` is the order of the columns; a tag that is not there keeps its (empty) column
            Layout::Wide => spec
                .select
                .include
                .iter()
                .map(|p| {
                    item(p).unwrap_or_else(|| Item {
                        path: p.clone(),
                        device: String::new(),
                        tag: String::new(),
                        column: ColType::Text,
                    })
                })
                .collect(),
            Layout::Narrow => {
                let mut catalog = Catalog::from_channels(channels);
                if system {
                    catalog = catalog.with_system_tags(channels);
                }
                selector.resolve(&catalog).into_iter().filter_map(|i| item(&catalog.get(i)?.path)).collect()
            }
        };
        let mut by_device: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, it) in items.iter().enumerate().filter(|(_, it)| !it.device.is_empty()) {
            by_device.entry(it.device.clone()).or_default().push(i);
        }
        let last = vec![None; items.len()];
        let (kind, when) = match &spec.trigger {
            LogTrigger::Interval { every_ms } => (Kind::Interval(*every_ms), None),
            LogTrigger::OnChange { deadband, heartbeat_ms } => {
                (Kind::OnChange { deadband: *deadband, heartbeat_ms: *heartbeat_ms }, None)
            }
            LogTrigger::Condition { when, mode, every_ms } => {
                (Kind::Condition { mode: *mode, every_ms: every_ms.unwrap_or(1000) }, Some(resolve(when, &types)?))
            }
        };
        let window = match &spec.run {
            Some(run) => Some(Window {
                start: resolve(&run.start, &types)?,
                stop: run.stop.as_ref().map(|c| resolve(c, &types)).transpose()?,
                open: false,
                start_was: false,
            }),
            None => None,
        };
        Ok(Group {
            quality: selector.quality(),
            spec,
            items,
            by_device,
            last,
            last_row: None,
            kind,
            when,
            when_held: false,
            window,
            next_ms: None,
        })
    }

    pub fn spec(&self) -> &LogGroup {
        &self.spec
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn devices(&self) -> impl Iterator<Item = &str> {
        self.by_device.keys().map(String::as_str)
    }

    /// The devices whose changes this group has to see: those of its tags when it logs on change, and those of the tags of
    /// its conditions (the trigger's and the window's).
    pub fn watched_devices(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        if matches!(self.kind, Kind::OnChange { .. }) {
            out.extend(self.devices());
        }
        let conditions =
            self.when.iter().chain(self.window.iter().flat_map(|w| std::iter::once(&w.start).chain(&w.stop)));
        for term in conditions.flat_map(Cond::terms) {
            if !out.contains(&term.device.as_str()) {
                out.push(term.device.as_str());
            }
        }
        out
    }

    /// When the group next has to be looked at: its next timed firing, or the heartbeat of an on_change group.
    pub fn due_at(&self) -> Option<i64> {
        let heartbeat = self.heartbeat_at().filter(|_| self.is_open());
        [self.next_ms, heartbeat].into_iter().flatten().min()
    }

    /// When an on_change group's heartbeat is due.
    pub fn heartbeat_at(&self) -> Option<i64> {
        match self.kind {
            Kind::OnChange { heartbeat_ms: Some(h), .. } => self.last_row.map(|t| t.saturating_add(h)),
            _ => None,
        }
    }

    /// Whether the group is inside its `run` window (`None`: it has none and always runs).
    pub fn window_open(&self) -> Option<bool> {
        self.window.as_ref().map(|w| w.open)
    }

    fn is_open(&self) -> bool {
        self.window.as_ref().is_none_or(|w| w.open)
    }

    /// Whether the condition of a `condition` trigger held at the last look (`None`: the trigger has none).
    pub fn condition_holds(&self) -> Option<bool> {
        self.when.as_ref().map(|_| self.when_held)
    }

    /// The logger starts (or restarts at a reload) at `now_ms`: take what the conditions say now as the starting point, which
    /// is no edge, and set the first timed firing one period away.
    pub fn start(&mut self, values: &impl Readings, now_ms: i64) {
        if let Some(w) = self.window.as_mut() {
            (w.open, w.start_was) = (false, false);
        }
        self.when_held = self.when.as_ref().is_some_and(|c| c.holds(values));
        self.look_at_window(values, now_ms);
        self.next_ms = match (self.kind, self.is_open()) {
            (Kind::Interval(every), true) => Some(now_ms + every),
            (Kind::Condition { mode: CondMode::WhileTrue, every_ms }, true) if self.when_held => {
                Some(now_ms + every_ms)
            }
            _ => None,
        };
    }

    /// Ask the window whether it is open, and begin or end the group's run when that changes.
    fn look_at_window(&mut self, values: &impl Readings, now_ms: i64) -> Gate {
        let Some(w) = self.window.as_mut() else { return Gate::Open };
        let start = w.start.holds(values);
        let rising = start && !w.start_was;
        w.start_was = start;
        let was = w.open;
        w.open = match &w.stop {
            // no stop: the group runs while `start` holds
            None => start,
            // with a stop: `start` makes it run (on its edge, so a stop is not undone by a start that is still true), and
            // `stop` ends it
            Some(stop) => {
                let stopped = stop.holds(values);
                if was {
                    !stopped
                } else {
                    rising && !stopped
                }
            }
        };
        match (was, w.open) {
            (false, true) => {
                self.begin(now_ms);
                Gate::Opened
            }
            (true, false) => {
                self.end();
                Gate::Closed
            }
            (true, true) => Gate::Open,
            (false, false) => Gate::Closed,
        }
    }

    /// The window opens: as when the logger starts, an on_change group logs everything it sees once more and an interval
    /// group's first row is one period away.
    fn begin(&mut self, now_ms: i64) {
        self.last.fill(None);
        self.last_row = None;
        self.next_ms = match self.kind {
            Kind::Interval(every) => Some(now_ms + every),
            _ => None,
        };
    }

    /// The window closes: nothing is timed.
    fn end(&mut self) {
        self.next_ms = None;
        self.last_row = None;
    }

    /// The next timed firing is due: schedule the one after it (a missed period is skipped, never made up).
    fn timed_due(&mut self, every: i64, now_ms: i64) -> bool {
        match self.next_ms {
            Some(next) if next <= now_ms => {
                self.next_ms = Some(next + ((now_ms - next) / every + 1) * every);
                true
            }
            _ => false,
        }
    }

    /// Every tag of the group (an interval firing or a heartbeat). `None` while none of them has ever been read.
    pub fn fire(&mut self, values: &impl Readings, now_ms: i64, now: Timestamp) -> Option<Record> {
        let read: Vec<Option<TagValue>> = self.items.iter().map(|it| read_item(it, values)).collect();
        if !read.iter().flatten().any(|v| !never_read(v)) {
            return None;
        }
        let all: Vec<usize> = (0..self.items.len()).collect();
        self.record(&all, &read, now_ms, now)
    }

    /// Time has passed: the group's timers (an interval, a `while_true` period, a heartbeat) are looked at.
    pub fn tick(&mut self, values: &impl Readings, now_ms: i64, now: Timestamp) -> Option<Record> {
        self.step(None, values, now_ms, now)
    }

    /// Readings of `device` changed: an on_change group logs what moved, a condition is looked at again, and the window of
    /// the group may open or close.
    pub fn changed(&mut self, device: &str, values: &impl Readings, now_ms: i64, now: Timestamp) -> Option<Record> {
        self.step(Some(device), values, now_ms, now)
    }

    fn step(&mut self, device: Option<&str>, values: &impl Readings, now_ms: i64, now: Timestamp) -> Option<Record> {
        let gate = self.look_at_window(values, now_ms);
        let open = gate != Gate::Closed;
        match self.kind {
            Kind::Interval(every) => {
                if open && self.timed_due(every, now_ms) {
                    return self.fire(values, now_ms, now);
                }
                None
            }
            Kind::OnChange { deadband, heartbeat_ms } => {
                if !open {
                    return None;
                }
                match device {
                    // a window that has just opened logs every device, not only the one that opened it
                    Some(d) => self.on_change((gate != Gate::Opened).then_some(d), deadband, values, now_ms, now),
                    None if heartbeat_ms.is_some() && self.heartbeat_at().is_some_and(|t| t <= now_ms) => {
                        self.fire(values, now_ms, now)
                    }
                    None => None,
                }
            }
            Kind::Condition { mode, every_ms } => {
                let holds = self.when.as_ref().is_some_and(|c| c.holds(values));
                let rising = holds && !self.when_held;
                self.when_held = holds;
                if !open || !holds {
                    self.next_ms = None;
                    return None;
                }
                match mode {
                    CondMode::Rising => rising.then(|| self.fire(values, now_ms, now)).flatten(),
                    CondMode::WhileTrue => {
                        // it turns true (or the window opens while it holds): a row at once, then one a period
                        if rising || gate == Gate::Opened {
                            self.next_ms = Some(now_ms + every_ms);
                            return self.fire(values, now_ms, now);
                        }
                        let next = *self.next_ms.get_or_insert(now_ms + every_ms);
                        (next <= now_ms && self.timed_due(every_ms, now_ms))
                            .then(|| self.fire(values, now_ms, now))
                            .flatten()
                    }
                }
            }
        }
    }

    /// An on_change group looks at one device (`None`: at all of them): what moved beyond the deadband is logged.
    fn on_change(
        &mut self,
        device: Option<&str>,
        deadband: f64,
        values: &impl Readings,
        now_ms: i64,
        now: Timestamp,
    ) -> Option<Record> {
        let mine: Vec<usize> = match device {
            Some(d) => self.by_device.get(d)?.clone(),
            None => (0..self.items.len()).filter(|i| !self.items[*i].device.is_empty()).collect(),
        };
        let moved: Vec<usize> = mine
            .iter()
            .copied()
            .filter(|i| {
                read_item(&self.items[*i], values).is_some_and(|v| differs(self.last[*i].as_ref(), &v, deadband))
            })
            .collect();
        if moved.is_empty() {
            return None;
        }
        let logged = match self.spec.layout {
            Layout::Narrow => moved,
            Layout::Wide => (0..self.items.len()).collect(),
        };
        let mut read: Vec<Option<TagValue>> = vec![None; self.items.len()];
        for i in &logged {
            read[*i] = read_item(&self.items[*i], values);
        }
        self.record(&logged, &read, now_ms, now)
    }

    fn record(&mut self, logged: &[usize], read: &[Option<TagValue>], now_ms: i64, now: Timestamp) -> Option<Record> {
        let time = Some(time_cell(now));
        let (columns, rows) = match self.spec.layout {
            Layout::Narrow => {
                let [t, tag, value, text, quality] = self.spec.narrow_columns();
                let columns = vec![
                    Column::new(t, ColType::Time),
                    Column::new(tag, ColType::Text),
                    Column::new(value, ColType::Float),
                    Column::new(text, ColType::Text),
                    Column::new(quality, ColType::Text),
                ];
                let rows: Vec<Vec<Cell>> = logged
                    .iter()
                    .filter_map(|i| {
                        let v = read[*i].as_ref();
                        let q = v.map_or(Quality::Stale, |v| v.quality);
                        let wanted = match self.quality {
                            QualityFilter::Any => true,
                            QualityFilter::Good => q == Quality::Good,
                            QualityFilter::NotBad => matches!(q, Quality::Good | Quality::Stale),
                        };
                        let (value, text) = v
                            .filter(|v| v.quality == Quality::Good)
                            .and_then(|v| v.value.as_ref())
                            .map_or((None, None), narrow_value);
                        wanted.then(|| {
                            vec![time.clone(), Some(self.items[*i].path.clone()), value, text, Some(q.as_str().into())]
                        })
                    })
                    .collect();
                (columns, rows)
            }
            Layout::Wide => {
                let mut columns = vec![Column::new(self.spec.time_column(), ColType::Time)];
                columns.extend(self.items.iter().map(|it| Column::new(self.spec.wide_column(&it.path), it.column)));
                let mut row = vec![time.clone()];
                row.extend(self.items.iter().zip(read).map(|(it, v)| {
                    v.as_ref()
                        .filter(|v| v.quality == Quality::Good)
                        .and_then(|v| v.value.as_ref())
                        .and_then(|v| wide_value(it.column, v))
                }));
                (columns, vec![row])
            }
        };
        for i in logged {
            if let Some(v) = read[*i].as_ref().filter(|v| !never_read(v)) {
                self.last[*i] = Some(Seen { quality: v.quality, value: v.value.clone() });
            }
        }
        self.last_row = Some(now_ms);
        (!rows.is_empty()).then(|| Record {
            group: self.spec.id.clone(),
            table: self.spec.table.clone(),
            create: self.spec.create_table,
            columns,
            rows,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentag_core::config::{Device, Scale, Tag};
    use serde_json::json;
    use std::cell::RefCell;

    fn channels() -> Vec<Channel> {
        let scaled = Tag { scale: Some(Box::new(Scale::default())), ..Tag::new("SCALED", "e", DType::Int16) };
        let tags = vec![
            Tag::new("LEVEL", "a", DType::Float32),
            Tag::new("RUN", "b", DType::Bool),
            Tag::new("NAME", "c", DType::String),
            Tag::new("BIG", "d", DType::Uint64),
            scaled,
        ];
        let d = Device::new("P/D", "P", "D", "simulator", "192.0.2.1", 1, tags);
        vec![Channel::new("P", vec![d])]
    }

    fn spec(extra: serde_json::Value) -> LogGroup {
        let mut v = json!({"id": "g", "select": {"include": ["P/D/*"]}, "trigger": {"kind": "interval", "every_ms": 1000},
                           "destination": "db", "table": "t"});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        let g: LogGroup = serde_json::from_value(v).unwrap();
        g.validate("g").unwrap();
        g
    }

    #[derive(Default)]
    struct Values(RefCell<HashMap<String, TagValue>>);

    impl Values {
        fn good(&self, tag: &str, v: Value) {
            self.0.borrow_mut().insert(tag.into(), TagValue::good(v, at()));
        }
        fn bad(&self, tag: &str, q: Quality) {
            self.0.borrow_mut().insert(tag.into(), TagValue::bad(q, Some(at())));
        }
    }

    impl Readings for Values {
        fn read(&self, device: &str, tag: &str) -> Option<TagValue> {
            assert_eq!(device, "P/D");
            Some(self.0.borrow().get(tag).cloned().unwrap_or_else(|| TagValue::bad(Quality::Stale, None)))
        }
    }

    fn at() -> Timestamp {
        Timestamp::utc(2026, 12, 3, 10, 0, 0).unwrap()
    }

    fn row(cells: &[Option<&str>]) -> Vec<Cell> {
        cells.iter().map(|c| c.map(str::to_string)).collect()
    }

    const T: &str = "2026-12-03T10:00:00.000000Z";

    /// `select.system`, a pattern or a condition that names a system tag: it is read where the tag store has it.
    #[test]
    fn system_tags_are_logged_and_looked_at() {
        let slots = |g: &Group| -> Vec<(String, String, String)> {
            g.items().iter().map(|i| (i.path.clone(), i.device.clone(), i.tag.clone())).collect()
        };
        let error = ("P/D/_System._Error".to_string(), "P.D._System".to_string(), "_Error".to_string());
        let of = |select: serde_json::Value| Group::new(spec(json!({"select": select})), &channels()).unwrap();

        let with = slots(&of(json!({"include": ["P/D/LEVEL"], "system": true})));
        assert_eq!(with[0].0, "P/D/LEVEL");
        assert!(with.contains(&error) && with.iter().any(|i| i.0 == "P/D/_Statistics._RequestsOk"), "{with:?}");
        assert_eq!(slots(&of(json!({"include": ["P/D/LEVEL"]}))).len(), 1);
        assert_eq!(slots(&of(json!({"include": ["P/*/_System._Error"]}))), std::slice::from_ref(&error));
        let less = of(json!({"include": ["P/D/LEVEL"], "exclude": ["**/_Statistics.*"], "system": true}));
        assert!(less.items().iter().all(|i| !i.path.contains("_Statistics")));

        let wide = Group::new(
            spec(json!({"layout": "wide", "select": {"include": ["P/D/_System._LastGood", "P/D/_System._Error"]}})),
            &channels(),
        )
        .unwrap();
        let columns: Vec<_> = wide.items().iter().map(|i| (i.column, i.device.as_str())).collect();
        assert_eq!(columns, [(ColType::Time, "P.D._System"), (ColType::Bool, "P.D._System")]);

        let when = json!({"tag": "P/D/_System._Error", "op": "==", "value": true});
        let mut g = Group::new(spec(json!({"trigger": {"kind": "condition", "when": when}})), &channels()).unwrap();
        assert!(g.watched_devices().contains(&"P.D._System"));
        let failing = std::cell::Cell::new(false);
        let read = |device: &str, tag: &str| {
            let system = (device, tag) == ("P.D._System", "_Error");
            Some(TagValue::good(if system { Value::Bool(failing.get()) } else { Value::Int(1) }, at()))
        };
        g.start(&read, 0);
        assert!(g.changed("P.D._System", &read, 10, at()).is_none());
        failing.set(true);
        assert!(g.changed("P.D._System", &read, 20, at()).is_some(), "the device began to fail");
    }

    #[test]
    fn narrow_rows_of_an_interval_group() {
        let mut g = Group::new(spec(json!({})), &channels()).unwrap();
        let v = Values::default();
        assert!(g.fire(&v, 0, at()).is_none(), "nothing read yet");
        v.good("LEVEL", Value::Float(12.5));
        v.good("RUN", Value::Bool(true));
        v.good("NAME", Value::Str("a,\"b\"".into()));
        v.good("BIG", Value::UInt(u64::MAX));
        let r = g.fire(&v, 0, at()).unwrap();
        assert_eq!(
            r.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["time", "tag", "value", "text", "quality"]
        );
        assert_eq!(
            r.rows,
            [
                row(&[Some(T), Some("P/D/LEVEL"), Some("12.5"), None, Some("good")]),
                row(&[Some(T), Some("P/D/RUN"), Some("1"), None, Some("good")]),
                row(&[Some(T), Some("P/D/NAME"), None, Some("a,\"b\""), Some("good")]),
                row(&[
                    Some(T),
                    Some("P/D/BIG"),
                    Some("18446744073709552000"),
                    Some("18446744073709551615"),
                    Some("good")
                ]),
                row(&[Some(T), Some("P/D/SCALED"), None, None, Some("stale")]),
            ]
        );
        assert_eq!(Record::decode(&r.encode()).unwrap(), r);
        let mut good = Group::new(
            spec(json!({"select": {"include": ["P/D/LEVEL", "P/D/SCALED"], "quality": "good"}})),
            &channels(),
        )
        .unwrap();
        assert_eq!(good.fire(&v, 0, at()).unwrap().rows.len(), 1);
    }

    #[test]
    fn on_change_logs_what_moved_beyond_the_deadband_or_changed_quality() {
        let mut g = Group::new(
            spec(json!({"trigger": {"kind": "on_change", "deadband": 1.0, "heartbeat_ms": 5000}})),
            &channels(),
        )
        .unwrap();
        let v = Values::default();
        assert!(g.changed("P/D", &v, 0, at()).is_none());
        assert_eq!(g.heartbeat_at(), None);
        v.good("LEVEL", Value::Float(10.0));
        v.good("RUN", Value::Bool(false));
        assert_eq!(g.changed("P/D", &v, 100, at()).unwrap().rows.len(), 2, "the first values");
        assert_eq!(g.heartbeat_at(), Some(5100));
        v.good("LEVEL", Value::Float(11.0));
        assert!(g.changed("P/D", &v, 200, at()).is_none(), "within the deadband");
        v.good("LEVEL", Value::Float(11.1));
        assert_eq!(g.changed("P/D", &v, 300, at()).unwrap().rows.len(), 1, "against the value last logged");
        v.good("RUN", Value::Bool(true));
        assert_eq!(g.changed("P/D", &v, 400, at()).unwrap().rows[0][1].as_deref(), Some("P/D/RUN"), "any bool change");
        v.bad("LEVEL", Quality::BadComm);
        let r = g.changed("P/D", &v, 500, at()).unwrap();
        assert_eq!(r.rows, [row(&[Some(T), Some("P/D/LEVEL"), None, None, Some("bad_comm")])]);
        assert!(g.changed("P/D", &v, 600, at()).is_none(), "still bad");
        assert!(g.changed("Other/D", &v, 600, at()).is_none());
    }

    #[test]
    fn wide_rows_are_typed_and_complete() {
        let mut g = Group::new(
            spec(json!({"layout": "wide", "trigger": {"kind": "on_change"},
                        "select": {"include": ["P/D/RUN", "P/D/LEVEL", "P/D/BIG", "P/D/SCALED", "P/D/GONE"]},
                        "columns": {"P/D/RUN": "running"}})),
            &channels(),
        )
        .unwrap();
        let kinds: Vec<ColType> = g.items().iter().map(|i| i.column).collect();
        assert_eq!(kinds, [ColType::Bool, ColType::Float, ColType::Numeric, ColType::Float, ColType::Text]);
        let v = Values::default();
        v.good("RUN", Value::Bool(true));
        v.good("BIG", Value::UInt(u64::MAX));
        v.bad("LEVEL", Quality::BadComm);
        let r = g.changed("P/D", &v, 0, at()).unwrap();
        assert_eq!(
            r.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["time", "running", "level", "big", "scaled", "gone"]
        );
        assert_eq!(r.rows, [row(&[Some(T), Some("true"), None, Some("18446744073709551615"), None, None])]);
        assert!(g.changed("P/D", &v, 1, at()).is_none());
        v.good("LEVEL", Value::Float(f64::NAN));
        assert_eq!(g.changed("P/D", &v, 2, at()).unwrap().rows[0][2], None, "not a number is empty");
        assert!(g.changed("P/D", &v, 3, at()).is_none());
    }

    #[test]
    fn an_array_tag_is_one_text_column_holding_the_json_list() {
        let tags = vec![
            Tag::new("ROW", "40001[3]", DType::Int16),
            Tag { array: Some(vec![2, 2]), ..Tag::new("GRID", "40010", DType::Float32) },
        ];
        let d = Device::new("P/D", "P", "D", "modbus_tcp", "192.0.2.1", 502, tags);
        let channels = vec![Channel::new("P", vec![d])];
        let mut g = Group::new(
            spec(json!({"layout": "wide", "trigger": {"kind": "on_change"},
                        "select": {"include": ["P/D/ROW", "P/D/GRID"]}})),
            &channels,
        )
        .unwrap();
        let kinds: Vec<ColType> = g.items().iter().map(|i| i.column).collect();
        assert_eq!(kinds, [ColType::Text, ColType::Text]);
        let ints = |v: &[i64]| Value::List(v.iter().map(|i| Value::Int(*i)).collect());
        let v = Values::default();
        v.good("ROW", ints(&[1, -2, 3]));
        v.good("GRID", Value::List(vec![ints(&[1, 2]), ints(&[3, 4])]));
        let r = g.changed("P/D", &v, 0, at()).unwrap();
        assert_eq!(r.rows, [row(&[Some(T), Some("[1,-2,3]"), Some("[[1,2],[3,4]]")])]);
    }

    #[test]
    fn a_date_tag_is_a_timestamp_column_and_bcd_and_bytes_are_integers() {
        let tags = vec![
            Tag::new("WHEN", "f", DType::Date),
            Tag::new("BCD", "g", DType::Bcd16),
            Tag::new("BYTE", "h", DType::Int8),
        ];
        let d = Device::new("P/D", "P", "D", "simulator", "192.0.2.1", 1, tags);
        let channels = vec![Channel::new("P", vec![d])];
        let mut g = Group::new(
            spec(json!({"layout": "wide", "trigger": {"kind": "on_change"},
                        "select": {"include": ["P/D/WHEN", "P/D/BCD", "P/D/BYTE"]}})),
            &channels,
        )
        .unwrap();
        let kinds: Vec<ColType> = g.items().iter().map(|i| i.column).collect();
        assert_eq!(kinds, [ColType::Time, ColType::Int, ColType::Int]);
        let v = Values::default();
        v.good("WHEN", Value::Str("2026-11-16T10:15:00.250Z".into()));
        v.good("BCD", Value::Int(1234));
        v.good("BYTE", Value::Int(-5));
        let r = g.changed("P/D", &v, 0, at()).unwrap();
        assert_eq!(r.rows, [row(&[Some(T), Some("2026-11-16T10:15:00.250000Z"), Some("1234"), Some("-5")])]);
        v.good("WHEN", Value::Str("not a date".into()));
        assert_eq!(g.changed("P/D", &v, 1, at()).unwrap().rows[0][1], None, "never text in a timestamp column");
    }

    #[test]
    fn an_interval_group_logs_one_period_after_the_start_and_skips_missed_periods() {
        let mut g = Group::new(spec(json!({"select": {"include": ["P/D/LEVEL"]}})), &channels()).unwrap();
        let v = Values::default();
        g.start(&v, 0);
        assert_eq!((g.due_at(), g.window_open(), g.condition_holds()), (Some(1000), None, None));
        assert!(g.watched_devices().is_empty(), "an interval group needs no events");
        assert!(g.tick(&v, 1000, at()).is_none(), "nothing has been read yet");
        assert_eq!(g.due_at(), Some(2000));
        v.good("LEVEL", Value::Float(1.0));
        assert!(g.tick(&v, 1999, at()).is_none());
        assert!(g.tick(&v, 2000, at()).is_some());
        assert!(g.tick(&v, 5300, at()).is_some(), "late: one row");
        assert_eq!(g.due_at(), Some(6000), "and the missed periods are skipped");
    }

    // ---- conditions and windows (docs/spec/data-logger.md sections 4a and 4b): the clock is the `now_ms` the test passes,
    // the store is `Values`

    fn when(tag: &str, op: &str, value: serde_json::Value) -> serde_json::Value {
        json!({"tag": format!("P/D/{tag}"), "op": op, "value": value})
    }

    fn condition_group(trigger: serde_json::Value) -> Group {
        Group::new(spec(json!({"trigger": trigger, "select": {"include": ["P/D/LEVEL", "P/D/RUN"]}})), &channels())
            .unwrap()
    }

    fn tags_of(r: &Record) -> Vec<String> {
        r.rows.iter().map(|row| row[1].clone().unwrap()).collect()
    }

    #[test]
    fn a_rising_condition_logs_every_tag_once_per_edge_and_a_bad_quality_is_only_false() {
        let mut g = condition_group(json!({"kind": "condition", "when": when("LEVEL", ">", json!(10))}));
        let v = Values::default();
        g.start(&v, 0);
        assert_eq!((g.condition_holds(), g.window_open(), g.due_at()), (Some(false), None, None));
        assert_eq!(g.watched_devices(), ["P/D"]);
        v.good("LEVEL", Value::Float(5.0));
        v.good("RUN", Value::Bool(true));
        assert!(g.changed("P/D", &v, 100, at()).is_none(), "false: nothing");
        v.good("LEVEL", Value::Float(12.0));
        let r = g.changed("P/D", &v, 200, at()).expect("the edge logs");
        assert_eq!(tags_of(&r), ["P/D/LEVEL", "P/D/RUN"], "every tag of the group, not the ones that moved");
        v.good("LEVEL", Value::Float(13.0));
        assert!(g.changed("P/D", &v, 300, at()).is_none(), "still true: no second row");
        v.good("LEVEL", Value::Float(3.0));
        assert!(g.changed("P/D", &v, 400, at()).is_none(), "falling logs nothing");
        assert_eq!(g.condition_holds(), Some(false));
        // a tag that is not good makes the condition false: no row, no error, nothing extra
        v.bad("LEVEL", Quality::BadComm);
        assert!(g.changed("P/D", &v, 500, at()).is_none());
        v.bad("LEVEL", Quality::Stale);
        assert!(g.changed("P/D", &v, 600, at()).is_none());
        assert_eq!(g.condition_holds(), Some(false));
        v.good("LEVEL", Value::Float(20.0));
        assert!(g.changed("P/D", &v, 700, at()).is_some(), "false to true again");
        // true, then bad, then good and still above: that is false and then true, so an edge (documented)
        v.bad("LEVEL", Quality::BadComm);
        assert!(g.changed("P/D", &v, 800, at()).is_none());
        assert_eq!(g.condition_holds(), Some(false), "bad quality: the condition does not hold");
        v.good("LEVEL", Value::Float(20.0));
        assert!(g.changed("P/D", &v, 900, at()).is_some());
        // a tick changes nothing for an edge trigger, and nothing is timed
        assert!(g.tick(&v, 5_000, at()).is_none());
        assert_eq!(g.due_at(), None);
    }

    #[test]
    fn a_condition_that_already_holds_when_the_logger_starts_is_no_edge() {
        let mut g = condition_group(json!({"kind": "condition", "when": when("LEVEL", ">", json!(10))}));
        let v = Values::default();
        v.good("LEVEL", Value::Float(50.0));
        g.start(&v, 0);
        assert_eq!(g.condition_holds(), Some(true));
        assert!(g.changed("P/D", &v, 10, at()).is_none(), "no edge was seen");
        v.good("LEVEL", Value::Float(51.0));
        assert!(g.changed("P/D", &v, 20, at()).is_none());
        // not read yet when it starts: the first reading that makes it true is an edge
        let mut cold = condition_group(json!({"kind": "condition", "when": when("LEVEL", ">", json!(10))}));
        let none = Values::default();
        cold.start(&none, 0);
        assert!(cold.changed("P/D", &v, 30, at()).is_some());
        // while_true: its first row is one period after the start, like an interval group's
        let mut w = condition_group(
            json!({"kind": "condition", "mode": "while_true", "every_ms": 1000, "when": when("LEVEL", ">", json!(10))}),
        );
        w.start(&v, 0);
        assert_eq!(w.due_at(), Some(1000));
        assert!(w.tick(&v, 999, at()).is_none());
        assert!(w.tick(&v, 1000, at()).is_some());
    }

    #[test]
    fn a_while_true_condition_logs_at_once_then_each_period_and_stops_when_it_falls() {
        let mut g = condition_group(
            json!({"kind": "condition", "mode": "while_true", "every_ms": 1000, "when": when("LEVEL", ">", json!(10))}),
        );
        let v = Values::default();
        g.start(&v, 0);
        assert_eq!(g.due_at(), None, "nothing is timed while it is false");
        v.good("LEVEL", Value::Float(12.0));
        v.good("RUN", Value::Bool(true));
        assert!(g.changed("P/D", &v, 1000, at()).is_some(), "a row when it turns true");
        assert_eq!(g.due_at(), Some(2000));
        assert!(g.tick(&v, 1500, at()).is_none(), "not due");
        assert!(g.tick(&v, 2000, at()).is_some());
        assert_eq!(g.due_at(), Some(3000));
        // late by 2.5 periods: one row, the missed ones are skipped
        assert!(g.tick(&v, 5500, at()).is_some());
        assert_eq!(g.due_at(), Some(6000));
        // it falls: nothing more, nothing timed
        v.good("LEVEL", Value::Float(1.0));
        assert!(g.changed("P/D", &v, 5600, at()).is_none());
        assert_eq!(g.due_at(), None);
        assert!(g.tick(&v, 6000, at()).is_none());
        // bad quality is false too: the period does not log a row of values that cannot be trusted
        v.good("LEVEL", Value::Float(20.0));
        assert!(g.changed("P/D", &v, 7000, at()).is_some());
        v.bad("LEVEL", Quality::BadComm);
        assert!(g.changed("P/D", &v, 7100, at()).is_none());
        assert_eq!(g.due_at(), None);
        assert!(g.tick(&v, 8000, at()).is_none());
    }

    fn holds(g: &mut Group, v: &Values, ms: i64) -> bool {
        g.changed("P/D", v, ms, at());
        g.condition_holds().unwrap()
    }

    #[test]
    fn conditions_compare_numbers_bools_and_texts_and_join_two_terms() {
        let v = Values::default();
        let g = |when: serde_json::Value| {
            let mut g = condition_group(json!({"kind": "condition", "when": when}));
            g.start(&v, 0);
            g
        };
        v.good("LEVEL", Value::Float(5.0));
        v.good("RUN", Value::Bool(true));
        v.good("NAME", Value::Str("go".into()));
        v.good("BIG", Value::UInt(7));
        // every operator against a number; a bool compares as 0 and 1
        for (op, value, want) in [
            ("==", 5, true),
            ("==", 6, false),
            ("!=", 5, false),
            ("!=", 6, true),
            ("<", 6, true),
            ("<", 5, false),
            ("<=", 5, true),
            (">", 4, true),
            (">", 5, false),
            (">=", 5, true),
        ] {
            assert_eq!(holds(&mut g(when("LEVEL", op, json!(value))), &v, 1), want, "LEVEL {op} {value}");
        }
        assert!(holds(&mut g(when("RUN", "==", json!(1))), &v, 1), "a bool tag against a number");
        assert!(holds(&mut g(when("RUN", "==", json!(true))), &v, 1));
        assert!(!holds(&mut g(when("RUN", "!=", json!(true))), &v, 1));
        assert!(holds(&mut g(when("BIG", ">", json!(6.5))), &v, 1), "an unsigned integer against a fraction");
        // text: equal or not
        assert!(holds(&mut g(when("NAME", "==", json!("go"))), &v, 1));
        assert!(holds(&mut g(when("NAME", "!=", json!("stop"))), &v, 1));
        // a value of another kind than the one it is compared with is false, even for !=
        assert!(!holds(&mut g(when("NAME", ">", json!(1))), &v, 1), "text against a number");
        assert!(!holds(&mut g(when("NAME", "!=", json!(1))), &v, 1));
        assert!(!holds(&mut g(when("LEVEL", "==", json!("5"))), &v, 1), "a number against a text");
        assert!(!holds(&mut g(when("LEVEL", "!=", json!(true))), &v, 1), "a float against a bool");
        // not a number is false for every operator
        v.good("LEVEL", Value::Float(f64::NAN));
        for op in ["==", "!=", "<", "<=", ">", ">="] {
            assert!(!holds(&mut g(when("LEVEL", op, json!(1))), &v, 1), "NaN {op}");
        }
        v.good("LEVEL", Value::Float(5.0));
        // and, or
        let and = |a: serde_json::Value, b: serde_json::Value| json!({"and": [a, b]});
        let or = |a: serde_json::Value, b: serde_json::Value| json!({"or": [a, b]});
        let (hi, lo) = (when("LEVEL", ">", json!(1)), when("LEVEL", ">", json!(9)));
        assert!(holds(&mut g(and(hi.clone(), when("NAME", "==", json!("go")))), &v, 1));
        assert!(!holds(&mut g(and(hi.clone(), lo.clone())), &v, 1));
        assert!(holds(&mut g(or(lo.clone(), hi.clone())), &v, 1));
        assert!(!holds(&mut g(or(lo.clone(), when("RUN", "==", json!(false)))), &v, 1));
        // a term on a tag that is not good is false: `or` falls back on the other one, `and` fails
        v.bad("NAME", Quality::BadComm);
        assert!(!holds(&mut g(and(hi.clone(), when("NAME", "!=", json!("stop")))), &v, 1));
        assert!(holds(&mut g(or(when("NAME", "!=", json!("stop")), hi)), &v, 1));
    }

    #[test]
    fn a_condition_on_a_tag_that_is_not_in_the_configuration_is_refused() {
        let bad = |trigger: serde_json::Value, run: serde_json::Value| {
            Group::new(spec(json!({"trigger": trigger, "run": run})), &channels()).unwrap_err()
        };
        let ok = when("LEVEL", ">", json!(1));
        let gone = when("GONE", ">", json!(1));
        let e = bad(json!({"kind": "condition", "when": gone.clone()}), json!(null));
        assert!(e.contains("P/D/GONE") && e.contains("not in the configuration"), "{e}");
        let e = bad(json!({"kind": "interval", "every_ms": 1000}), json!({"start": ok.clone(), "stop": gone}));
        assert!(e.contains("P/D/GONE"), "{e}");
    }

    #[test]
    fn a_run_window_without_a_stop_runs_while_its_start_holds() {
        let mut g = Group::new(
            spec(json!({"trigger": {"kind": "interval", "every_ms": 1000}, "run": {"start": when("RUN", "==", json!(true))}})),
            &channels(),
        )
        .unwrap();
        let v = Values::default();
        g.start(&v, 0);
        assert_eq!((g.window_open(), g.due_at()), (Some(false), None), "closed: nothing is timed");
        assert_eq!(g.watched_devices(), ["P/D"], "the device of the start tag is watched though no tag changes a row");
        v.good("LEVEL", Value::Float(1.0));
        assert!(g.tick(&v, 1000, at()).is_none(), "a period that passes while it is closed logs nothing");
        v.good("RUN", Value::Bool(true));
        assert!(g.changed("P/D", &v, 1500, at()).is_none(), "opening is not a firing: the first row is a period away");
        assert_eq!((g.window_open(), g.due_at()), (Some(true), Some(2500)));
        assert!(g.tick(&v, 2400, at()).is_none());
        assert_eq!(g.tick(&v, 2500, at()).unwrap().rows.len(), 5, "every tag of the group, a tag never read as stale");
        v.good("RUN", Value::Bool(false));
        assert!(g.changed("P/D", &v, 2700, at()).is_none());
        assert_eq!((g.window_open(), g.due_at()), (Some(false), None));
        assert!(g.tick(&v, 3500, at()).is_none());
        // quality: a start tag that goes bad closes the window
        v.good("RUN", Value::Bool(true));
        g.changed("P/D", &v, 4000, at());
        assert_eq!(g.window_open(), Some(true));
        v.bad("RUN", Quality::BadComm);
        g.changed("P/D", &v, 4100, at());
        assert_eq!(g.window_open(), Some(false));
    }

    #[test]
    fn a_run_window_with_a_stop_opens_on_the_edge_of_start_and_closes_on_stop() {
        let mut g = Group::new(
            spec(json!({"trigger": {"kind": "interval", "every_ms": 1000},
                        "run": {"start": when("LEVEL", ">", json!(10)), "stop": when("RUN", "==", json!(true))}})),
            &channels(),
        )
        .unwrap();
        let v = Values::default();
        v.good("RUN", Value::Bool(false));
        v.good("LEVEL", Value::Float(12.0));
        g.start(&v, 0);
        assert_eq!(g.window_open(), Some(true), "start holds when the logger starts: it runs");
        v.good("RUN", Value::Bool(true));
        g.changed("P/D", &v, 100, at());
        assert_eq!((g.window_open(), g.due_at()), (Some(false), None), "stop ends it");
        v.good("RUN", Value::Bool(false));
        g.changed("P/D", &v, 200, at());
        assert_eq!(g.window_open(), Some(false), "start is still true, but it has no new edge");
        v.good("LEVEL", Value::Float(1.0));
        g.changed("P/D", &v, 300, at());
        v.good("LEVEL", Value::Float(11.0));
        g.changed("P/D", &v, 400, at());
        assert_eq!((g.window_open(), g.due_at()), (Some(true), Some(1400)), "a new edge of start opens it");
        // an edge of start while stop holds does not open it
        v.good("RUN", Value::Bool(true));
        g.changed("P/D", &v, 500, at());
        v.good("LEVEL", Value::Float(1.0));
        g.changed("P/D", &v, 600, at());
        v.good("LEVEL", Value::Float(30.0));
        g.changed("P/D", &v, 700, at());
        assert_eq!(g.window_open(), Some(false));
    }

    #[test]
    fn an_on_change_group_logs_everything_when_its_window_opens_and_nothing_while_it_is_closed() {
        let mut g = Group::new(
            spec(json!({"trigger": {"kind": "on_change", "heartbeat_ms": 5000},
                        "select": {"include": ["P/D/LEVEL", "P/D/RUN"]},
                        "run": {"start": when("NAME", "==", json!("go"))}})),
            &channels(),
        )
        .unwrap();
        let v = Values::default();
        g.start(&v, 0);
        v.good("LEVEL", Value::Float(1.0));
        assert!(g.changed("P/D", &v, 100, at()).is_none(), "closed");
        assert_eq!(g.due_at(), None, "no heartbeat while closed");
        v.good("RUN", Value::Bool(true));
        v.good("NAME", Value::Str("go".into()));
        let r = g.changed("P/D", &v, 200, at()).expect("it opens: what it sees is logged");
        assert_eq!(tags_of(&r), ["P/D/LEVEL", "P/D/RUN"]);
        assert_eq!(g.due_at(), Some(5200));
        v.good("LEVEL", Value::Float(2.0));
        assert_eq!(tags_of(&g.changed("P/D", &v, 300, at()).unwrap()), ["P/D/LEVEL"], "then only what moved");
        v.good("NAME", Value::Str("stop".into()));
        assert!(g.changed("P/D", &v, 400, at()).is_none());
        assert_eq!((g.window_open(), g.due_at()), (Some(false), None));
        v.good("LEVEL", Value::Float(3.0));
        assert!(g.changed("P/D", &v, 500, at()).is_none());
        assert!(g.tick(&v, 9000, at()).is_none());
        v.good("NAME", Value::Str("go".into()));
        let r = g.changed("P/D", &v, 600, at()).expect("opened again: everything once more, with the value now");
        assert_eq!(tags_of(&r), ["P/D/LEVEL", "P/D/RUN"]);
        assert_eq!(r.rows[0][2].as_deref(), Some("3"));
    }

    #[test]
    fn a_window_and_a_condition_trigger_work_together() {
        let mut g = Group::new(
            spec(json!({"trigger": {"kind": "condition", "when": when("LEVEL", ">", json!(10))},
                        "select": {"include": ["P/D/LEVEL"]},
                        "run": {"start": when("RUN", "==", json!(true))}})),
            &channels(),
        )
        .unwrap();
        let v = Values::default();
        g.start(&v, 0);
        v.good("LEVEL", Value::Float(20.0));
        assert!(g.changed("P/D", &v, 100, at()).is_none(), "the edge came while the window was closed: not logged");
        v.good("RUN", Value::Bool(true));
        assert!(g.changed("P/D", &v, 200, at()).is_none(), "and opening the window is not an edge");
        v.good("LEVEL", Value::Float(1.0));
        g.changed("P/D", &v, 300, at());
        v.good("LEVEL", Value::Float(30.0));
        assert!(g.changed("P/D", &v, 400, at()).is_some(), "an edge inside the window is");
        assert_eq!(g.watched_devices(), ["P/D"], "one device, listed once");
    }
}
