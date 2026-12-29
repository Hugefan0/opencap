//! `/api/v1/diagnostics/north/{server}/trace` (#137, D-783): the protocol trace of a north server, started for a few
//! minutes, read while it runs and after it, and stopped early. It shows what clients of the whole node ask, so every
//! operation, the read included, takes `node.settings`.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use serde_json::{Map, Value};

use crate::answer::{self, Answer, Problem};
use crate::extract::{not_recorded, Act, JsonBody};
use crate::params::Params;
use crate::state::App;
use crate::view::{TraceFailure, TraceRequest};
use crate::work::off_runtime;

pub(crate) fn routes() -> Router<App> {
    Router::new().route("/api/v1/diagnostics/north/{server}/trace", get(read).post(start).delete(stop))
}

impl From<TraceFailure> for Problem {
    fn from(failure: TraceFailure) -> Self {
        match failure {
            TraceFailure::UnknownServer => {
                Self::new(StatusCode::NOT_FOUND, "no protocol trace for a server of this name")
            }
            TraceFailure::Conflict(why) => Self::new(StatusCode::CONFLICT, why),
            TraceFailure::NotRecorded(why) => not_recorded(&why),
        }
    }
}

/// The body of the start: every field may be left out, and so may the body.
fn request(body: &[u8]) -> Result<TraceRequest, Problem> {
    let body = if body.is_empty() { Value::Object(Map::new()) } else { JsonBody::parse(body)? };
    let bad = |name: &str, what: String| Problem::invalid(&["body", name], what);
    let Value::Object(fields) = body else { return Err(Problem::invalid(&["body"], "an object is expected")) };
    let mut request = TraceRequest::default();
    for (name, value) in &fields {
        let number = |min: u64, max: u64| {
            let n = value.as_u64().filter(|n| (min..=max).contains(n));
            n.ok_or_else(|| bad(name, format!("a whole number from {min} to {max}")))
        };
        match name.as_str() {
            "duration_s" => request.duration_s = number(1, TraceRequest::MAX_DURATION_S)?,
            "max_entries_per_s" => request.max_entries_per_s = number(1, TraceRequest::MAX_RATE)? as u32,
            "max_nodes" => request.max_nodes = number(1, TraceRequest::MAX_NODES)? as usize,
            "include_values" => {
                request.include_values = value.as_bool().ok_or_else(|| bad(name, "true or false".into()))?;
            }
            _ => return Err(bad(name, "unknown field".into())),
        }
    }
    Ok(request)
}

async fn start(Path(server): Path<String>, act: Act, body: Bytes) -> Answer {
    let request = request(&body)?;
    let who = act.actor.who.clone();
    act.run("the start of the trace", "diagnostics.trace.start", server, move |engine, server, record| {
        engine.trace_start(server, request, &who, record)
    })
    .await
}

async fn stop(Path(server): Path<String>, act: Act) -> Answer {
    act.run("the stop of the trace", "diagnostics.trace.stop", server, |engine, server, record| {
        engine.trace_stop(server, record)
    })
    .await
}

/// `?after=&limit=`: the entries after the one of that number, the oldest first.
async fn read(State(app): State<App>, Path(server): Path<String>, params: Params) -> Answer {
    let after = params.int("after", 0..=usize::MAX)?.unwrap_or(0) as u64;
    let limit = params.int("limit", 1..=5000)?.unwrap_or(500);
    off_runtime(move || answer::json(app.view.trace_read(&server, after, limit)?)).await
}
