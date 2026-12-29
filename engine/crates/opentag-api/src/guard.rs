//! In front of every route and of the 404: who asks, and how much they may send for how long.
//!
//! Who asks is decided from the headers, before a byte of the body is read. Then the body is read, up to its cap: a handler gets it
//! whole. That can take a while, so who asks is looked up again when it is there: an account that is gone by then does nothing any
//! more. A request that goes no further is answered here and leaves a line in the log ([`refusals`](crate::refusals)).
//!
//! An open path takes no body at all, so nobody who is not signed in makes the server keep or skip anything. The two exceptions are
//! the [first login](crate::routes::setup) and the [login](crate::routes::login), with a small body that has to come at once.

use std::time::Duration;

use axum::body::{Body, HttpBody};
use axum::extract::{Request, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use http_body_util::BodyExt;
use opentag_core::config::Role;

use crate::answer::{quoted, Problem};
use crate::auth::{is_our_origin, Address, Client, Credentials, Who};
use crate::extract::Caller;
use crate::paths::{self, Needs};
use crate::routes::{live, login, setup};
use crate::state::App;

/// How much a request may send, and how long that may take.
struct Limit {
    bytes: usize,
    time: Duration,
}

const ORDINARY: Limit = Limit { bytes: 1024 * 1024, time: Duration::from_secs(60) };
/// Of the login and the first login, which are for everybody.
const OPEN: Limit = Limit { bytes: 16 * 1024, time: Duration::from_secs(10) };
/// The time of the import routes, whose cap is `api.max_import_bytes`.
const IMPORT_TIME: Duration = Duration::from_secs(10 * 60);
/// The cap of the import routes, if `api.max_import_bytes` says nothing else: the export of a plant is several MiB. The body is held in
/// memory, and only an admin gets this far.
pub(crate) const IMPORT_MAX: usize = 64 * 1024 * 1024;
/// How much of a refused body is read and dropped ([`drain`]); one declared larger is not read at all.
const DRAIN_MAX: u64 = 8 * 1024 * 1024;
/// How long that may take.
const DRAIN_TIME: Duration = Duration::from_secs(5);

/// A request that goes no further.
struct Stopped {
    problem: Problem,
    /// Whom the log names (`None` = unknown).
    who: Option<String>,
    /// What is left of the body, to be read and dropped before the answer.
    rest: Option<Body>,
    /// It is in the log already, as a wrong password.
    is_told: bool,
}

impl From<Problem> for Stopped {
    fn from(problem: Problem) -> Self {
        Self { problem, who: None, rest: None, is_told: false }
    }
}

pub(crate) async fn guard(State(app): State<App>, req: Request, next: Next) -> Response {
    let (mut parts, body) = req.into_parts();
    let via = if is_the_ui(&parts.headers) { "ui" } else { "api" };
    let client = Client { address: Address::of(&parts.extensions), via };
    let stopped = match admit(&app, &mut parts, body, client).await {
        Ok(body) => return answered(&app, next, Request::from_parts(parts, body)).await,
        Err(stopped) => stopped,
    };
    let (status, who) = (stopped.problem.status(), stopped.who.as_deref());
    // a body that broke off is nothing the API refused
    if status != StatusCode::BAD_REQUEST && !stopped.is_told {
        let address = client.address.text();
        app.refusals.refused(parts.method.as_str(), parts.uri.path(), status.as_u16(), who, &address, via);
    }
    if let Some(rest) = stopped.rest {
        drain(rest).await;
    }
    stopped.problem.into_response()
}

/// The answer of the handler. When a client closes its connection the server drops what it was waiting for, at whatever
/// `await` that has come to. For a read that is right: nobody wants the answer any more. A request that does something
/// runs to its end in a task of its own: half a reload leaves agents stopped, and the outcome of a write to a PLC has to
/// be recorded (D-724). That task runs with the engine and not with the API (D-789): what a reload or a write to a PLC starts
/// outlives the request, and it does not stand behind everything the API is asked to read.
async fn answered(app: &App, next: Next, req: Request) -> Response {
    if paths::is_read(req.method()) {
        return next.run(req).await;
    }
    let task = next.run(req);
    let task = match &app.engine {
        Some(engine) => engine.spawn(task),
        None => tokio::spawn(task),
    };
    task.await.unwrap_or_else(|_| {
        let text = "the request failed, a fault of the engine: its output says where";
        Problem::new(StatusCode::INTERNAL_SERVER_ERROR, text).into_response()
    })
}

/// Is the client the web UI? It says so itself: enough for the log, and more than a page of another site can say without
/// a CORS preflight, which the API never grants.
pub(crate) fn is_the_ui(headers: &HeaderMap) -> bool {
    headers.get("x-opentag-client").and_then(|v| v.to_str().ok()) == Some("ui")
}

/// Let the request through: its body is read, and its [`Client`], its [`Who`] and its [`Caller`] are known.
async fn admit(app: &App, parts: &mut Parts, body: Body, client: Client) -> Result<Body, Stopped> {
    parts.extensions.insert(client);
    let (method, path) = (&parts.method, parts.uri.path());
    if path == live::PATH {
        // asks who it is itself: a browser cannot send the header of a session with a WebSocket
        return Ok(Body::empty());
    }
    let declared = parts.headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok());

    if *method == Method::POST && [setup::PATH, login::PATH].contains(&path) {
        if path == setup::PATH {
            setup::may_begin(app, client, &parts.headers)?;
        } else {
            app.auth.can_sign_in()?;
        }
        return Ok(read(body, declared, &OPEN).await.map_err(|unread| unread.problem(&OPEN, ""))?);
    }
    if *method == Method::OPTIONS || paths::is_open(path) {
        let has_body = declared.is_some_and(|n| n > 0)
            || parts.headers.contains_key(header::TRANSFER_ENCODING)
            || (!body.is_end_stream() && body.size_hint().exact() != Some(0));
        return if has_body { Err(too_large("this request takes no body").into()) } else { Ok(Body::empty()) };
    }

    let is_open_read = paths::is_read(method) && paths::needs(method, path).are_met_by(Role::Viewer);
    let credentials = Credentials::of(&parts.headers);
    let is_basic = matches!(credentials, Credentials::Basic { .. });
    // a browser that a proxy has asked for a password sends it with the request of any page
    if is_basic && !paths::is_read(method) && !is_our_origin(&parts.headers, &app.cors_origins) {
        let text = "a page of this Origin may not change anything with HTTP Basic: list it in api.cors_origins of node.yaml, or let \
                    the proxy pass on the Host header";
        return Err(Problem::because(StatusCode::FORBIDDEN, "origin", text).into());
    }
    let who = app.auth.who_asks(credentials, &parts.headers, is_open_read, &client, &app.audit).await;
    let who = who.map_err(|problem| {
        let is_told = is_basic && problem.status() == StatusCode::UNAUTHORIZED;
        Stopped { is_told, ..problem.into() }
    })?;
    let name = who.name().to_string();
    let stop = |problem: Problem, rest| Stopped { who: Some(name.clone()), rest, ..problem.into() };
    may_ask(method, path, &who).map_err(|problem| stop(problem, None))?;
    if paths::is_project_edit(method, path) {
        if let Some(active) = app.view.standby_peer() {
            let text = format!(
                "this node is a standby and copies the project of the active node: change it on the active node \
                 ({active})"
            );
            let rest = declared.is_some_and(|n| n <= DRAIN_MAX).then_some(body);
            return Err(stop(Problem::new(StatusCode::CONFLICT, text).closing(), rest));
        }
    }
    let (limit, hint) = if paths::is_import(method, path) {
        let limit = Limit { bytes: app.import_max, time: IMPORT_TIME };
        (limit, " (set api.max_import_bytes in node.yaml to change the limit of the import routes)")
    } else {
        (ORDINARY, "")
    };
    let body = read(body, declared, &limit).await.map_err(|mut unread| {
        let rest = unread.take_rest();
        stop(unread.problem(&limit, hint), rest)
    })?;
    let who = app.auth.still(who).await.map_err(|problem| stop(problem, None))?;
    parts.extensions.insert(Caller::new(&who, &client));
    parts.extensions.insert(who);
    Ok(body)
}

/// May they ask for this? It depends on what the role may do, and on whether they have to choose a password first.
pub(crate) fn may_ask(method: &Method, path: &str, who: &Who) -> Result<(), Problem> {
    if paths::is_for_everybody(method, path) {
        return Ok(());
    }
    if who.has_to_choose_a_password() {
        let text = "choose a password of your own first (PUT /api/v1/account/password)";
        return Err(Problem::because(StatusCode::FORBIDDEN, "change_password", text));
    }
    let needs = paths::needs(method, path);
    if needs.are_met_by(who.role()) {
        return Ok(());
    }
    if who.role().stations().is_some() {
        // where, the handler finds out: only there the path and the body have been taken apart
        return match paths::needs_at_a_station(method, path) {
            Some(some) if who.role().somewhere().has_any(some) => Ok(()),
            Some(some) => {
                let text = format!(
                    "{} has access to some stations: this needs {}",
                    quoted(who.name()),
                    Needs::AnyOf(some).text()
                );
                Err(Problem::because(StatusCode::FORBIDDEN, "role", text))
            }
            None => {
                let text =
                    format!("{} has access to some stations, and this is about the whole node", quoted(who.name()));
                Err(Problem::because(StatusCode::FORBIDDEN, "role", text))
            }
        };
    }
    let text = format!("{} has the role {}: this needs {}", quoted(who.name()), who.role().as_str(), needs.text());
    Err(Problem::because(StatusCode::FORBIDDEN, "role", text))
}

fn too_large(text: impl Into<String>) -> Problem {
    Problem::new(StatusCode::PAYLOAD_TOO_LARGE, text).closing()
}

/// Why a body was not read to its end.
enum Unread {
    /// The connection broke off.
    Broken,
    /// It did not arrive in time.
    TooSlow,
    /// It is over the cap. What is left of it, unless it is declared too large to be skipped.
    TooLarge(Option<Body>),
}

impl Unread {
    fn take_rest(&mut self) -> Option<Body> {
        match self {
            Self::TooLarge(rest) => rest.take(),
            Self::Broken | Self::TooSlow => None,
        }
    }

    /// `hint` says how the cap can be changed.
    fn problem(&self, limit: &Limit, hint: &str) -> Problem {
        match self {
            Self::Broken => Problem::new(StatusCode::BAD_REQUEST, "could not read the request body"),
            Self::TooSlow => {
                let text = format!("the request body did not arrive within {} s", limit.time.as_secs());
                Problem::new(StatusCode::REQUEST_TIMEOUT, text).closing()
            }
            Self::TooLarge(_) => too_large(format!("request body larger than {} bytes{hint}", limit.bytes)),
        }
    }
}

/// The whole body, if it is not over the cap and arrives in time.
async fn read(body: Body, declared: Option<u64>, limit: &Limit) -> Result<Body, Unread> {
    if let Some(declared) = declared.filter(|n| *n > limit.bytes as u64) {
        return Err(Unread::TooLarge((declared <= DRAIN_MAX).then_some(body)));
    }
    tokio::time::timeout(limit.time, read_to_the_end(body, limit.bytes)).await.unwrap_or(Err(Unread::TooSlow))
}

async fn read_to_the_end(mut body: Body, cap: usize) -> Result<Body, Unread> {
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame.map_err(|_| Unread::Broken)?.into_data() else { continue };
        if bytes.len() + data.len() > cap {
            return Err(Unread::TooLarge(Some(body)));
        }
        bytes.extend_from_slice(&data);
    }
    Ok(Body::from(bytes))
}

/// Read and drop what is left of a refused body, up to [`DRAIN_MAX`] bytes and for [`DRAIN_TIME`]. A server that closes
/// a socket with unread bytes makes the kernel send a reset, and the client sees "connection reset" where the answer
/// should be (nginx: lingering close).
async fn drain(mut rest: Body) {
    let mut seen: u64 = 0;
    let _ = tokio::time::timeout(DRAIN_TIME, async {
        while let Some(Ok(frame)) = rest.frame().await {
            seen += frame.into_data().map_or(0, |data| data.len() as u64);
            if seen > DRAIN_MAX {
                break;
            }
        }
    })
    .await;
}
