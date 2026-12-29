//! The protocol trace of the OPC UA server (D-783): what clients ask and what they get, for a few minutes, in memory.
//!
//! The stack has no hook for a request. What can be seen of one comes from two places, and [`Tracer`] puts them together:
//!
//! - the span the stack opens for every message ("Incoming request") and the events in it, read by [`layer`]: service,
//!   session, status of the answer and duration;
//! - the node manager of the tags ([`crate::translate::IndexedTags`]): the nodes of a request, their statuses and, when
//!   asked for, the values.
//!
//! The stack runs a service in a task of its own, outside the span, so the two halves of a request have no common id. They
//! are joined only when that is certain: one request of that session and service was in flight. Otherwise the nodes get an
//! entry of their own. What cannot be seen is left empty and named in the `note`, never guessed.
//!
//! While no trace runs, the node manager pays one relaxed load ([`Tracer::active`]) and the callsites of the stack are
//! switched off.

use std::collections::{HashMap, VecDeque};
use std::fmt::{self, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use opentag_core::time::{Digits, Span, Timestamp};
use serde_json::{json, Map, Value};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing::subscriber::Interest;
use tracing::{Event, Metadata, Subscriber};
use tracing_subscriber::filter::{Filtered, LevelFilter};
use tracing_subscriber::layer::{Context, Filter, Layer};
use tracing_subscriber::registry::LookupSpan;

use opentag_core::sync::lock;

/// The target of the events this crate adds inside the span of a request.
pub const TARGET: &str = "opentag_opcua_trace";
/// The `source` of every entry (#137).
pub const SOURCE: &str = "north.opcua_server.trace";

pub const DEFAULT_DURATION_S: u64 = 600;
pub const MAX_DURATION_S: u64 = 3600;
pub const DEFAULT_RATE: u32 = 500;
pub const MAX_RATE: u32 = 5000;
pub const DEFAULT_NODES: usize = 10;
pub const MAX_NODES: usize = 100;

/// The buffer holds this many entries and about this many bytes of text; the oldest go first.
const MAX_ENTRIES: usize = 10_000;
const MAX_BYTES: usize = 8 * 1024 * 1024;
/// Of a node id, a user name, a value.
const MAX_TEXT: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceOptions {
    pub duration_s: u64,
    pub max_entries_per_s: u32,
    /// Nodes named in one entry; the rest are counted.
    pub max_nodes: usize,
    pub include_values: bool,
}

impl Default for TraceOptions {
    fn default() -> Self {
        Self {
            duration_s: DEFAULT_DURATION_S,
            max_entries_per_s: DEFAULT_RATE,
            max_nodes: DEFAULT_NODES,
            include_values: false,
        }
    }
}

/// What the node manager is to collect of a request.
#[derive(Debug, Clone, Copy)]
pub struct Capture {
    pub max_nodes: usize,
    pub include_values: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeNote {
    pub node: String,
    pub status: Option<String>,
    pub value: Option<String>,
}

/// The nodes of one call of the node manager.
#[derive(Debug, Clone, Default)]
pub struct Detail {
    pub user: String,
    /// All the nodes the call had, of which `nodes` are the first.
    pub count: usize,
    pub nodes: Vec<NodeNote>,
}

impl Detail {
    fn add(&mut self, more: Detail, max_nodes: usize) {
        self.count += more.count;
        let room = max_nodes.saturating_sub(self.nodes.len());
        self.nodes.extend(more.nodes.into_iter().take(room));
    }

    fn size(&self) -> usize {
        self.user.len()
            + self
                .nodes
                .iter()
                .map(|n| {
                    n.node.len()
                        + n.status.as_ref().map_or(0, String::len)
                        + n.value.as_ref().map_or(0, String::len)
                        + 32
                })
                .sum::<usize>()
    }
}

/// `value` as text, cut at [`MAX_TEXT`] characters without writing all of a long one.
pub fn text(value: impl fmt::Debug) -> String {
    capped(format_args!("{value:?}"))
}

/// As [`text`] with `Display`.
pub fn shown(value: impl fmt::Display) -> String {
    capped(format_args!("{value}"))
}

fn capped(args: fmt::Arguments<'_>) -> String {
    struct Capped {
        out: String,
        room: usize,
    }
    impl fmt::Write for Capped {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            for c in s.chars() {
                if self.room == 0 {
                    self.out.push('…');
                    return Err(fmt::Error);
                }
                self.out.push(c);
                self.room -= 1;
            }
            Ok(())
        }
    }
    let mut capped = Capped { out: String::new(), room: MAX_TEXT };
    let _ = capped.write_fmt(args); // an error: it is long enough
    capped.out
}

fn stamp(at: Timestamp) -> String {
    at.rfc3339(Digits::Micros)
}

/// A request as the span of the stack shows it.
#[derive(Debug)]
struct Request {
    capture: u64,
    service: String,
    handle: u64,
    time: Timestamp,
    started: Instant,
    session: Option<u32>,
    user: Option<String>,
    status: Option<String>,
    /// The stack said that the request reached its service: the nodes can be joined to it.
    joined: bool,
}

/// The requests of one session and service that are in flight.
#[derive(Default)]
struct InFlight {
    count: u32,
    /// Two were in flight at once, so nodes cannot be told apart until none is.
    overlapped: bool,
    held: Option<Detail>,
}

struct Running {
    options: TraceOptions,
    started_at: Timestamp,
    ends_at: Timestamp,
    ends: Instant,
    by: String,
}

#[derive(Default)]
struct State {
    /// Counts the captures: what belongs to an earlier one is ignored.
    capture: u64,
    running: Option<Running>,
    last: Option<Value>,
    entries: VecDeque<(u64, usize, Value)>,
    bytes: usize,
    next_seq: u64,
    /// The second the rate limit counts in, and how many entries it has had.
    second: Option<(Instant, u32)>,
    dropped_now: u64,
    dropped_total: u64,
    in_flight: HashMap<(u32, String), InFlight>,
    users: HashMap<u32, String>,
}

impl State {
    fn keep(&mut self, mut entry: Map<String, Value>, size: usize) {
        self.next_seq += 1;
        entry.insert("seq".into(), self.next_seq.into());
        entry.insert("source".into(), SOURCE.into());
        let size = size + 256;
        self.bytes += size;
        self.entries.push_back((self.next_seq, size, Value::Object(entry)));
        while self.entries.len() > MAX_ENTRIES || self.bytes > MAX_BYTES {
            let Some((_, size, _)) = self.entries.pop_front() else { break };
            self.bytes -= size;
        }
    }

    /// Ends the second that the rate limit counts in when `now` is past it, and tells how many it had to drop.
    fn roll(&mut self, now: Instant) {
        if self.second.is_some_and(|(from, _)| now.duration_since(from) < Duration::from_secs(1)) {
            return;
        }
        self.second = None;
        self.tell_dropped();
    }

    fn tell_dropped(&mut self) {
        let n = std::mem::take(&mut self.dropped_now);
        if n == 0 {
            return;
        }
        let mut entry = Map::new();
        entry.insert("time".into(), stamp(Timestamp::now()).into());
        entry.insert("kind".into(), "dropped".into());
        entry.insert("dropped".into(), n.into());
        entry.insert("note".into(), format!("{n} entries dropped").into());
        self.keep(entry, 32);
    }

    /// The rate limit: whether one more entry may be made in this second.
    fn admit(&mut self, now: Instant) -> bool {
        let Some(limit) = self.running.as_ref().map(|r| r.options.max_entries_per_s) else { return false };
        self.roll(now);
        let (_, count) = self.second.get_or_insert((now, 0));
        if *count >= limit {
            self.dropped_now += 1;
            self.dropped_total += 1;
            return false;
        }
        *count += 1;
        true
    }

    fn nodes_entry(&mut self, session: u32, service: &str, detail: Detail, note: &str, now: Instant) {
        if !self.admit(now) {
            return;
        }
        let size = detail.size();
        let mut entry = Map::new();
        entry.insert("time".into(), stamp(Timestamp::now()).into());
        entry.insert("kind".into(), "nodes".into());
        entry.insert("service".into(), service.into());
        entry.insert("session".into(), session.into());
        entry.insert("note".into(), note.into());
        if let Some(user) = self.users.get(&session) {
            entry.insert("user".into(), user.clone().into());
        }
        put_nodes(&mut entry, detail);
        self.keep(entry, size);
    }

    fn request_entry(&mut self, request: Request, detail: Option<Detail>, note: Option<&str>, now: Instant) {
        if !self.admit(now) {
            return;
        }
        let publish = request.service == "Publish" && request.status.is_none();
        let note = note.map(str::to_string).or_else(|| unseen(&request).map(str::to_string));
        let user = request.user.or_else(|| request.session.and_then(|s| self.users.get(&s).cloned()));
        let size =
            detail.as_ref().map_or(0, Detail::size) + request.service.len() + note.as_ref().map_or(0, String::len);
        let mut entry = Map::new();
        entry.insert("time".into(), stamp(request.time).into());
        entry.insert("kind".into(), "request".into());
        entry.insert("service".into(), request.service.into());
        entry.insert("session".into(), request.session.into());
        entry.insert("user".into(), user.into());
        entry.insert("request_handle".into(), request.handle.into());
        entry.insert("status".into(), request.status.into());
        // the span of a Publish ends when it is queued, so it says nothing about the answer
        let ms = (!publish).then(|| now.duration_since(request.started).as_micros() as f64 / 1000.0);
        entry.insert("duration_ms".into(), ms.into());
        if let Some(note) = note {
            entry.insert("note".into(), note.into());
        }
        if let Some(detail) = detail {
            put_nodes(&mut entry, detail);
        }
        self.keep(entry, size);
    }
}

fn put_nodes(entry: &mut Map<String, Value>, detail: Detail) {
    let nodes: Vec<Value> = detail
        .nodes
        .into_iter()
        .map(|n| {
            let mut node = json!({"node": n.node});
            if let Some(status) = n.status {
                node["status"] = status.into();
            }
            if let Some(value) = n.value {
                node["value"] = value.into();
            }
            node
        })
        .collect();
    // the name the session was activated with, when the trace saw that, is better than the server's id of the user
    if !detail.user.is_empty() && entry.get("user").is_none_or(Value::is_null) {
        entry.insert("user".into(), detail.user.into());
    }
    entry.insert("node_count".into(), detail.count.into());
    entry.insert("nodes".into(), nodes.into());
}

/// Why something of a request is empty.
fn unseen(request: &Request) -> Option<&'static str> {
    let session_service = matches!(
        request.service.as_str(),
        "OpenSecureChannel"
            | "CloseSecureChannel"
            | "CreateSession"
            | "ActivateSession"
            | "CloseSession"
            | "GetEndpoints"
            | "FindServers"
    );
    match () {
        () if request.status.is_some() => None,
        () if request.service == "Publish" => Some("the answer to a Publish is not visible"),
        () if session_service => Some("the status of this answer is not visible"),
        () if !request.joined => Some("refused before its service ran; the status is not visible"),
        () => Some("the status of this answer is not visible"),
    }
}

/// The trace of one server. There is one, [`global`].
#[derive(Default)]
pub struct Tracer {
    active: AtomicBool,
    state: Mutex<Option<Box<State>>>,
}

/// The trace of this process. Nothing of it is written to disk, so it does not survive a restart.
pub fn global() -> &'static Tracer {
    static TRACER: Tracer = Tracer { active: AtomicBool::new(false), state: Mutex::new(None) };
    &TRACER
}

impl Tracer {
    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(lock(&self.state).get_or_insert_with(Box::default))
    }

    /// Whether a trace runs: what the read path asks.
    #[inline]
    pub fn active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// What to collect of a request; `None` while no trace runs.
    #[inline]
    pub fn capture(&'static self) -> Option<Capture> {
        if !self.active() {
            return None;
        }
        self.with(|s| {
            s.running
                .as_ref()
                .map(|r| Capture { max_nodes: r.options.max_nodes, include_values: r.options.include_values })
        })
    }

    /// Begin a trace of `options.duration_s` seconds, on an empty buffer. `Err`: one runs already. Inside a runtime it ends
    /// by itself on time; without one, at the first use after that.
    pub fn start(&'static self, options: TraceOptions, by: &str) -> Result<Value, &'static str> {
        let now = Instant::now();
        let capture = self.with(|s| {
            expire(s, now);
            if s.running.is_some() {
                return Err("a trace runs already: stop it first");
            }
            let started_at = Timestamp::now();
            let length = Duration::from_secs(options.duration_s);
            s.capture += 1;
            s.entries.clear();
            s.bytes = 0;
            s.second = None;
            s.dropped_now = 0;
            s.dropped_total = 0;
            s.in_flight.clear();
            s.users.clear();
            s.last = None;
            s.running = Some(Running {
                options,
                started_at,
                ends_at: started_at + Span::from_secs(options.duration_s as i64),
                ends: now + length,
                by: by.to_string(),
            });
            Ok(s.capture)
        })?;
        self.switch(true);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                tokio::time::sleep(Duration::from_secs(options.duration_s)).await;
                self.end(Some(capture));
            });
        }
        Ok(self.status())
    }

    /// End the trace. What was caught stays readable until the next one starts.
    pub fn stop(&self) -> Value {
        self.end(None);
        self.status()
    }

    fn end(&self, only: Option<u64>) {
        let ended = self.with(|s| {
            if only.is_some_and(|c| c != s.capture) || s.running.is_none() {
                return false;
            }
            finish(s);
            true
        });
        if ended {
            self.switch(false);
        }
    }

    /// The stack's callsites are asked again, so that they cost nothing while no trace runs.
    fn switch(&self, on: bool) {
        self.active.store(on, Ordering::SeqCst);
        tracing::callsite::rebuild_interest_cache();
    }

    fn checked<R>(&self, f: impl FnOnce(&mut State, Instant) -> R) -> R {
        let now = Instant::now();
        let (result, ended) = self.with(|s| {
            let ended = expire(s, now);
            (f(s, now), ended)
        });
        if ended {
            self.switch(false);
        }
        result
    }

    pub fn status(&self) -> Value {
        self.checked(|s, now| {
            s.roll(now);
            status_of(s)
        })
    }

    /// The status, the entries after `after` (at most `limit`, the oldest first) and `next`, the `after` of the next read.
    pub fn read(&self, after: u64, limit: usize) -> Value {
        self.checked(|s, now| {
            s.roll(now);
            let items: Vec<Value> =
                s.entries.iter().filter(|(seq, ..)| *seq > after).take(limit).map(|(_, _, e)| e.clone()).collect();
            let next = items.last().and_then(|e| e["seq"].as_u64()).unwrap_or(after.min(s.next_seq));
            let mut out = status_of(s);
            out["items"] = items.into();
            out["next"] = next.into();
            out
        })
    }

    /// The stack handed a request to its service: from now on its nodes can be joined to it.
    fn reached(&self, request: &mut Request, session: u32) {
        request.session = Some(session);
        let service = request.service.clone();
        self.checked(|s, now| {
            if request.capture != s.capture || s.running.is_none() {
                return;
            }
            request.joined = true;
            let slot = s.in_flight.entry((session, service.clone())).or_default();
            slot.count += 1;
            if slot.count > 1 {
                slot.overlapped = true;
                if let Some(held) = slot.held.take() {
                    s.nodes_entry(session, &service, held, OVERLAPPED, now);
                }
            }
        });
    }

    /// The nodes a call of the node manager had. `services` are the requests that make such a call, the usual one first.
    pub fn nodes(&self, session: u32, services: &[&str], detail: Detail) {
        if detail.count == 0 {
            return;
        }
        self.checked(|s, now| {
            let Some(max_nodes) = s.running.as_ref().map(|r| r.options.max_nodes) else { return };
            let mut found = services.iter().filter(|name| s.in_flight.contains_key(&(session, name.to_string())));
            let (first, second) = (found.next(), found.next());
            match (first, second) {
                (Some(&name), None) => {
                    let Some(slot) = s.in_flight.get_mut(&(session, name.to_string())) else { return };
                    if slot.overlapped {
                        s.nodes_entry(session, name, detail, OVERLAPPED, now);
                    } else {
                        slot.held
                            .get_or_insert_with(|| Detail { user: detail.user.clone(), ..Detail::default() })
                            .add(detail, max_nodes);
                    }
                }
                (Some(_), Some(_)) => s.nodes_entry(session, services[0], detail, OVERLAPPED, now),
                (None, _) => s.nodes_entry(
                    session,
                    services[0],
                    detail,
                    "made by another request of the session, or by one that was running when the trace began",
                    now,
                ),
            }
        });
    }

    /// The span of a request ended: its entry is made.
    fn done(&self, request: Request) {
        self.checked(|s, now| {
            if request.capture != s.capture || s.running.is_none() {
                return;
            }
            let mut detail = None;
            let mut note = None;
            if let Some(session) = request.session.filter(|_| request.joined) {
                let key = (session, request.service.clone());
                if let Some(slot) = s.in_flight.get_mut(&key) {
                    slot.count -= 1;
                    detail = slot.held.take();
                    if slot.overlapped {
                        note = Some("others of this session and service ran at the same time: nodes are in entries of their own");
                    }
                    if slot.count == 0 {
                        s.in_flight.remove(&key);
                    }
                }
            }
            if let (Some(session), Some(user)) = (request.session, request.user.as_ref()) {
                s.users.insert(session, user.clone());
            }
            s.request_entry(request, detail, note, now);
        });
    }

    fn capture_number(&self) -> Option<u64> {
        self.with(|s| s.running.as_ref().map(|_| s.capture))
    }
}

const OVERLAPPED: &str = "of one of several requests of this session and service that ran at the same time";

fn finish(s: &mut State) {
    let now = Instant::now();
    let held: Vec<_> = s.in_flight.drain().filter_map(|(key, slot)| slot.held.map(|held| (key, held))).collect();
    for ((session, service), detail) in held {
        s.nodes_entry(session, &service, detail, "the request had not been answered when the trace ended", now);
    }
    s.tell_dropped();
    s.last = Some(status_of(s));
    if let Some(last) = &mut s.last {
        last["running"] = false.into();
    }
    s.running = None;
}

fn expire(s: &mut State, now: Instant) -> bool {
    if s.running.as_ref().is_some_and(|r| now >= r.ends) {
        finish(s);
        return true;
    }
    false
}

fn status_of(s: &State) -> Value {
    let mut out = match &s.running {
        Some(r) => json!({
            "running": true,
            "started_at": stamp(r.started_at),
            "ends_at": stamp(r.ends_at),
            "started_by": r.by,
            "options": {
                "duration_s": r.options.duration_s,
                "max_entries_per_s": r.options.max_entries_per_s,
                "max_nodes": r.options.max_nodes,
                "include_values": r.options.include_values,
            },
        }),
        None => s.last.clone().unwrap_or_else(
            || json!({"running": false, "started_at": null, "ends_at": null, "started_by": null, "options": null}),
        ),
    };
    out["source"] = SOURCE.into();
    out["entries"] = s.entries.len().into();
    out["dropped"] = s.dropped_total.into();
    out["last_seq"] = s.next_seq.into();
    out
}

// ------------------------------------------------------------------------------------------------ the tracing layer

/// What the stack writes while it handles a request: its two session modules, and this crate's own events.
fn wanted(meta: &Metadata<'_>) -> bool {
    matches!(meta.target(), "opcua_server::session::controller" | "opcua_server::session::manager" | TARGET)
}

/// Lets the layer see what it wants, and only while a trace runs.
pub struct WhileTracing(&'static Tracer);

impl<S> Filter<S> for WhileTracing {
    fn enabled(&self, meta: &Metadata<'_>, _: &Context<'_, S>) -> bool {
        self.0.active() && wanted(meta)
    }

    fn callsite_enabled(&self, meta: &'static Metadata<'static>) -> Interest {
        if self.0.active() && wanted(meta) {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(if self.0.active() { LevelFilter::DEBUG } else { LevelFilter::OFF })
    }
}

pub struct TraceLayer(&'static Tracer);

/// The layer to put on the subscriber of the process.
pub fn layer<S>() -> Filtered<TraceLayer, WhileTracing, S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    TraceLayer(global()).with_filter(WhileTracing(global()))
}

#[derive(Default)]
struct Fields {
    message: String,
    request_type: String,
    status_code: Option<String>,
    status: Option<String>,
    user: Option<String>,
    session: Option<u64>,
    request_handle: u64,
}

impl Visit for Fields {
    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            "request_handle" => self.request_handle = value,
            "session" => self.session = Some(value),
            _ => {}
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "status" => self.status = Some(value.to_string()),
            "user" => self.user = Some(shown(value)),
            "message" => self.message = shown(value),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        match field.name() {
            "message" => self.message = text(value),
            "request_type" => self.request_type = text(value),
            "status_code" => self.status_code = Some(text(value)),
            "request_handle" => self.request_handle = format!("{value:?}").parse().unwrap_or_default(),
            _ => {}
        }
    }
}

/// The number of a session, at the end of a message: `7`, or `ns=1;i=7`.
fn session_number(message: &str, after: &str) -> Option<u32> {
    let rest = message.strip_prefix(after)?;
    rest.rsplit('=').next()?.trim().parse().ok()
}

/// What one event says about the request it belongs to.
fn note_event(tracer: &Tracer, request: &mut Request, fields: Fields) {
    let message = fields.message.as_str();
    if let Some(user) = fields.user.filter(|u| !u.is_empty()) {
        request.user = Some(user);
    }
    if let Some(session) = fields.session.and_then(|s| u32::try_from(s).ok()) {
        request.session = Some(session);
    }
    if let Some(status) = fields.status {
        request.status = Some(status);
    }
    if let Some(session) = session_number(message, "Received request on session ") {
        tracer.reached(request, session);
    } else if message.starts_with("Sending response of type ") {
        request.status = fields.status_code;
    } else if let Some(session) = session_number(message, "Created new session with ID ") {
        (request.session, request.status) = (Some(session), Some("Good".into()));
    } else if let Some(session) = session_number(message, "Closed session with ID ") {
        (request.session, request.status) = (Some(session), Some("Good".into()));
    } else if message.starts_with("activate session, rejected") || message.starts_with("close_session rejected") {
        request.status = Some("BadSecureChannelIdInvalid".into());
    } else if message.starts_with("activate_session, Endpoint") {
        request.status = Some("BadTcpEndpointUrlInvalid".into());
    }
}

impl<S> Layer<S> for TraceLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attributes: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        if attributes.metadata().name() != "Incoming request" {
            return;
        }
        let (Some(span), Some(capture)) = (ctx.span(id), self.0.capture_number()) else { return };
        let mut fields = Fields::default();
        attributes.record(&mut fields);
        // these two are answered with Good by the stack whatever they ask
        let status = matches!(fields.request_type.as_str(), "GetEndpoints" | "FindServers").then(|| "Good".to_string());
        span.extensions_mut().insert(Request {
            capture,
            service: fields.request_type,
            handle: fields.request_handle,
            time: Timestamp::now(),
            started: Instant::now(),
            session: None,
            user: None,
            status,
            joined: false,
        });
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let Some(scope) = ctx.event_scope(event) else { return };
        for span in scope {
            let mut extensions = span.extensions_mut();
            if let Some(request) = extensions.get_mut::<Request>() {
                let mut fields = Fields::default();
                event.record(&mut fields);
                note_event(self.0, request, fields);
                return;
            }
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else { return };
        let request = span.extensions_mut().remove::<Request>();
        if let Some(request) = request {
            self.0.done(request);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracer(options: TraceOptions) -> &'static Tracer {
        let tracer: &'static Tracer = Box::leak(Box::default());
        tracer.start(options, "ada").unwrap();
        tracer
    }

    fn request(tracer: &Tracer, service: &str) -> Request {
        Request {
            capture: tracer.capture_number().unwrap(),
            service: service.into(),
            handle: 1,
            time: Timestamp::now(),
            started: Instant::now(),
            session: None,
            user: None,
            status: None,
            joined: false,
        }
    }

    fn detail(node: &str) -> Detail {
        Detail {
            user: "ANONYMOUS".into(),
            count: 1,
            nodes: vec![NodeNote { node: node.into(), status: Some("Good".into()), value: None }],
        }
    }

    fn items(tracer: &Tracer) -> Vec<Value> {
        tracer.read(0, 1000)["items"].as_array().unwrap().clone()
    }

    #[test]
    fn over_the_limit_of_a_second_the_entries_are_counted_in_one_entry() {
        let tracer = tracer(TraceOptions { max_entries_per_s: 3, ..TraceOptions::default() });
        for _ in 0..10 {
            tracer.done(request(tracer, "Read"));
        }
        assert_eq!(items(tracer).len(), 3);
        assert_eq!(tracer.status()["dropped"], 7);
        let stopped = tracer.stop();
        assert_eq!((stopped["dropped"].as_u64(), stopped["entries"].as_u64()), (Some(7), Some(4)));
        let last = items(tracer).pop().unwrap();
        assert_eq!((last["kind"].as_str(), last["note"].as_str()), (Some("dropped"), Some("7 entries dropped")));
    }

    #[test]
    fn the_nodes_join_their_request_when_one_is_in_flight() {
        let tracer = tracer(TraceOptions::default());
        let mut read = request(tracer, "Read");
        tracer.reached(&mut read, 7);
        tracer.nodes(7, &["Read"], detail("ns=2;s=A"));
        read.status = Some("Good".into());
        tracer.done(read);
        let got = items(tracer);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0]["kind"].as_str(), got[0]["nodes"][0]["node"].as_str()), (Some("request"), Some("ns=2;s=A")));
        assert_eq!((got[0]["session"].as_u64(), got[0]["user"].as_str()), (Some(7), Some("ANONYMOUS")));
        tracer.stop();
    }

    #[test]
    fn nodes_of_requests_that_run_at_once_are_not_given_to_either() {
        let tracer = tracer(TraceOptions::default());
        let (mut one, mut two) = (request(tracer, "Read"), request(tracer, "Read"));
        tracer.reached(&mut one, 7);
        tracer.nodes(7, &["Read"], detail("ns=2;s=A"));
        tracer.reached(&mut two, 7);
        tracer.nodes(7, &["Read"], detail("ns=2;s=B"));
        tracer.done(one);
        tracer.done(two);
        let got = items(tracer);
        let kinds: Vec<_> = got.iter().map(|e| e["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["nodes", "nodes", "request", "request"]);
        assert!(got[2].get("nodes").is_none() && got[3].get("nodes").is_none());
        // once none is in flight, the next one is joined again
        let mut three = request(tracer, "Read");
        tracer.reached(&mut three, 7);
        tracer.nodes(7, &["Read"], detail("ns=2;s=C"));
        tracer.done(three);
        assert_eq!(items(tracer)[4]["nodes"][0]["node"], "ns=2;s=C");
        tracer.stop();
    }

    #[test]
    fn a_trace_ends_by_itself_and_leaves_what_it_caught() {
        let tracer: &'static Tracer = Box::leak(Box::default());
        tracer.start(TraceOptions { duration_s: 0, ..TraceOptions::default() }, "ada").unwrap();
        let status = tracer.status();
        assert_eq!((status["running"].as_bool(), status["started_by"].as_str()), (Some(false), Some("ada")));
        assert!(!tracer.active() && tracer.capture().is_none());
    }

    #[test]
    fn only_one_trace_runs_and_a_new_one_begins_empty() {
        let tracer = tracer(TraceOptions::default());
        assert!(tracer.start(TraceOptions::default(), "bob").is_err());
        tracer.done(request(tracer, "Read"));
        tracer.stop();
        tracer.done(Request { capture: 1, ..request_of_an_ended_capture() });
        assert_eq!(items(tracer).len(), 1);
        tracer.start(TraceOptions::default(), "bob").unwrap();
        assert!(items(tracer).is_empty());
        tracer.stop();
    }

    fn request_of_an_ended_capture() -> Request {
        Request {
            capture: 0,
            service: "Read".into(),
            handle: 0,
            time: Timestamp::now(),
            started: Instant::now(),
            session: None,
            user: None,
            status: None,
            joined: false,
        }
    }

    #[test]
    fn a_long_text_is_cut() {
        assert_eq!(shown("a".repeat(5000)).chars().count(), MAX_TEXT + 1);
        assert_eq!(text(5), "5");
    }
}
