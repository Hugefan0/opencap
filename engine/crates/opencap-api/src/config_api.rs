//! The configuration API's read routes (`/api/v1`, #140): channels, devices, tags, the device map,
//! the overrides, the project export and status. Shapes and status codes follow
//! `src/opencap/api/config_api.py` and `ConfigStore`; every answer with a `revision` also sends it
//! as the `ETag`. Writes, imports and the audit log are not here yet: they answer 501.

#![allow(clippy::too_many_arguments)] // an axum handler takes one extractor for each thing it reads
#![allow(clippy::result_large_err)] // the Err is the response itself, built once per request

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Extension;
use axum::{Json, Router};
use opencap_core::config::audit::{Actor, AuditFilter, AuditLog};
use opencap_core::config::reader::{
    apply_query, CollectionQuery, ConfigReader, ReadError, CHANNEL_SORT, DEVICE_SORT, MAX_LIMIT, TAG_SORT,
};
use opencap_core::config::writes::{ConfigWriter, Outcome, WriteFailure};
use serde_json::{json, Value};

pub const NOT_YET: &str = "this route of the configuration API is not implemented in the Rust engine yet (#140)";

pub(crate) type Reader = Option<Arc<ConfigReader>>;
type Params = Query<HashMap<String, String>>;

pub(crate) fn detail(code: StatusCode, text: impl Into<String>) -> Response {
    (code, Json(json!({"detail": text.into()}))).into_response()
}

pub fn not_yet() -> Response {
    detail(StatusCode::NOT_IMPLEMENTED, NOT_YET)
}

/// The resource with its `revision` also as the ETag (Python `with_rev`).
pub(crate) fn with_rev(body: Value) -> Response {
    let etag = body.get("revision").and_then(Value::as_str).filter(|r| !r.is_empty()).map(|r| format!("\"{r}\""));
    let mut resp = Json(body).into_response();
    if let Some(v) = etag.and_then(|e| HeaderValue::from_str(&e).ok()) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    resp
}

/// Python `_config_error`: `detail` is the pydantic-style errors when there are some.
fn read_error(e: ReadError) -> Response {
    let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = if e.errors.is_empty() {
        json!({"detail": e.message})
    } else {
        json!({"detail": e.errors, "message": e.message})
    };
    (status, Json(body)).into_response()
}

pub(crate) fn reader(r: &Reader) -> Result<&ConfigReader, Response> {
    r.as_deref()
        .ok_or_else(|| detail(StatusCode::SERVICE_UNAVAILABLE, "the configuration API needs a config directory"))
}

fn bad_param(loc: &str, msg: String, kind: &str) -> Response {
    (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"detail": [{"loc": ["query", loc], "msg": msg, "type": kind}]})))
        .into_response()
}

/// `q`, `sort`, `order`, `limit`, `offset` (API-17, API-18).
fn collection_query(p: &HashMap<String, String>) -> Result<CollectionQuery, Response> {
    let q = p.get("q").filter(|q| !q.is_empty());
    if q.is_some_and(|q| q.chars().count() > 200) {
        return Err(bad_param("q", "String should have at most 200 characters".into(), "string_too_long"));
    }
    let descending = match p.get("order").map(String::as_str) {
        None | Some("asc") => false,
        Some("desc") => true,
        Some(_) => return Err(bad_param("order", "Input should be 'asc' or 'desc'".into(), "literal_error")),
    };
    let limit = match p.get("limit") {
        None => None,
        Some(v) => match v.parse::<usize>() {
            Ok(n) if (1..=MAX_LIMIT).contains(&n) => Some(n),
            Ok(_) => {
                return Err(bad_param("limit", format!("Input should be between 1 and {MAX_LIMIT}"), "value_error"))
            }
            Err(_) => return Err(bad_param("limit", "Input should be a valid integer".into(), "int_parsing")),
        },
    };
    let offset = match p.get("offset") {
        None => 0,
        Some(v) => v
            .parse::<usize>()
            .map_err(|_| bad_param("offset", "Input should be a valid non-negative integer".into(), "int_parsing"))?,
    };
    Ok(CollectionQuery {
        q: q.cloned(),
        sort: p.get("sort").filter(|s| !s.is_empty()).cloned(),
        descending,
        limit,
        offset,
    })
}

fn paged(key: &str, items: Vec<Value>, revision: &Value, q: &CollectionQuery, fields: &[&str]) -> Response {
    match apply_query(items, q, fields) {
        Ok(page) => with_rev(
            json!({key: page.items, "total": page.total, "limit": page.limit, "offset": page.offset, "revision": revision}),
        ),
        Err(e) => read_error(e),
    }
}

async fn list_channels(State(r): State<Reader>, Query(p): Params) -> Response {
    let (rd, q) = match (reader(&r), collection_query(&p)) {
        (Ok(rd), Ok(q)) => (rd, q),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    match rd.list_channels() {
        Ok(d) => {
            paged("channels", d["channels"].as_array().cloned().unwrap_or_default(), &d["revision"], &q, &CHANNEL_SORT)
        }
        Err(e) => read_error(e),
    }
}

async fn get_channel(State(r): State<Reader>, Path(name): Path<String>) -> Response {
    match reader(&r).map(|rd| rd.get_channel(&name)) {
        Ok(Ok(v)) => with_rev(v),
        Ok(Err(e)) => read_error(e),
        Err(e) => e,
    }
}

async fn list_channel_devices(State(r): State<Reader>, Path(name): Path<String>) -> Response {
    let rd = match reader(&r) {
        Ok(rd) => rd,
        Err(e) => return e,
    };
    match rd.get_channel(&name).and_then(|_| rd.list_devices(Some(&name))) {
        Ok(v) => with_rev(v),
        Err(e) => read_error(e),
    }
}

async fn list_devices(State(r): State<Reader>, Query(p): Params) -> Response {
    let (rd, q) = match (reader(&r), collection_query(&p)) {
        (Ok(rd), Ok(q)) => (rd, q),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    match rd.list_devices(p.get("channel").map(String::as_str)) {
        Ok(d) => {
            paged("devices", d["devices"].as_array().cloned().unwrap_or_default(), &d["revision"], &q, &DEVICE_SORT)
        }
        Err(e) => read_error(e),
    }
}

/// `/devices/{id}`, `/devices/{id}/tags`, `/devices/{id}/tags/{tag}` (device ids contain `/`).
/// `None`: not a configuration read (the runtime suffixes are handled before this).
pub fn device_read(r: &Reader, path: &str, p: &HashMap<String, String>) -> Response {
    let rd = match reader(r) {
        Ok(rd) => rd,
        Err(e) => return e,
    };
    if let Some((id, tag)) = path.rsplit_once("/tags/") {
        return match rd.get_tag(id, tag) {
            Ok(v) => with_rev(v),
            Err(e) => read_error(e),
        };
    }
    if let Some(id) = path.strip_suffix("/tags") {
        let q = match collection_query(p) {
            Ok(q) => q,
            Err(e) => return e,
        };
        return match rd.get_device(id) {
            Ok(d) => paged(
                "tags",
                d["device"]["tags"].as_array().cloned().unwrap_or_default(),
                &d["revision"],
                &q,
                &TAG_SORT,
            ),
            Err(e) => read_error(e),
        };
    }
    match rd.get_device(path) {
        Ok(v) => with_rev(v),
        Err(e) => read_error(e),
    }
}

async fn project(State(r): State<Reader>, Query(p): Params) -> Response {
    let rd = match reader(&r) {
        Ok(rd) => rd,
        Err(e) => return e,
    };
    match rd.export() {
        Ok(v) => {
            let name =
                format!("attachment; filename=\"opencap-config-{}.json\"", v["revision"].as_str().unwrap_or_default());
            let mut resp = with_rev(v);
            if matches!(p.get("download").map(String::as_str), Some("true" | "1")) {
                if let Ok(h) = HeaderValue::from_str(&name) {
                    resp.headers_mut().insert(header::CONTENT_DISPOSITION, h);
                }
            }
            resp
        }
        Err(e) => read_error(e),
    }
}

async fn project_status(State(r): State<Reader>) -> Response {
    answer(&r, ConfigReader::summary)
}

/// Revisions written through the API, newest first: the audit entries that carry a revision and files.
async fn project_revisions(
    State(r): State<Reader>,
    Extension(audit): Extension<Arc<AuditLog>>,
    Query(p): Params,
) -> Response {
    let rd = match reader(&r) {
        Ok(rd) => rd,
        Err(e) => return e,
    };
    let limit = match int_param(&p, "limit", 50, 1, 500) {
        Ok(n) => n,
        Err(e) => return e,
    };
    let revisions: Vec<Value> = audit
        .tail(limit * 4, 0, &AuditFilter::default())
        .into_iter()
        .filter(|e| e.get("revision").is_some() && e.get("files").is_some())
        .take(limit)
        .map(|e| {
            let pick = |k: &str| e.get(k).cloned().unwrap_or(Value::Null);
            json!({"revision": pick("revision"), "ts": pick("ts"), "who": pick("who"), "action": pick("action"),
                   "target": pick("target"), "files": pick("files")})
        })
        .collect();
    Json(json!({"current": rd.revision(), "revisions": revisions})).into_response()
}

fn int_param(
    p: &HashMap<String, String>,
    name: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, Response> {
    match p.get(name) {
        None => Ok(default),
        Some(v) => match v.parse::<usize>() {
            Ok(n) if (min..=max).contains(&n) => Ok(n),
            Ok(_) => Err(bad_param(name, format!("Input should be between {min} and {max}"), "value_error")),
            Err(_) => Err(bad_param(name, "Input should be a valid integer".into(), "int_parsing")),
        },
    }
}

/// `GET /audit?limit=&offset=&action=&who=&target=` (viewer): the audit log, newest first.
async fn audit(Extension(audit): Extension<Arc<AuditLog>>, Query(p): Params) -> Response {
    let (limit, offset) = match (int_param(&p, "limit", 100, 1, 1000), int_param(&p, "offset", 0, 0, usize::MAX)) {
        (Ok(l), Ok(o)) => (l, o),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    let opt = |k: &str| p.get(k).filter(|v| !v.is_empty()).cloned();
    let filter = AuditFilter { action: opt("action"), who: opt("who"), target: opt("target") };
    Json(json!({"entries": audit.tail(limit, offset, &filter), "limit": limit, "offset": offset})).into_response()
}

fn answer(r: &Reader, f: impl FnOnce(&ConfigReader) -> Result<Value, ReadError>) -> Response {
    match reader(r) {
        Ok(rd) => f(rd).map_or_else(read_error, with_rev),
        Err(e) => e,
    }
}

/// The configuration writer (`None` without a config directory: the writes answer 503).
#[derive(Clone)]
pub struct Writes(pub Option<Arc<ConfigWriter>>);

impl Writes {
    pub fn new(reader: &Reader, view: Arc<dyn crate::EngineView>) -> Self {
        Self(reader.as_ref().map(|r| {
            let (tags, whole) = (view.clone(), view);
            let tags: opencap_core::config::writes::TagCheck = Arc::new(move |dev| tags.check_device_tags(dev));
            let whole: opencap_core::config::writes::DeviceCheck = Arc::new(move |dev| whole.check_device_config(dev));
            Arc::new(ConfigWriter::new(r.dir().to_path_buf()).with_tag_check(tags).with_device_check(whole))
        }))
    }
}

pub(crate) fn write_failure(f: WriteFailure) -> Response {
    let status = StatusCode::from_u16(f.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = if f.errors.is_empty() {
        json!({"detail": f.message})
    } else {
        json!({"detail": f.errors, "message": f.message})
    };
    (status, Json(body)).into_response()
}

fn write_answer(r: Result<Outcome, WriteFailure>, status: StatusCode) -> Response {
    match r {
        Ok(o) => {
            let mut resp = with_rev(o.body());
            *resp.status_mut() = status;
            resp
        }
        Err(f) => write_failure(f),
    }
}

/// Run one change on a blocking thread (it fsyncs): `who` is the token's name and the role, for the audit line.
pub(crate) async fn run_write(
    w: &Writes,
    audit: Arc<AuditLog>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: &axum::http::HeaderMap,
    status: StatusCode,
    f: impl FnOnce(&ConfigWriter, &AuditLog, &Actor, Option<&str>) -> Result<Outcome, WriteFailure> + Send + 'static,
) -> Response {
    let Some(writer) = w.0.clone() else {
        return detail(StatusCode::SERVICE_UNAVAILABLE, "the configuration API needs a config directory");
    };
    let (who, role) =
        principal.map_or(("unknown".to_string(), "viewer"), |Extension(p)| (p.name, crate::role_name(p.role)));
    let via = caller.map_or("api", |Extension(c)| c.via);
    let actor = Actor { who, role: role.into(), via: via.into() };
    let if_match = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok()).map(str::to_string);
    match tokio::task::spawn_blocking(move || f(&writer, &audit, &actor, if_match.as_deref())).await {
        Ok(r) => write_answer(r, status),
        Err(e) => detail(StatusCode::INTERNAL_SERVER_ERROR, format!("the change failed: {e}")),
    }
}

pub(crate) fn json_body(bytes: &axum::body::Bytes) -> Result<Value, Response> {
    serde_json::from_slice(bytes).map_err(|e| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [{"loc": ["body"], "msg": format!("invalid JSON: {e}"), "type": "json_invalid"}]})),
        )
            .into_response()
    })
}

async fn create_device(
    Extension(w): Extension<Writes>,
    Extension(audit): Extension<Arc<AuditLog>>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    Path(channel): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    run_write(&w, audit, principal, caller, &headers, StatusCode::CREATED, move |w, a, who, im| {
        w.create_device(a, who, &channel, &body, im)
    })
    .await
}

/// `PUT`, `PATCH` and `DELETE /api/v1/devices/{id}` and `/devices/{id}/tags/{tag}` (ids contain `/`).
#[allow(clippy::too_many_arguments)] // the extractors axum hands a handler
pub async fn device_write(
    Extension(w): Extension<Writes>,
    Extension(audit): Extension<Arc<AuditLog>>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    Path(path): Path<String>,
    Query(query): Params,
    body: axum::body::Bytes,
) -> Response {
    if let Some((id, group)) = group_route(&path) {
        return group_write(w, audit, principal, caller, method, headers, &query, id, group, body).await;
    }
    if let Some(id) = path.strip_suffix("/tags") {
        // many tags in one write: DELETE with a list of names, PATCH with a list of merge patches
        let id = id.to_string();
        let body = match json_body(&body) {
            Ok(b) => b,
            Err(r) => return r,
        };
        let list = body.as_array().cloned();
        if method == axum::http::Method::DELETE {
            let Some(list) = list else {
                return detail(StatusCode::UNPROCESSABLE_ENTITY, "the body must be a list of tag names");
            };
            let names: Option<Vec<String>> = list.iter().map(|n| n.as_str().map(str::to_string)).collect();
            let Some(names) = names else {
                return detail(StatusCode::UNPROCESSABLE_ENTITY, "the body must be a list of tag names");
            };
            return run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
                w.delete_tags(a, who, &id, &names, im)
            })
            .await;
        }
        if method == axum::http::Method::PATCH {
            let Some(list) = list else {
                return detail(StatusCode::UNPROCESSABLE_ENTITY, "the body must be a list of tag patches");
            };
            return run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
                w.update_tags(a, who, &id, &list, im)
            })
            .await;
        }
        return not_yet();
    }
    if path.ends_with("/plan") || path.ends_with("/identity") {
        return not_yet();
    }
    if let Some((id, tag)) = path.rsplit_once("/tags/") {
        let (id, tag) = (id.to_string(), tag.to_string());
        if method == axum::http::Method::DELETE {
            return run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
                w.delete_tag(a, who, &id, &tag, im)
            })
            .await;
        }
        let body = match json_body(&body) {
            Ok(b) => b,
            Err(r) => return r,
        };
        let partial = method == axum::http::Method::PATCH;
        return run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
            w.update_tag(a, who, &id, &tag, &body, partial, im)
        })
        .await;
    }
    if method == axum::http::Method::DELETE {
        return run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
            w.delete_device(a, who, &path, im)
        })
        .await;
    }
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let partial = method == axum::http::Method::PATCH;
    run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
        w.update_device(a, who, &path, &body, partial, im)
    })
    .await
}

async fn create_channel(
    Extension(w): Extension<Writes>,
    Extension(audit): Extension<Arc<AuditLog>>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    run_write(&w, audit, principal, caller, &headers, StatusCode::CREATED, move |w, a, who, im| {
        w.create_channel(a, who, &body, im)
    })
    .await
}

async fn patch_channel(
    Extension(w): Extension<Writes>,
    Extension(audit): Extension<Arc<AuditLog>>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
        w.update_channel(a, who, &name, &body, im)
    })
    .await
}

async fn delete_channel(
    Extension(w): Extension<Writes>,
    Extension(audit): Extension<Arc<AuditLog>>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    Path(name): Path<String>,
) -> Response {
    run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
        w.delete_channel(a, who, &name, im)
    })
    .await
}

// ------------------------------------------------------------------------------------------------- streams

/// `GET /api/v1/streams/_status` (any token): the running streams and their numbers.
async fn streams_status(Extension(view): Extension<PreviewView>) -> Response {
    Json(view.0.streams_status()).into_response()
}

async fn list_streams(State(r): State<Reader>) -> Response {
    match reader(&r) {
        Ok(rd) => opencap_core::config::stream_edit::read_streams(rd.dir()).map_or_else(write_failure, with_rev),
        Err(e) => e,
    }
}

async fn get_stream(State(r): State<Reader>, Path(id): Path<String>) -> Response {
    let rd = match reader(&r) {
        Ok(rd) => rd,
        Err(e) => return e,
    };
    match opencap_core::config::stream_edit::read_stream(rd.dir(), &id) {
        Ok(Some((revision, stream))) => {
            let mut resp = Json(stream).into_response();
            if let Ok(v) = HeaderValue::from_str(&format!("\"{revision}\"")) {
                resp.headers_mut().insert(header::ETAG, v);
            }
            resp
        }
        Ok(None) => detail(StatusCode::NOT_FOUND, format!("no stream {id:?}")),
        Err(f) => write_failure(f),
    }
}

async fn list_connections(State(r): State<Reader>) -> Response {
    match reader(&r) {
        Ok(rd) => opencap_core::config::stream_edit::read_connections(rd.dir()).map_or_else(write_failure, with_rev),
        Err(e) => e,
    }
}

async fn create_stream(
    Extension(w): Extension<Writes>,
    Extension(audit): Extension<Arc<AuditLog>>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let id = body.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    let mut resp = run_write(&w, audit, principal, caller, &headers, StatusCode::CREATED, move |w, a, who, im| {
        w.create_stream(a, who, &body, im)
    })
    .await;
    if resp.status() == StatusCode::CREATED {
        if let Ok(v) = HeaderValue::from_str(&format!("/api/v1/streams/{id}")) {
            resp.headers_mut().insert(header::LOCATION, v);
        }
    }
    resp
}

async fn put_stream(
    Extension(w): Extension<Writes>,
    Extension(audit): Extension<Arc<AuditLog>>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
        w.put_stream(a, who, &id, &body, im)
    })
    .await
}

async fn patch_stream(
    Extension(w): Extension<Writes>,
    Extension(audit): Extension<Arc<AuditLog>>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
        w.patch_stream(a, who, &id, &body, im)
    })
    .await
}

async fn delete_stream(
    Extension(w): Extension<Writes>,
    Extension(audit): Extension<Arc<AuditLog>>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Response {
    run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
        w.delete_stream(a, who, &id, im)
    })
    .await
}

// ------------------------------------------------------------------------------------------------- derived tags

async fn list_derived(State(r): State<Reader>) -> Response {
    match reader(&r) {
        Ok(rd) => opencap_core::config::derived_edit::read_derived(rd.dir()).map_or_else(write_failure, with_rev),
        Err(e) => e,
    }
}

async fn get_derived(State(r): State<Reader>, Path(id): Path<String>) -> Response {
    let rd = match reader(&r) {
        Ok(rd) => rd,
        Err(e) => return e,
    };
    match opencap_core::config::derived_edit::read_derived_one(rd.dir(), &id) {
        Ok(Some((revision, spec))) => {
            let mut resp = Json(serde_json::to_value(&spec).unwrap_or(Value::Null)).into_response();
            if let Ok(v) = HeaderValue::from_str(&format!("\"{revision}\"")) {
                resp.headers_mut().insert(header::ETAG, v);
            }
            resp
        }
        Ok(None) => detail(StatusCode::NOT_FOUND, format!("no derived tag {id:?}")),
        Err(f) => write_failure(f),
    }
}

/// The dtype of an input tag, from the running engine (an unknown one makes the tag a script tag: the safe side).
fn dtype_lookup(
    view: Arc<dyn crate::EngineView>,
) -> impl Fn(&str) -> Option<opencap_core::config::DType> + Sync + Send {
    move |path: &str| {
        let (c, d, t) = opencap_core::config::derived::split_tag_path(path)?;
        let map = view.device_dtypes(&format!("{c}/{d}"), false)?;
        opencap_core::config::DType::parse(map.get(t)?.as_str()?)
    }
}

/// 422 for a definition that parses and validates but that the script engine cannot compile (a syntax error with its
/// line and column, a name that does not exist). A body that does not validate is the writer's 422.
async fn derived_precheck(view: &Arc<dyn crate::EngineView>, body: &Value) -> Option<Response> {
    use opencap_core::config::derived::{DerivedKind, DerivedSpec};
    let spec: DerivedSpec = opencap_core::config::loader::from_json(body.clone()).ok()?;
    spec.validate(&format!("derived[0] ({})", spec.id)).ok()?;
    let lookup = dtype_lookup(view.clone());
    let c = opencap_streams::derived::check(&spec, &lookup).await;
    let msg = c.error?;
    let field = if spec.kind == DerivedKind::Script { "script" } else { "expression" };
    Some(
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [{"loc": ["derived", spec.id, field], "msg": msg, "type": "value_error"}]})),
        )
            .into_response(),
    )
}

async fn create_derived(
    Extension(w): Extension<Writes>,
    Extension(audit): Extension<Arc<AuditLog>>,
    Extension(PreviewView(view)): Extension<PreviewView>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    if let Some(r) = derived_precheck(&view, &body).await {
        return r;
    }
    let id = body.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    let mut resp = run_write(&w, audit, principal, caller, &headers, StatusCode::CREATED, move |w, a, who, im| {
        w.create_derived(a, who, &body, im)
    })
    .await;
    if resp.status() == StatusCode::CREATED {
        if let Ok(v) = HeaderValue::from_str(&format!("/api/v1/derived/{id}")) {
            resp.headers_mut().insert(header::LOCATION, v);
        }
    }
    resp
}

async fn put_derived(
    Extension(w): Extension<Writes>,
    Extension(audit): Extension<Arc<AuditLog>>,
    Extension(PreviewView(view)): Extension<PreviewView>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let mut named = body.clone();
    if let Some(o) = named.as_object_mut() {
        o.entry("id").or_insert_with(|| json!(id));
    }
    if let Some(r) = derived_precheck(&view, &named).await {
        return r;
    }
    run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
        w.put_derived(a, who, &id, &body, im)
    })
    .await
}

async fn patch_derived(
    State(r): State<Reader>,
    Extension(w): Extension<Writes>,
    Extension(audit): Extension<Arc<AuditLog>>,
    Extension(PreviewView(view)): Extension<PreviewView>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    // the check runs on what the patch would make of the stored tag
    if let Ok(rd) = reader(&r) {
        if let Ok(Some((_, stored))) = opencap_core::config::derived_edit::read_derived_one(rd.dir(), &id) {
            let mut merged = serde_json::to_value(&stored).unwrap_or(Value::Null);
            opencap_core::config::derived_edit::merge_patch(&mut merged, &body);
            if let Some(r) = derived_precheck(&view, &merged).await {
                return r;
            }
        }
    }
    run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
        w.patch_derived(a, who, &id, &body, im)
    })
    .await
}

/// `GET /api/v1/derived/_state` (any token): what the engine runs of the derived tags and what it could not build.
async fn derived_state(Extension(PreviewView(view)): Extension<PreviewView>) -> Response {
    Json(view.derived_state()).into_response()
}

/// `POST /api/v1/derived/_preview` (admin): evaluate a draft now on the live values of its inputs; nothing is stored.
/// Body `{"derived": DerivedSpec}`. A draft that does not parse or compile is a 200 with `ok: false` and the errors.
async fn preview_derived(Extension(PreviewView(view)): Extension<PreviewView>, body: axum::body::Bytes) -> Response {
    use opencap_streams::derived::Reading;
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some(draft) = body.get("derived").filter(|d| d.is_object()) else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [{"loc": ["body", "derived"], "msg": "the body needs a \"derived\" object", "type": "value_error"}]})),
        )
            .into_response();
    };
    let spec = match opencap_core::config::loader::from_json::<opencap_core::config::derived::DerivedSpec>(draft.clone())
    {
        Ok(s) => s,
        Err(e) => return Json(json!({"ok": false, "engine": null, "result": null, "inputs": [], "errors": [{"stage": "spec", "message": e}]})).into_response(),
    };
    if let Err(e) = spec.validate(&format!("derived[0] ({})", spec.id)) {
        return Json(json!({"ok": false, "engine": null, "result": null, "inputs": [], "errors": [{"stage": "spec", "message": e}]})).into_response();
    }
    let mut cache: HashMap<String, Option<Value>> = HashMap::new();
    let mut inputs: Vec<(String, Reading)> = Vec::new();
    for path in spec.inputs.values() {
        let Some((c, d, t)) = opencap_core::config::derived::split_tag_path(path) else { continue };
        let device = format!("{c}/{d}");
        let values = cache.entry(device.clone()).or_insert_with(|| view.device_values(&device));
        let reading = values.as_ref().and_then(|v| v.get(t)).map_or_else(Reading::never, Reading::from_json);
        inputs.push((path.clone(), reading));
    }
    let lookup = dtype_lookup(view.clone());
    let (check, out) = opencap_streams::derived::preview(&spec, &inputs, &lookup, chrono::Utc::now()).await;
    let named: Vec<Value> = spec
        .inputs
        .iter()
        .map(|(n, p)| {
            let r = inputs.iter().find(|(q, _)| q == p).map(|(_, r)| r.to_json()).unwrap_or(Value::Null);
            json!({"name": n, "path": p, "reading": r})
        })
        .collect();
    let mut errors = Vec::new();
    if let Some(e) = &check.error {
        errors.push(json!({"stage": "compile", "message": e}));
    }
    if let Some(e) = out.as_ref().and_then(|o| o.error.clone()) {
        errors.push(json!({"stage": "evaluate", "message": e}));
    }
    Json(json!({"ok": check.error.is_none(), "engine": check.engine, "result": out.map(|o| o.to_json()),
                "inputs": named, "errors": errors}))
    .into_response()
}

fn derived_failure(f: crate::DerivedFailure) -> Response {
    use crate::DerivedFailure as F;
    match f {
        F::NotFound => detail(
            StatusCode::NOT_FOUND,
            "no such derived tag in the running configuration (reload after creating it)",
        ),
        F::NotATotalizer(why) => detail(StatusCode::CONFLICT, why),
        F::Invalid(why) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [{"loc": ["body", "value"], "msg": why, "type": "value_error"}]})),
        )
            .into_response(),
        F::Audit(why) => {
            detail(StatusCode::SERVICE_UNAVAILABLE, format!("the audit log cannot be written, nothing was done: {why}"))
        }
        F::Persist(why) => detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("the total was reset, but the state file could not be written (the next periodic write tries again): {why}"),
        ),
    }
}

/// `POST /api/v1/derived/{id}/reset-total` (admin, audited): put the total of a totalizer back to 0, or to `{"value": n}`, write
/// the state file at once and show it on the tag. No `If-Match`: the project is not changed, this is an action on the node's own
/// running state (as a stream's pause is), so it is also allowed on a standby node, whose total is its own. 404 for an id the
/// running configuration does not have, 409 for a tag that is not a totalizer, 422 for a value that is not a finite number.
async fn reset_derived_total(
    Extension(PreviewView(view)): Extension<PreviewView>,
    Extension(audit): Extension<Arc<AuditLog>>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let invalid = |loc: Value, msg: &str| {
        (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"detail": [{"loc": loc, "msg": msg, "type": "value_error"}]})))
            .into_response()
    };
    // no body, or `{}`, is a reset to 0
    let value = if body.iter().all(u8::is_ascii_whitespace) {
        0.0
    } else {
        let doc = match json_body(&body) {
            Ok(b) => b,
            Err(r) => return r,
        };
        let Some(obj) = doc.as_object() else { return invalid(json!(["body"]), "the body must be a JSON object") };
        if let Some(k) = obj.keys().find(|k| k.as_str() != "value") {
            return invalid(json!(["body", k]), "unknown field: the body is empty or {\"value\": number}");
        }
        match obj.get("value") {
            None => 0.0,
            Some(v) => match v.as_f64().filter(|n| n.is_finite()) {
                Some(n) => n,
                None => return invalid(json!(["body", "value"]), "must be a finite number"),
            },
        }
    };
    let who = stream_actor(principal, caller);
    let done = tokio::task::spawn_blocking(move || {
        let target = id.clone();
        let mut record = |what: &Value| -> Result<(), String> {
            let entry = opencap_core::config::audit::Change {
                action: "derived.reset_total".into(),
                target: target.clone(),
                detail: Some(what.clone()),
                ..Default::default()
            };
            audit.record(&who, &entry).map(drop).map_err(|e| e.to_string())
        };
        view.derived_reset_total(&id, value, &mut record)
    })
    .await;
    match done {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(f)) => derived_failure(f),
        Err(e) => detail(StatusCode::INTERNAL_SERVER_ERROR, format!("the reset failed: {e}")),
    }
}

async fn delete_derived(
    Extension(w): Extension<Writes>,
    Extension(audit): Extension<Arc<AuditLog>>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> Response {
    run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
        w.delete_derived(a, who, &id, im)
    })
    .await
}

/// The live engine, for the preview's current values (a read only).
#[derive(Clone)]
pub struct PreviewView(pub Arc<dyn crate::EngineView>);

/// `POST /api/v1/streams/_preview` (admin; the id cannot clash: stream ids never start with `_`).
/// Body `{"stream": StreamSpec, "frame": Frame?}`. The answer is 200 with `ok` and the errors by stage, even for a
/// stream that is invalid: the editor shows them inline. Nothing is stored or sent.
async fn preview_stream(
    State(r): State<Reader>,
    Extension(view): Extension<PreviewView>,
    body: axum::body::Bytes,
) -> Response {
    let rd = match reader(&r) {
        Ok(rd) => rd,
        Err(e) => return e,
    };
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let bad = |msg: &str| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [{"loc": ["body", "stream"], "msg": msg, "type": "value_error"}]})),
        )
            .into_response()
    };
    let Some(stream) = body.get("stream").filter(|s| s.is_object()) else {
        return bad("the body needs a \"stream\" object");
    };
    let spec =
        match opencap_core::config::loader::from_json::<opencap_core::config::streams::StreamSpec>(stream.clone()) {
            Ok(s) => s,
            Err(e) => {
                // a draft that does not parse is an answer for the editor, not an HTTP error
                return Json(
                    json!({"ok": false, "stream": stream.get("id"), "select": null, "frame": null, "messages": [],
                               "warnings": [], "errors": [{"stage": "spec", "message": e}]}),
                )
                .into_response();
            }
        };
    let supplied = body.get("frame").filter(|f| !f.is_null()).cloned();
    match run_preview(view.0.clone(), rd.dir().to_path_buf(), spec, supplied).await {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

/// The dry run of `spec` over the configuration on disk and the node's live values.
async fn run_preview(
    view: Arc<dyn crate::EngineView>,
    dir: std::path::PathBuf,
    spec: opencap_core::config::streams::StreamSpec,
    supplied: Option<Value>,
) -> Result<Value, Response> {
    let out = tokio::task::spawn_blocking(move || {
        // what the node would run after a reload: the files on disk
        let loaded = opencap_core::config::load_config(&dir).map_err(|e| e.to_string())?;
        let catalog = opencap_streams::catalog::Catalog::from_channels(&loaded.channels);
        let connections: Vec<String> = loaded.poller.connections.keys().cloned().collect();
        let cache = std::cell::RefCell::new(HashMap::<String, Option<Value>>::new());
        let live = |t: &opencap_streams::catalog::CatalogTag| {
            let mut c = cache.borrow_mut();
            let values = c.entry(t.device_id.clone()).or_insert_with(|| view.device_values(&t.device_id));
            let v = values.as_ref()?.get(&t.tag)?;
            Some(opencap_streams::preview::LiveValue {
                value: v.get("value").cloned().unwrap_or(Value::Null),
                quality: v.get("quality").and_then(Value::as_str).unwrap_or("bad_comm").to_string(),
                ts: v.get("source_ts").and_then(Value::as_str).map(str::to_string),
            })
        };
        Ok::<Value, String>(opencap_streams::preview::preview(&opencap_streams::preview::PreviewInput {
            spec: &spec,
            catalog: &catalog,
            connections: &connections,
            supplied_frame: supplied,
            live: &live,
            now: chrono::Utc::now(),
            limits: opencap_streams::shape::ShapeLimits::from_node(&loaded.poller.streams.script),
        }))
    })
    .await;
    match out {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(detail(StatusCode::CONFLICT, format!("the configuration on disk cannot be loaded: {e}"))),
        Err(e) => Err(detail(StatusCode::INTERNAL_SERVER_ERROR, format!("the preview failed: {e}"))),
    }
}

fn stream_failure(f: crate::StreamFailure) -> Response {
    use crate::StreamFailure as F;
    match f {
        F::NotFound => {
            detail(StatusCode::NOT_FOUND, "no such stream in the running configuration (reload after creating it)")
        }
        F::Unavailable(why) => detail(StatusCode::CONFLICT, why),
        F::Audit(why) => {
            detail(StatusCode::SERVICE_UNAVAILABLE, format!("the audit log cannot be written, nothing was done: {why}"))
        }
        F::Invalid(why) => detail(StatusCode::UNPROCESSABLE_ENTITY, why),
    }
}

/// Run one stream action under the audit rule of the outbox actions: the record is written first.
async fn stream_act(
    view: Arc<dyn crate::EngineView>,
    audit: Arc<AuditLog>,
    who: Actor,
    id: String,
    op: crate::StreamOp,
) -> Response {
    let done = tokio::task::spawn_blocking(move || {
        let action = format!("stream.{}", op.name());
        let mut record = |what: &Value| -> Result<(), String> {
            let entry = opencap_core::config::audit::Change {
                action: action.clone(),
                target: id.clone(),
                detail: Some(what.clone()),
                ..Default::default()
            };
            audit.record(&who, &entry).map(drop).map_err(|e| e.to_string())
        };
        view.stream_control(&id, &op, &mut record)
    })
    .await;
    match done {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(f)) => stream_failure(f),
        Err(e) => detail(StatusCode::INTERNAL_SERVER_ERROR, format!("the stream action failed: {e}")),
    }
}

fn stream_actor(principal: Option<Extension<crate::Principal>>, caller: Option<Extension<crate::Caller>>) -> Actor {
    let (who, role) =
        principal.map_or(("unknown".to_string(), "viewer"), |Extension(p)| (p.name, crate::role_name(p.role)));
    let via = caller.map_or("api", |Extension(c)| c.via);
    Actor { who, role: role.into(), via: via.into() }
}

/// `POST /api/v1/streams/{id}/pause` (admin, audited): the running stream sends nothing until a resume (what it makes
/// is dropped and counted); a reload keeps the pause, a restart does not.
async fn pause_stream(
    Extension(view): Extension<PreviewView>,
    Extension(audit): Extension<Arc<AuditLog>>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    Path(id): Path<String>,
) -> Response {
    stream_act(view.0, audit, stream_actor(principal, caller), id, crate::StreamOp::Pause).await
}

/// `GET /api/v1/streams/{id}/metrics` (any token): the numbers of one declared stream.
async fn stream_metrics(Extension(view): Extension<PreviewView>, Path(id): Path<String>) -> Response {
    match view.0.stream_metrics(&id) {
        Some(v) => Json(v).into_response(),
        None => stream_failure(crate::StreamFailure::NotFound),
    }
}

fn limit_of(q: &std::collections::HashMap<String, String>, default: usize) -> usize {
    q.get("limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(default).min(1000)
}

/// `GET /api/v1/streams/{id}/outbox?limit=` (any token): the outbox of the stream's connection, its dead-letter count
/// and the newest dead letters (default 20, at most 1000).
async fn stream_outbox(
    Extension(view): Extension<PreviewView>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    match view.0.stream_outbox(&id, limit_of(&q, 20)) {
        Some(v) => Json(v).into_response(),
        None => stream_failure(crate::StreamFailure::NotFound),
    }
}

/// `GET /api/v1/streams/{id}/dead?limit=` (any token): the stream's dead letters, newest first (default 100).
async fn stream_dead(
    Extension(view): Extension<PreviewView>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    match view.0.stream_dead(&id, limit_of(&q, 100)) {
        Some(v) => Json(v).into_response(),
        None => stream_failure(crate::StreamFailure::NotFound),
    }
}

/// `DELETE /api/v1/streams/{id}/dead` (admin, audited): delete the stream's dead letters.
async fn clear_stream_dead(
    Extension(view): Extension<PreviewView>,
    Extension(audit): Extension<Arc<AuditLog>>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    Path(id): Path<String>,
) -> Response {
    stream_act(view.0, audit, stream_actor(principal, caller), id, crate::StreamOp::ClearDead).await
}

/// `POST /api/v1/streams/{id}/resume` (admin, audited).
async fn resume_stream(
    Extension(view): Extension<PreviewView>,
    Extension(audit): Extension<Arc<AuditLog>>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    Path(id): Path<String>,
) -> Response {
    stream_act(view.0, audit, stream_actor(principal, caller), id, crate::StreamOp::Resume).await
}

/// `POST /api/v1/streams/{id}/test-publish` (admin, audited): shape one message of the stream's saved definition from
/// the live values (as the preview does) and send it through the stream's own connection, topic, QoS and retain flag.
/// Body `{"frame": ...}` is optional (a frame to shape instead of the live values). 409 when the stream is not
/// running, 422 when the dry run reports an error or makes no message.
async fn test_publish_stream(
    State(r): State<Reader>,
    Extension(view): Extension<PreviewView>,
    Extension(audit): Extension<Arc<AuditLog>>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let rd = match reader(&r) {
        Ok(rd) => rd,
        Err(e) => return e,
    };
    let supplied = if body.is_empty() {
        None
    } else {
        match json_body(&body) {
            Ok(b) => b.get("frame").filter(|f| !f.is_null()).cloned(),
            Err(r) => return r,
        }
    };
    let stored = match opencap_core::config::stream_edit::read_stream(rd.dir(), &id) {
        Ok(Some((_, s))) => s,
        Ok(None) => return detail(StatusCode::NOT_FOUND, format!("no stream {id:?}")),
        Err(f) => return write_failure(f),
    };
    let Ok(spec) = opencap_core::config::loader::from_json::<opencap_core::config::streams::StreamSpec>(stored) else {
        return detail(StatusCode::CONFLICT, format!("the stream {id:?} in the project does not parse"));
    };
    let out = match run_preview(view.0.clone(), rd.dir().to_path_buf(), spec, supplied).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let message = out["messages"].get(0).cloned();
    let (Some(m), true) = (message, out["ok"] == json!(true)) else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "the dry run of this stream makes no message to send", "preview": out})),
        )
            .into_response();
    };
    let topic = m["topic"].as_str().unwrap_or_default().to_string();
    let key = m["key"].as_str().map(str::to_string);
    if m["payload_encoding"] != json!("utf8") {
        return detail(StatusCode::UNPROCESSABLE_ENTITY, "the message is not text the preview can show; not sent");
    }
    let payload = m["payload"].as_str().unwrap_or_default().as_bytes().to_vec();
    if m["truncated"] == json!(true) {
        return detail(StatusCode::UNPROCESSABLE_ENTITY, "the message is larger than the preview shows; not sent");
    }
    stream_act(view.0, audit, stream_actor(principal, caller), id, crate::StreamOp::TestPublish { topic, key, payload })
        .await
}

// ------------------------------------------------------------------------------------------------- import

/// How the import answers are finished: `pending_reload`, and for `?apply=true` the reload right after the write.
async fn import_answer(
    view: &Arc<dyn crate::EngineView>,
    who: &str,
    via: &str,
    mut report: Value,
    applied: bool,
    reload: bool,
) -> Response {
    if applied && reload {
        match view.reload_by(who, via).await {
            Ok(r) => report["reload"] = r,
            Err(e) => report["reload_error"] = json!(format!("reload failed, old config kept: {e}")),
        }
    }
    report["pending_reload"] = json!(view.config_status()["pending_reload"].as_bool().unwrap_or(false));
    if report.get("applied").is_none() {
        report["applied"] = json!(applied);
    }
    with_rev(report)
}

fn who_via(
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
) -> (Actor, String, String) {
    let (who, role) =
        principal.map_or(("unknown".to_string(), "viewer"), |Extension(p)| (p.name, crate::role_name(p.role)));
    let via = caller.map_or("api", |Extension(c)| c.via).to_string();
    (Actor { who: who.clone(), role: role.into(), via: via.clone() }, who, via)
}

fn truthy_param(p: &HashMap<String, String>, key: &str, default: bool) -> bool {
    match p.get(key).map(String::as_str) {
        None => default,
        Some("true" | "1" | "yes") => true,
        Some(_) => false,
    }
}

/// `POST /api/v1/project/import`: a KEPServerEX `project.json` (the body). `?stage=true` keeps the importer's output
/// for an hour and answers with an `import_id`; otherwise a dry run (the default) answers the report and keeps
/// nothing, and `dry_run=false` with `If-Match` writes it. Into a project v2 it is the three-way merge (D-412):
/// `?prefer=yours|import` says who wins a field conflict (default yours).
#[allow(clippy::too_many_arguments)] // the extractors axum hands a handler
async fn project_import(
    Extension(w): Extension<Writes>,
    Extension(audit): Extension<Arc<AuditLog>>,
    Extension(PreviewView(view)): Extension<PreviewView>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    Query(p): Params,
    body: axum::body::Bytes,
) -> Response {
    let Some(writer) = w.0.clone() else {
        return detail(StatusCode::SERVICE_UNAVAILABLE, "the configuration API needs a config directory");
    };
    let (actor, who, via) = who_via(principal, caller);
    let if_match = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok()).map(str::to_string);
    let filename = p.get("filename").cloned();
    let (stage, dry_run, reload) =
        (truthy_param(&p, "stage", false), truthy_param(&p, "dry_run", true), truthy_param(&p, "apply", false));
    let prefer = match p.get("prefer").map(String::as_str) {
        None | Some("") => opencap_core::config::import_merge::Prefer::Yours,
        Some(text) => match opencap_core::config::import_merge::Prefer::parse(text) {
            Some(p) => p,
            None => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"detail": [{"loc": ["query", "prefer"], "msg": "prefer must be yours or import", "type": "value_error"}]})),
                )
                    .into_response();
            }
        },
    };
    let name = who.clone();
    let out = tokio::task::spawn_blocking(move || {
        if stage {
            writer.stage_import_with(&body, filename.as_deref(), &name, prefer).map(|r| (r, false))
        } else if dry_run {
            writer.import_dry_run_with(&body, filename.as_deref(), prefer).map(|r| (r, false))
        } else {
            writer
                .import_now_with(&audit, &actor, &body, filename.as_deref(), if_match.as_deref(), prefer)
                .map(|r| (r, true))
        }
    })
    .await;
    match out {
        Ok(Ok((report, applied))) => import_answer(&view, &who, &via, report, applied, reload).await,
        Ok(Err(f)) => write_failure(f),
        Err(e) => detail(StatusCode::INTERNAL_SERVER_ERROR, format!("the import failed: {e}")),
    }
}

/// `GET /api/v1/project/import/{id}`: the report of a staged import (admin: staging is part of changing the config).
async fn staged_import(
    Extension(w): Extension<Writes>,
    Extension(PreviewView(view)): Extension<PreviewView>,
    principal: Option<Extension<crate::Principal>>,
    Path(id): Path<String>,
) -> Response {
    if principal.as_ref().is_none_or(|p| p.0.role != crate::Role::Admin) {
        return detail(StatusCode::FORBIDDEN, "staged imports need the admin role");
    }
    let Some(writer) = w.0.clone() else {
        return detail(StatusCode::SERVICE_UNAVAILABLE, "the configuration API needs a config directory");
    };
    match tokio::task::spawn_blocking(move || writer.staged_report(&id)).await {
        Ok(Ok(report)) => import_answer(&view, "", "", report, false, false).await,
        Ok(Err(f)) => write_failure(f),
        Err(e) => detail(StatusCode::INTERNAL_SERVER_ERROR, format!("the import failed: {e}")),
    }
}

/// `POST /api/v1/project/import/{id}/apply`: write a staged import. `If-Match` is the report's `revision`: 412 when
/// the configuration changed since it was staged. `?apply=true` reloads right after.
#[allow(clippy::too_many_arguments)]
async fn apply_staged_import(
    Extension(w): Extension<Writes>,
    Extension(audit): Extension<Arc<AuditLog>>,
    Extension(PreviewView(view)): Extension<PreviewView>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    Query(p): Params,
    Path(id): Path<String>,
) -> Response {
    let Some(writer) = w.0.clone() else {
        return detail(StatusCode::SERVICE_UNAVAILABLE, "the configuration API needs a config directory");
    };
    let (actor, who, via) = who_via(principal, caller);
    let if_match = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok()).map(str::to_string);
    let reload = truthy_param(&p, "apply", false);
    let out = tokio::task::spawn_blocking(move || writer.apply_staged(&audit, &actor, &id, if_match.as_deref())).await;
    match out {
        Ok(Ok(report)) => import_answer(&view, &who, &via, report, true, reload).await,
        Ok(Err(f)) => write_failure(f),
        Err(e) => detail(StatusCode::INTERNAL_SERVER_ERROR, format!("the import failed: {e}")),
    }
}

/// `DELETE /api/v1/project/import/{id}`.
async fn discard_staged_import(Extension(w): Extension<Writes>, Path(id): Path<String>) -> Response {
    let Some(writer) = w.0.clone() else {
        return detail(StatusCode::SERVICE_UNAVAILABLE, "the configuration API needs a config directory");
    };
    let shown = id.clone();
    match tokio::task::spawn_blocking(move || writer.discard_staged(&id)).await {
        Ok(Ok(())) => Json(json!({"discarded": shown})).into_response(),
        Ok(Err(f)) => write_failure(f),
        Err(e) => detail(StatusCode::INTERNAL_SERVER_ERROR, format!("the import failed: {e}")),
    }
}

/// The routes, with the reader as their state. Writes answer 501 on the same paths.
pub fn routes(reader: Reader) -> Router {
    Router::new()
        .route("/api/v1/derived", get(list_derived).post(create_derived))
        .route("/api/v1/derived/_state", get(derived_state))
        .route("/api/v1/derived/_preview", axum::routing::post(preview_derived))
        .route("/api/v1/derived/{id}/reset-total", axum::routing::post(reset_derived_total))
        .route("/api/v1/derived/{id}", get(get_derived).put(put_derived).patch(patch_derived).delete(delete_derived))
        .route("/api/v1/streams", get(list_streams).post(create_stream))
        .route("/api/v1/streams/_status", get(streams_status))
        .route("/api/v1/streams/{id}/pause", axum::routing::post(pause_stream))
        .route("/api/v1/streams/{id}/resume", axum::routing::post(resume_stream))
        .route("/api/v1/streams/{id}/test-publish", axum::routing::post(test_publish_stream))
        .route("/api/v1/streams/{id}/metrics", get(stream_metrics))
        .route("/api/v1/streams/{id}/outbox", get(stream_outbox))
        .route("/api/v1/streams/{id}/dead", get(stream_dead).delete(clear_stream_dead))
        .route("/api/v1/streams/_preview", axum::routing::post(preview_stream))
        .route("/api/v1/streams/{id}", get(get_stream).put(put_stream).patch(patch_stream).delete(delete_stream))
        .route("/api/v1/connections", get(list_connections))
        .route("/api/v1/channels", get(list_channels).post(create_channel))
        .route("/api/v1/channels/{channel}", get(get_channel).patch(patch_channel).delete(delete_channel))
        .route("/api/v1/channels/{channel}/devices", get(list_channel_devices).post(create_device))
        .route("/api/v1/devices", get(list_devices))
        .route("/api/v1/project", get(project))
        .route("/api/v1/project/status", get(project_status))
        .route("/api/v1/project/revisions", get(project_revisions))
        .route("/api/v1/project/import", axum::routing::post(project_import))
        .route("/api/v1/project/import/{import_id}", get(staged_import).delete(discard_staged_import))
        .route("/api/v1/project/import/{import_id}/apply", axum::routing::post(apply_staged_import))
        .route("/api/v1/audit", get(audit))
        .with_state(reader)
}

/// `POST /api/v1/devices/{id}/tags`: one tag or a list (201).
pub async fn tags_create(
    w: Writes,
    audit: Arc<AuditLog>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    id: String,
    body: axum::body::Bytes,
) -> Response {
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    run_write(&w, audit, principal, caller, &headers, StatusCode::CREATED, move |w, a, who, im| {
        w.create_tags(a, who, &id, &body, im)
    })
    .await
}

// --------------------------------------------------------------------------------------------- tag groups (TAG-15)

/// `Channel/Device/groups[/{group path}]` of a `/devices/{*path}` route: the device id and the group path (`None` is
/// the collection). Channel and device names have no `/`, so the third segment decides, and this is looked at
/// **before** the device's own suffixes: a group named `values` or `tags` is a group, and a device named `groups`
/// stays a device.
pub fn group_route(path: &str) -> Option<(String, Option<String>)> {
    let mut parts = path.splitn(3, '/');
    let (channel, device, rest) = (parts.next()?, parts.next()?, parts.next()?);
    let id = format!("{channel}/{device}");
    if rest == "groups" {
        return Some((id, None));
    }
    rest.strip_prefix("groups/").filter(|g| !g.is_empty()).map(|g| (id, Some(g.to_string())))
}

/// `GET /api/v1/devices/{id}/groups` (the list, with `q`, `sort`, `order`, `limit`, `offset`) and
/// `GET /api/v1/devices/{id}/groups/{path}`.
pub fn groups_read(r: &Reader, id: &str, group: Option<&str>, p: &HashMap<String, String>) -> Response {
    use opencap_core::config::group_edit::{get_group, list_groups, GROUP_SORT};
    let rd = match reader(r) {
        Ok(rd) => rd,
        Err(e) => return e,
    };
    if let Some(group) = group {
        return get_group(rd, id, group).map_or_else(read_error, with_rev);
    }
    let q = match collection_query(p) {
        Ok(q) => q,
        Err(e) => return e,
    };
    match list_groups(rd, id) {
        Ok(d) => paged("groups", d["groups"].as_array().cloned().unwrap_or_default(), &d["revision"], &q, &GROUP_SORT),
        Err(e) => read_error(e),
    }
}

/// `POST /api/v1/devices/{id}/groups`: a new, empty tag group (201).
pub async fn groups_create(
    w: Writes,
    audit: Arc<AuditLog>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    id: String,
    body: axum::body::Bytes,
) -> Response {
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    run_write(&w, audit, principal, caller, &headers, StatusCode::CREATED, move |w, a, who, im| {
        w.create_group(a, who, &id, &body, im)
    })
    .await
}

/// `PATCH` (the description, the name, the parent) and `DELETE` (`?recursive=true` for a group that is not empty) of
/// `/api/v1/devices/{id}/groups/{path}`. A group has no `PUT`: its path is its identity and the description its only
/// field, so there is nothing a replace would do that the patch does not.
async fn group_write(
    w: Writes,
    audit: Arc<AuditLog>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    query: &HashMap<String, String>,
    id: String,
    group: Option<String>,
    body: axum::body::Bytes,
) -> Response {
    let allow = |methods: &'static str| {
        let mut resp = detail(StatusCode::METHOD_NOT_ALLOWED, format!("a tag group takes {methods}"));
        resp.headers_mut().insert(header::ALLOW, HeaderValue::from_static(methods));
        resp
    };
    let Some(group) = group else {
        return allow("GET, POST");
    };
    if method == axum::http::Method::DELETE {
        let recursive = match query.get("recursive").map(String::as_str) {
            None | Some("false" | "0") => false,
            Some("true" | "1") => true,
            Some(_) => return bad_param("recursive", "Input should be true or false".into(), "bool_parsing"),
        };
        return run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
            w.delete_group(a, who, &id, &group, recursive, im)
        })
        .await;
    }
    if method != axum::http::Method::PATCH {
        return allow("GET, PATCH, DELETE");
    }
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
        w.update_group(a, who, &id, &group, &body, im)
    })
    .await
}

/// Most rows a `tags:generate` dry run lists (the summary counts every tag).
const GENERATE_ROWS: usize = 5000;

fn generate_fault(loc: &str, message: String) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": [{"loc": ["body", loc], "msg": message, "type": "value_error"}], "message": message})),
    )
        .into_response()
}

/// `POST /api/v1/devices/{id}/tags:generate` (API-29, TAG-09, DEV-12): add many tags in one change.
///
/// The body is `{"template": {...}}` (a pattern, `opencap_core::config::generate`) or `{"tags": [...]}` (tags
/// proposed by a browse), plus `on_duplicate` (`fail` default, `skip`, `replace`), an optional `group` prefix and
/// `dry_run` (default `true`, also `?dry_run=`). A dry run lists each tag with `new`, `replace`, `duplicate` or
/// `invalid` (the driver's reason) and the `revision` to send as `If-Match`; `dry_run=false` adds the valid ones
/// (audited, one write). Nothing here reaches a PLC.
#[allow(clippy::too_many_arguments)] // the extractors axum hands a handler
pub async fn tags_generate(
    w: Writes,
    audit: Arc<AuditLog>,
    principal: Option<Extension<crate::Principal>>,
    caller: Option<Extension<crate::Caller>>,
    headers: axum::http::HeaderMap,
    query: HashMap<String, String>,
    id: String,
    body: axum::body::Bytes,
) -> Response {
    use opencap_core::config::generate::{generate, MAX_GENERATED};
    use opencap_core::config::writes::OnDuplicate;
    let body = match json_body(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some(obj) = body.as_object() else {
        return generate_fault("body", "the body must be an object with \"template\" or \"tags\"".into());
    };
    let pick = |key: &str| -> Option<String> {
        obj.get(key)
            .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
            .or_else(|| query.get(key).cloned())
    };
    let dry_run = !matches!(pick("dry_run").as_deref(), Some("false" | "0" | "no"));
    let Some(on_duplicate) = OnDuplicate::parse(pick("on_duplicate").as_deref().unwrap_or("fail")) else {
        return generate_fault("on_duplicate", "on_duplicate must be fail, skip or replace".into());
    };
    let mut tags: Vec<Value> = match (obj.get("template"), obj.get("tags")) {
        (Some(_), Some(_)) => return generate_fault("template", "send \"template\" or \"tags\", not both".into()),
        (Some(t), None) => match generate(t) {
            Ok(tags) => tags,
            Err(e) => return generate_fault("template", e),
        },
        (None, Some(Value::Array(a))) if !a.is_empty() && a.len() <= MAX_GENERATED => a.clone(),
        (None, Some(_)) => {
            return generate_fault("tags", format!("\"tags\" must be a list of 1 to {MAX_GENERATED} tag objects"))
        }
        (None, None) => return generate_fault("body", "send \"template\" or \"tags\"".into()),
    };
    if let Some(group) = obj.get("group").and_then(Value::as_str).map(str::trim).filter(|g| !g.is_empty()) {
        for t in &mut tags {
            if let Some(name) = t["name"].as_str().map(str::to_string) {
                t["name"] = json!(format!("{group}.{name}"));
            }
        }
    }
    if !dry_run {
        return run_write(&w, audit, principal, caller, &headers, StatusCode::OK, move |w, a, who, im| {
            w.generate_tags(a, who, &id, &tags, on_duplicate, im)
        })
        .await;
    }
    let Some(writer) = w.0.clone() else {
        return detail(StatusCode::SERVICE_UNAVAILABLE, "the configuration API needs a config directory");
    };
    let preview = tokio::task::spawn_blocking(move || writer.preview_generated(&id, &tags, on_duplicate)).await;
    let preview = match preview {
        Ok(Ok(p)) => p,
        Ok(Err(f)) => return write_failure(f),
        Err(e) => return detail(StatusCode::INTERNAL_SERVER_ERROR, format!("the preview failed: {e}")),
    };
    let count = |status: &str| preview.rows.iter().filter(|r| r.status == status).count();
    let rows: Vec<Value> = preview
        .rows
        .iter()
        .take(GENERATE_ROWS)
        .map(|r| {
            let mut t = r.tag.clone();
            if let Value::Object(o) = &mut t {
                o.insert("status".into(), json!(r.status));
                if let Some(reason) = &r.reason {
                    o.insert("reason".into(), json!(reason));
                }
            }
            t
        })
        .collect();
    with_rev(json!({
        "ok": true, "dry_run": true, "revision": preview.revision, "on_duplicate": match on_duplicate {
            OnDuplicate::Fail => "fail", OnDuplicate::Skip => "skip", OnDuplicate::Replace => "replace" },
        "summary": {"generated": preview.rows.len(), "new": count("new"), "replace": count("replace"),
                    "duplicate": count("duplicate"), "invalid": count("invalid")},
        "tags": rows, "truncated": preview.rows.len() > GENERATE_ROWS,
    }))
}
