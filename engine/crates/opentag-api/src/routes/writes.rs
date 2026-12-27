//! `/api/v1/writes` (RFC 0002): how a value gets asked for, confirmed and written to a PLC. A build without the `writes`
//! feature does not have these routes. Whether they do anything is for the pipeline to say
//! ([`opentag_core::writes`]): the node has to have turned writes on, the kill switch must be off, and the device, the
//! tag and the role each need their grant.
//!
//! **No route turns writes on** (RFC 0002 §13). `POST /api/v1/writes/off` is the kill switch, and only the node can undo it.
//!
//! An operator or an admin may use these routes; the second person of a write that takes two is another one of them. A
//! window for maintenance takes an admin. A viewer may read `/api/v1/writes/status`.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use opentag_core::config::Role;
use opentag_core::writes::service::{BatchItem, BatchRefusal, NewBatch, NewRequest, Principal, WriteService};
use opentag_core::writes::{Code, Refusal};

use crate::answer::{self, Answer, Problem};
use crate::extract::{Caller, JsonBody};
use crate::params::Params;
use crate::state::App;
use crate::work::blocking;

/// These routes see the pipeline and nothing else of the API.
type Service = Arc<WriteService>;

pub(crate) fn routes(service: Service) -> Router<App> {
    Router::new()
        .route("/api/v1/writes", get(list))
        .route("/api/v1/writes/status", get(status))
        .route("/api/v1/writes/tags", get(tags))
        .route("/api/v1/writes/request", post(request))
        .route("/api/v1/writes/batch", post(request_batch))
        .route("/api/v1/writes/batch/{id}/confirm", post(confirm_batch))
        .route("/api/v1/writes/off", post(off))
        .route("/api/v1/writes/maintenance", post(open_window))
        .route("/api/v1/writes/maintenance/close", post(close_window))
        .route("/api/v1/writes/{id}", get(one))
        .route("/api/v1/writes/{id}/confirm", post(confirm))
        .route("/api/v1/writes/{id}/approve", post(approve))
        .route("/api/v1/writes/{id}/cancel", post(cancel))
        .with_state(service)
}

/// Somebody who may ask for a write, as the pipeline knows them. Everybody else is refused before the request is read.
struct Writer(Principal);

impl<S: Send + Sync> FromRequestParts<S> for Writer {
    type Rejection = Problem;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Problem> {
        let Ok(caller) = Caller::from_request_parts(parts, state).await;
        match caller.role {
            Role::Operator | Role::Admin => Ok(Self(Principal {
                name: caller.name,
                person: caller.person,
                role: caller.role.as_str().into(),
                client: caller.client,
            })),
            Role::Viewer => {
                Err(Refusal::new(Code::Role, "this route needs an account with the role operator or admin").into())
            }
        }
    }
}

impl From<Refusal> for Problem {
    fn from(refusal: Refusal) -> Self {
        let status = StatusCode::from_u16(refusal.code.http_status()).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY);
        Self::with_body(status, json!({"detail": refusal.message, "reason": refusal.code.as_str()}))
    }
}

impl From<BatchRefusal> for Problem {
    fn from(refused: BatchRefusal) -> Self {
        let BatchRefusal { refusal, items } = refused;
        let status = StatusCode::from_u16(refusal.code.http_status()).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY);
        Self::with_body(status, json!({"detail": refusal.message, "reason": refusal.code.as_str(), "items": items}))
    }
}

fn wrong(text: impl Into<String>) -> Problem {
    Problem::new(StatusCode::UNPROCESSABLE_ENTITY, text)
}

fn text(body: &Value, field: &str) -> Result<String, Problem> {
    let text = body.get(field).and_then(Value::as_str);
    text.map(str::to_string).ok_or_else(|| wrong(format!("`{field}` is required (a string)")))
}

/// 202 while the write waits for somebody.
fn progress(write: Value) -> Response {
    let status = if write["state"] == "pending" { StatusCode::ACCEPTED } else { StatusCode::OK };
    (status, Json(write)).into_response()
}

async fn status(State(service): State<Service>) -> Answer {
    answer::json(blocking("the state of the writes", move || service.status()).await?)
}

/// `?state=`.
async fn list(State(service): State<Service>, _: Writer, params: Params) -> Answer {
    answer::json(json!({"items": service.list(params.get("state"))}))
}

/// Every tag that can be written, and whether the one who asks could write it now.
async fn tags(State(service): State<Service>, Writer(who): Writer) -> Answer {
    let items = blocking("the list of writable tags", move || service.writable_tags(&who)).await?;
    answer::json(json!({"items": items}))
}

async fn one(State(service): State<Service>, Path(id): Path<String>, _: Writer) -> Answer {
    let none = || Problem::new(StatusCode::NOT_FOUND, format!("unknown write request {id:?}"));
    answer::json(service.get(&id).ok_or_else(none)?)
}

/// Ask for `value` to be written to `tag` of `device`. The `Idempotency-Key` makes a repeated request the same one, and the
/// time of the request must be within 60 s of the node's.
async fn request(
    State(service): State<Service>,
    Writer(who): Writer,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Problem> {
    let body = JsonBody::parse_or_say(&body)?;
    let (device, tag) = (text(&body, "device")?, text(&body, "tag")?);
    let value = body.get("value").cloned().ok_or_else(|| wrong("`value` is required"))?;
    let client_time = client_time(&headers)?;
    let request = NewRequest { device, tag, value, idempotency_key: idempotency_key(&headers), client_time };
    Ok(progress(service.request(&who, request).await?))
}

fn idempotency_key(headers: &HeaderMap) -> String {
    headers.get("idempotency-key").and_then(|v| v.to_str().ok()).unwrap_or("").trim().to_string()
}

/// Ask for several values at once, with the headers of one request (D-759).
async fn request_batch(State(service): State<Service>, Writer(who): Writer, headers: HeaderMap, body: Bytes) -> Answer {
    let body = JsonBody::parse_or_say(&body)?;
    let items = body.get("items").and_then(Value::as_array).ok_or_else(|| wrong("`items` is required (a list)"))?;
    let item = |item: &Value| {
        let value = item.get("value").cloned().ok_or_else(|| wrong("`value` is required for every item"))?;
        Ok(BatchItem { device: text(item, "device")?, tag: text(item, "tag")?, value })
    };
    let items = items.iter().map(item).collect::<Result<Vec<_>, Problem>>()?;
    let client_time = client_time(&headers)?;
    let batch = NewBatch { items, idempotency_key: idempotency_key(&headers), client_time };
    answer::json(service.request_batch(&who, batch).await?)
}

/// Confirm one's own batch, with the `token` of its answer and the `values` typed again, in the order of its items.
async fn confirm_batch(
    State(service): State<Service>,
    Path(id): Path<String>,
    Writer(who): Writer,
    body: Bytes,
) -> Answer {
    let body = JsonBody::parse_or_say(&body)?;
    let token = text(&body, "token")?;
    let values = body.get("values").and_then(Value::as_array);
    let values = values.ok_or_else(|| wrong("`values` is required (a list, typed again)"))?;
    answer::json(service.confirm_batch(&who, &id, &token, values).await?)
}

/// The time the client made the request at: `Date`, or `X-Request-Date` from a browser, which does not let a page set
/// `Date`. With both, they must agree.
fn client_time(headers: &HeaderMap) -> Result<DateTime<Utc>, Refusal> {
    let bad = |text: String| Refusal::new(Code::BadRequest, text);
    let time = |name: &str| {
        let text = headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim).filter(|text| !text.is_empty());
        let time = text.map(DateTime::parse_from_rfc2822).transpose();
        time.map(|time| time.map(|time| time.with_timezone(&Utc))).map_err(|_| {
            bad(format!("the {name} header is not an RFC 9110 date, for example `Tue, 01 Dec 2026 10:00:00 GMT`"))
        })
    };
    match (time("date")?, time("x-request-date")?) {
        (Some(a), Some(b)) if a != b => {
            Err(bad("the Date and X-Request-Date headers are different times; send one of them".into()))
        }
        (Some(time), _) | (None, Some(time)) => Ok(time),
        (None, None) => Err(bad("the Date header (or X-Request-Date, for a browser) is required \
                                 (RFC 9110, for example `Date: Tue, 01 Dec 2026 10:00:00 GMT`)"
            .into())),
    }
}

/// Confirm one's own request, with the `token` of its answer and the `value` typed again.
async fn confirm(
    State(service): State<Service>,
    Path(id): Path<String>,
    Writer(who): Writer,
    body: Bytes,
) -> Result<Response, Problem> {
    let body = JsonBody::parse_or_say(&body)?;
    let token = text(&body, "token")?;
    let value = body.get("value").ok_or_else(|| wrong("`value` is required (typed again)"))?;
    Ok(progress(service.confirm(&who, &id, &token, value).await?))
}

/// The second person says yes.
async fn approve(
    State(service): State<Service>,
    Path(id): Path<String>,
    Writer(who): Writer,
) -> Result<Response, Problem> {
    Ok(progress(service.approve(&who, &id).await?))
}

async fn cancel(State(service): State<Service>, Path(id): Path<String>, Writer(who): Writer) -> Answer {
    answer::json(blocking("the cancellation", move || service.cancel(&who, &id)).await??)
}

/// The kill switch. It works whatever the body is: a `reason` in it is recorded. It waits for no other thread.
async fn off(State(service): State<Service>, Writer(who): Writer, body: Bytes) -> Answer {
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    let reason = body["reason"].as_str().filter(|reason| !reason.trim().is_empty());
    answer::json(service.kill(&who, reason.unwrap_or("kill switch through the API"))?)
}

async fn open_window(State(service): State<Service>, Writer(who): Writer, body: Bytes) -> Answer {
    let body = JsonBody::parse_or_say(&body)?;
    let (device, reason) = (text(&body, "device")?, text(&body, "reason")?);
    let hours = body.get("hours").and_then(Value::as_f64);
    let hours = hours.ok_or_else(|| wrong("`hours` is required (a number, at most 8)"))?;
    answer::json(blocking("the window", move || service.open_window(&who, &device, hours, &reason)).await??)
}

async fn close_window(State(service): State<Service>, Writer(who): Writer, body: Bytes) -> Answer {
    let device = text(&JsonBody::parse_or_say(&body)?, "device")?;
    answer::json(blocking("the end of the window", move || service.close_window(&who, &device)).await??)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        pairs.iter().map(|(name, value)| (axum::http::HeaderName::from_static(name), value.parse().unwrap())).collect()
    }

    #[test]
    fn the_request_time_comes_from_date_or_x_request_date() {
        let at = "Tue, 01 Dec 2026 10:00:00 GMT";
        let want = DateTime::parse_from_rfc2822(at).unwrap().with_timezone(&Utc);
        assert_eq!(client_time(&headers(&[("date", at)])).unwrap(), want);
        assert_eq!(client_time(&headers(&[("x-request-date", at)])).unwrap(), want, "a browser cannot set Date");
        assert_eq!(client_time(&headers(&[("date", at), ("x-request-date", at)])).unwrap(), want);
        // the same moment written in another way
        let same = [("date", at), ("x-request-date", "Tue, 01 Dec 2026 11:00:00 +0100")];
        assert_eq!(client_time(&headers(&same)).unwrap(), want);
        for bad in [
            &[("date", at), ("x-request-date", "Tue, 01 Dec 2026 10:00:01 GMT")][..],
            &[("x-request-date", "yesterday")],
            &[("date", at), ("x-request-date", "nonsense")],
        ] {
            assert_eq!(client_time(&headers(bad)).unwrap_err().code, Code::BadRequest, "{bad:?}");
        }
        for none in [&[][..], &[("date", "")], &[("x-request-date", "  ")]] {
            let refused = client_time(&headers(none)).unwrap_err();
            assert_eq!(refused.code, Code::BadRequest);
            assert!(refused.message.contains("X-Request-Date"), "{}", refused.message);
        }
    }
}
