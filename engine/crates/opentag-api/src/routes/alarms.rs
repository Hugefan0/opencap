//! `/api/v1/alarms` (docs/spec/alarms.md section 8): the alarms that stand, their history, the acknowledgement, and the
//! definitions in the project. An acknowledgement takes an operator or an admin and is recorded before it is made. It
//! stays here: no route, and nothing behind one, tells a device of it.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Router;
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};

use opentag_alarms::{
    AckFailure, ActiveQuery, AlarmState, Event, Filter, HistoryQuery, HistoryRow, Now, Record, Service, Sort,
    MAX_HISTORY_PAGE,
};
use opentag_core::config::alarm_edit::read_alarms;
use opentag_core::config::alarms::AlarmSpec;
use opentag_core::config::reader::MAX_LIMIT;
use opentag_core::config::{is_v2, Permission};
use opentag_core::value::iso_utc;

use crate::answer::{self, Answer, Problem};
use crate::extract::{Act, Caller, JsonBody};
use crate::params::{self, Params};
use crate::state::{App, AppState};
use crate::work::{blocking, off_runtime};

use super::lists;

/// The longest comment of an acknowledgement.
const MAX_COMMENT: usize = 500;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/alarms", get(active))
        .route("/api/v1/alarms/history", get(history))
        .route("/api/v1/alarms/{key}/ack", post(ack))
        .route("/api/v1/alarms/ack-all", post(ack_all))
        .route("/api/v1/alarms/definitions", get(definitions).post(lists::create::<AlarmSpec>))
        .route(
            "/api/v1/alarms/definitions/{id}",
            get(lists::one::<AlarmSpec>).put(lists::replace::<AlarmSpec>).delete(lists::remove::<AlarmSpec>),
        )
}

/// The definitions, with what is wrong with those the engine cannot run.
async fn definitions(State(app): State<App>) -> Answer {
    off_runtime(move || answer::revised(read_alarms(app.reader()?.dir())?)).await
}

/// 503 with the reason when this node evaluates no alarms.
fn service(app: &AppState) -> Result<Arc<Service>, Problem> {
    app.view.alarms().map_err(|why| Problem::new(StatusCode::SERVICE_UNAVAILABLE, why))
}

// ------------------------------------------------------------------------------------------------- what stands

/// `?state=&min_severity=&alarm=&tag=&sort=&order=&limit=&offset=`.
async fn active(State(app): State<App>, caller: Caller, params: Params) -> Answer {
    off_runtime(move || {
        let service = service(&app)?;
        let query = active_query(&params, &caller)?;
        let page = service.active(&query);
        let items: Vec<Value> = page.items.iter().map(Record::to_json).collect();
        let summary = &page.summary;
        answer::json(json!({
            // there is nothing to define an alarm in where there is no project
            "supported": app.reader().map_or(true, |reader| is_v2(reader.dir())),
            "total": page.total,
            "limit": query.limit,
            "offset": query.offset,
            "items": items,
            "summary": {
                "active": summary.active,
                "acknowledged": summary.acknowledged,
                "unacked_cleared": summary.unacked_cleared,
                "unacknowledged": summary.unacknowledged(),
                "highest_severity": summary.highest_severity,
            },
        }))
    })
    .await
}

fn active_query(params: &Params, caller: &Caller) -> Result<ActiveQuery, Problem> {
    let sort = match params.text("sort") {
        None | Some("severity") => Sort::Severity,
        Some("since") => Sort::Since,
        Some("tag") => Sort::Tag,
        Some("state") => Sort::State,
        Some(_) => return Err(wrong("sort", "Input should be severity, since, tag or state")),
    };
    let descending = match params.text("order") {
        None => None,
        Some("asc") => Some(false),
        Some("desc") => Some(true),
        Some(_) => return Err(wrong("order", "Input should be 'asc' or 'desc'")),
    };
    Ok(ActiveQuery {
        filter: Filter {
            states: each(params, "state", AlarmState::parse)?,
            min_severity: params.number("min_severity", 1..=1000)?,
            alarm: params.text("alarm").map(str::to_string),
            tag: params.text("tag").map(str::to_string),
            only: caller.sees_only(),
        },
        sort,
        descending,
        limit: params.number("limit", 1..=MAX_LIMIT as i64)?.map(|n| n as usize),
        offset: params.number("offset", 0..=i64::MAX)?.unwrap_or(0) as usize,
    })
}

/// 422 for a parameter.
fn wrong(name: &str, msg: impl Into<String>) -> Problem {
    params::refused(name, "value_error", msg)
}

/// A parameter with values between commas.
fn each<T>(params: &Params, name: &str, parse: fn(&str) -> Option<T>) -> Result<Vec<T>, Problem> {
    let values = params.text(name).into_iter().flat_map(|values| values.split(','));
    values.map(|v| parse(v.trim()).ok_or_else(|| wrong(name, format!("unknown value {v:?}")))).collect()
}

// ------------------------------------------------------------------------------------------------- the history

/// `?from=&to=&alarm=&key=&tag=&event=&min_severity=&limit=&before=`: the newest first; `before` is the `next_before` of
/// the page before.
async fn history(State(app): State<App>, caller: Caller, params: Params) -> Answer {
    let service = service(&app)?;
    let query = HistoryQuery { only: caller.sees_only(), ..history_query(&params)? };
    let limit = query.limit;
    let found = blocking("the read of the alarm history", move || service.history(&query)).await?;
    let (rows, next) = found.map_err(|why| {
        Problem::new(StatusCode::INTERNAL_SERVER_ERROR, format!("the alarm history cannot be read: {why}"))
    })?;
    let items: Vec<Value> = rows.iter().map(HistoryRow::to_json).collect();
    answer::json(json!({"items": items, "next_before": next, "limit": limit}))
}

fn history_query(params: &Params) -> Result<HistoryQuery, Problem> {
    let time = |name: &str| {
        let Some(time) = params.text(name) else { return Ok(None) };
        let time = DateTime::parse_from_rfc3339(time);
        time.map(|t| Some(iso_utc(t.with_timezone(&Utc)))).map_err(|_| wrong(name, "Input should be an RFC 3339 time"))
    };
    Ok(HistoryQuery {
        from: time("from")?,
        to: time("to")?,
        alarm: params.text("alarm").map(str::to_string),
        key: params.text("key").map(str::to_string),
        tag: params.text("tag").map(str::to_string),
        only: None,
        events: each(params, "event", Event::parse)?,
        min_severity: params.number("min_severity", 1..=1000)?,
        limit: params.number("limit", 1..=MAX_HISTORY_PAGE as i64)?.unwrap_or(100) as usize,
        before: params.number("before", 0..=i64::MAX)?,
    })
}

// ------------------------------------------------------------------------------------------- the acknowledgement

impl From<AckFailure> for Problem {
    fn from(failure: AckFailure) -> Self {
        let status = match failure {
            AckFailure::NotFound(_) => StatusCode::NOT_FOUND,
            AckFailure::Refused(_) => StatusCode::CONFLICT,
            AckFailure::Audit(_) => StatusCode::SERVICE_UNAVAILABLE,
            AckFailure::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self::new(status, failure.to_string())
    }
}

/// The fields of an acknowledgement, only the `allowed` ones; no body is one without a field.
fn ack_fields(body: &[u8], allowed: &[&str]) -> Result<Map<String, Value>, Problem> {
    if body.is_empty() {
        return Ok(Map::new());
    }
    let Value::Object(fields) = JsonBody::parse(body)? else {
        return Err(Problem::invalid(&["body"], "the body must be an object"));
    };
    if let Some(other) = fields.keys().find(|name| !allowed.contains(&name.as_str())) {
        return Err(Problem::invalid(&["body", other], "Extra inputs are not permitted"));
    }
    Ok(fields)
}

/// The field `name` if it is there: `None` for `null` too. `parse` says whether the value will do.
fn field<T>(
    fields: &Map<String, Value>,
    name: &str,
    msg: &str,
    parse: impl FnOnce(&Value) -> Option<T>,
) -> Result<Option<T>, Problem> {
    match fields.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => parse(value).map(Some).ok_or_else(|| Problem::invalid(&["body", name], msg)),
    }
}

fn comment(fields: &Map<String, Value>) -> Result<Option<String>, Problem> {
    let short = |value: &Value| value.as_str().filter(|c| c.chars().count() <= MAX_COMMENT).map(str::to_string);
    field(fields, "comment", &format!("a text of at most {MAX_COMMENT} characters"), short)
}

/// Acknowledge one alarm; the body may have a `comment`, and the `occurrence` it is about.
async fn ack(State(app): State<App>, Path(key): Path<String>, caller: Caller, act: Act, body: Bytes) -> Answer {
    let service = service(&app)?;
    if caller.role.stations().is_some() && !caller.role.has(Permission::AcknowledgeAlarms) {
        let tag = service.tag_of(&key).filter(|tag| caller.sees(tag));
        let tag = tag.ok_or_else(|| AckFailure::NotFound(key.clone()))?;
        caller.must_have_at(Permission::AcknowledgeAlarms, &tag)?;
    }
    let fields = ack_fields(&body, &["comment", "occurrence"])?;
    let comment = comment(&fields)?;
    let occurrence = field(&fields, "occurrence", "Input should be a whole number", Value::as_u64)?;
    let done = blocking("the acknowledgement", move || {
        service.ack(&key, occurrence, &act.actor.who, comment.as_deref(), Now::real(), |alarm| {
            let what = json!({"tag": alarm.tag, "state": alarm.state.as_str(), "occurrence": alarm.occurrence,
                              "severity": alarm.severity, "comment": comment});
            act.record("alarm.ack", &alarm.key, what)
        })
    });
    answer::json(done.await??.to_json())
}

/// Acknowledge every alarm that stands, or those of a `min_severity`, an `alarm` or a `tag`; the body may have a `comment`.
async fn ack_all(State(app): State<App>, caller: Caller, act: Act, body: Bytes) -> Answer {
    let service = service(&app)?;
    let fields = ack_fields(&body, &["comment", "min_severity", "alarm", "tag"])?;
    let comment = comment(&fields)?;
    let severity = |value: &Value| value.as_i64().filter(|n| (1..=1000).contains(n));
    let min_severity = field(&fields, "min_severity", "Input should be a whole number between 1 and 1000", severity)?;
    let text = |name: &str| {
        let text = field(&fields, name, "Input should be a text", |value| value.as_str().map(str::to_string));
        Ok::<_, Problem>(text?.filter(|text| !text.is_empty()))
    };
    let only = caller.role.only_where(Permission::AcknowledgeAlarms);
    let filter = Filter { states: Vec::new(), min_severity, alarm: text("alarm")?, tag: text("tag")?, only };
    let done = blocking("the acknowledgement", move || {
        service.ack_all(&filter, &act.actor.who, comment.as_deref(), Now::real(), |alarms| {
            let alarms: Vec<Value> =
                alarms.iter().map(|alarm| json!({"key": alarm.key, "occurrence": alarm.occurrence})).collect();
            let what = json!({"alarms": alarms, "comment": comment, "min_severity": filter.min_severity,
                              "alarm": filter.alarm, "tag": filter.tag});
            act.record("alarm.ack_all", "*", what)
        })
    });
    let acknowledged = done.await??;
    let keys: Vec<&str> = acknowledged.iter().map(|alarm| alarm.key.as_str()).collect();
    answer::json(json!({"acknowledged": keys.len(), "keys": keys}))
}
