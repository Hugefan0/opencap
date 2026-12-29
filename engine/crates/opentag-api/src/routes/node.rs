//! What this node is and does: `/api/v1/about`, `/support`, `/auth-info`, `/whoami`, `/status`, `/events`,
//! `/system/tags`, `/reload`, and its place in a pair, `/redundancy`.

use std::collections::BTreeMap;
use std::io::Write as _;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Extension, Router};
use opentag_core::time::{Digits, Timestamp};
use serde_json::{json, Value};

use opentag_core::chunks::Chunks;
use opentag_core::config::{Permission, Role, Stations};
use opentag_core::eventlog::{rank, EventQuery};

use crate::answer::{self, Answer, Problem};
use crate::auth::{Client, Who};
use crate::extract::Caller;
use crate::params::Params;
use crate::state::{App, AppState};
use crate::work::{blocking, off_runtime};

use super::devices::keep_seen;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/about", get(about))
        .route("/api/v1/support", get(support))
        .route("/api/v1/auth-info", get(auth_info))
        .route("/api/v1/whoami", get(whoami))
        .route("/api/v1/status", get(status))
        .route("/api/v1/events", get(events))
        .route("/api/v1/system/tags", get(system_tags))
        .route("/api/v1/reload", post(reload))
        .route("/api/v1/redundancy", get(pair))
        .route("/api/v1/redundancy/switchover", post(switchover))
}

async fn about(State(app): State<App>) -> Answer {
    answer::json(app.view.about())
}

async fn support(State(app): State<App>) -> Answer {
    off_runtime(move || answer::json(app.view.support())).await
}

/// What the login page has to show. Everybody may ask, so it says nothing about who has an account.
async fn auth_info(State(app): State<App>, Extension(client): Extension<Client>, headers: HeaderMap) -> Answer {
    let first_login = match () {
        () if !app.auth.offers_first_login() || !app.has_config() => "no",
        () if client.address.is_this_computer(&headers) => "here",
        () => "elsewhere",
    };
    let accounts = app.auth.accounts().overview();
    answer::json(json!({
        "open": app.auth.is_open(),
        "accounts": app.auth.has_accounts(),
        "first_login": first_login,
        "problem": accounts.problem,
        "tokens_are_passwords": accounts.tokens_are_passwords,
    }))
}

/// Who asks and what they may change, so that a client can leave out what would be refused.
async fn whoami(State(app): State<App>, Extension(who): Extension<Who>, caller: Caller) -> Answer {
    let (open, read_only) = (app.auth.is_open(), app.auth.open_read_only());
    let refused = match () {
        () if !app.has_config() => Some("the API runs without a config directory".to_string()),
        () if caller.role.somewhere().has(Permission::EditProject) => None,
        () if open => Some(read_only),
        () => {
            let role = caller.role.as_str();
            Some(format!("this account has the {role} role: changes of the project need the permission project.edit"))
        }
    };
    let writable = refused.is_none();
    // what belongs to no single station
    let whole = writable && caller.role.has(Permission::EditProject);
    let mut body = json!({
        "name": caller.name,
        "role": caller.role.as_str(),
        "permissions": caller.role.may().names(),
        "change_password": who.has_to_choose_a_password(),
        "open": open,
        "config_writable": writable,
        "streams_writable": whole,
        "import_writable": whole,
    });
    if let Some(stations) = caller.role.stations() {
        body["stations"] = stations.to_json();
        body["permissions_at"] = stations.permissions_json();
    }
    if let Some(why) = refused {
        body["config_writable_reason"] = json!(why);
    }
    // the pipeline says whether the audit log can be written, which an entry on its way to the disk may hold
    body["writes"] = blocking("the state of the writes", move || plc_writes(&app, caller.role)).await?;
    answer::json(body)
}

/// What the caller can do with PLC writes (RFC 0002): `built` (the build has them), `enabled` (the node has turned them
/// on), `kill_switch`, the node's `interfaces`, `can_write` (the role may ask for a write, and writes are on) and
/// `can_maintain` (it may open a maintenance window). An account with access by station can write at one
/// of them at least. A tag still needs its own grant: whether one value may be written
/// only the pipeline says.
fn plc_writes(app: &AppState, role: Role) -> Value {
    #[cfg(feature = "writes")]
    if let Some(service) = &app.writes {
        let status = service.status();
        let on = status["enabled"] == true && status["kill_switch"] == false;
        return json!({"built": true, "enabled": status["enabled"], "kill_switch": status["kill_switch"],
                      "interfaces": status["interfaces"], "can_write": on && role.somewhere().has(Permission::WritePlc),
                      "can_maintain": on && role.has(Permission::Maintain)});
    }
    let _ = (app, role);
    json!({"built": cfg!(feature = "writes"), "enabled": false, "kill_switch": false, "interfaces": [],
           "can_write": false, "can_maintain": false})
}

/// The health, the channels and the state of the configuration in one answer: what the UI asks every few seconds.
async fn status(State(app): State<App>, caller: Caller) -> Answer {
    off_runtime(move || {
        let engine = &app.view;
        let (mut health, mut channels) = (engine.health(), engine.channels_summary());
        if caller.sees_only().is_some() {
            keep_seen(&caller, &mut channels, "name");
            let mut states = BTreeMap::<&str, u64>::new();
            for device in channels.as_array().into_iter().flatten().flat_map(|c| c["devices"].as_array()).flatten() {
                *states.entry(device["state"].as_str().unwrap_or("offline")).or_default() += 1;
            }
            health["devices"] = json!(states);
            health["channels"] = json!(channels.as_array().map_or(0, Vec::len));
        }
        answer::json(json!({"health": health, "channels": channels, "config": pending_for(&app, &caller)}))
    })
    .await
}

/// What a reload would change, without the names of the stations that the caller does not see.
pub(super) fn pending_for(app: &AppState, caller: &Caller) -> Value {
    let mut pending = app.view.config_status();
    let Some(only) = caller.sees_only() else { return pending };
    keep_names(only, &mut pending["channels"]);
    pending["connections_changed"] = json!([]);
    if pending["error"].is_string() {
        pending["error"] = json!(ELSEWHERE);
    }
    pending
}

/// The error of the configuration, for whoever does not see all of it: it can name what is wrong anywhere.
pub(super) const ELSEWHERE: &str = "the stored configuration does not load: an admin sees why";

/// Of lists of channels by name, those that may be seen.
fn keep_names(only: &Stations, lists: &mut Value) {
    for list in lists.as_object_mut().into_iter().flat_map(|lists| lists.values_mut()) {
        if let Value::Array(names) = list {
            names.retain(|name| name.as_str().is_none_or(|name| only.show(name)));
        }
    }
}

/// `?since=&severity=&source=&limit=&before=` (G6): the log of the node, the newest first.
async fn events(State(app): State<App>, caller: Caller, params: Params) -> Answer {
    let bad = |name: &str| Problem::new(StatusCode::UNPROCESSABLE_ENTITY, format!("bad {name}"));
    let number = |name: &str| params.get(name).map(str::parse::<u64>).transpose().map_err(|_| bad(name));
    let (limit, before) = (number("limit")?, number("before")?);
    let severity = params.get("severity");
    if severity.is_some_and(|name| rank(name).is_none()) {
        return Err(bad("severity"));
    }
    let since = params.get("since").map(Timestamp::parse).transpose().map_err(|_| bad("since"))?;
    answer::json(app.view.events(&EventQuery {
        // the log compares texts, so the time is written as the log writes it
        since: since.map(|t| t.rfc3339(Digits::Micros)),
        severity: severity.map(str::to_string),
        source: params.text("source").map(str::to_string),
        only: caller.sees_only(),
        limit: limit.map(|n| n as usize),
        before,
    }))
}

/// The entries of a page of the system tags: by default.
const SYSTEM_PAGE: usize = 500;

/// The tags the node makes about itself, those whose path starts with `?prefix=`: all of them, or with `q`, `limit`, `offset`
/// or `at` a page, sorted by path (D-796). Whoever sees only some stations is refused by the guard.
async fn system_tags(State(app): State<App>, params: Params) -> Answer {
    let prefix = params.get("prefix").unwrap_or_default().to_string();
    if !["q", "limit", "offset", "at"].iter().any(|name| params.get(name).is_some()) {
        return off_runtime(move || {
            let text = all_system_tags(&app, &prefix)
                .map_err(|e| Problem::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            Ok(answer::written("application/json", text))
        })
        .await;
    }
    let list = params.collection()?;
    let at = params.text("at").map(str::to_string);
    off_runtime(move || {
        let needle = list.q.unwrap_or_default().to_lowercase();
        let mut paths: Vec<String> = app.view.system_tag_names(&prefix).into_iter().map(|(path, _)| path).collect();
        paths.retain(|path| needle.is_empty() || path.to_lowercase().contains(&needle));
        paths.sort_unstable();
        let limit = list.limit.unwrap_or(SYSTEM_PAGE);
        let place = at.and_then(|at| paths.binary_search(&at).ok());
        let offset = place.map_or(list.offset, |place| place - place % limit);
        let total = paths.len();
        let page: Vec<String> = paths.into_iter().skip(offset).take(limit).collect();
        let mut body = app.view.system_tags_at(&page);
        body["total"] = json!(total);
        body["limit"] = json!(limit);
        body["offset"] = json!(offset);
        answer::json(body)
    })
    .await
}

/// `{"items", "revision"}` of all of them as text. A large node has tens of thousands, which as values take many times the room
/// of their text, so there are only those of one page at a time (D-819).
fn all_system_tags(app: &AppState, prefix: &str) -> std::io::Result<Chunks> {
    let paths: Vec<String> = app.view.system_tag_names(prefix).into_iter().map(|(path, _)| path).collect();
    let mut text = Chunks::new();
    text.write_all(b"{\"items\":[")?;
    let mut first = true;
    for page in paths.chunks(SYSTEM_PAGE) {
        for item in app.view.system_tags_at(page)["items"].as_array().into_iter().flatten() {
            if !std::mem::take(&mut first) {
                text.write_all(b",")?;
            }
            serde_json::to_writer(&mut text, item)?;
        }
    }
    text.write_all(b"],\"revision\":")?;
    serde_json::to_writer(&mut text, &app.view.system_tags_at(&[])["revision"])?;
    text.write_all(b"}")?;
    Ok(text)
}

/// Load the configuration on disk. One that does not load leaves the running one as it is.
pub(super) async fn reload(State(app): State<App>, caller: Caller) -> Answer {
    let done = app.view.reload_by(&caller.name, caller.via).await;
    let only = caller.sees_only();
    let mut done = done.map_err(|why| {
        let why = if only.is_some() { ELSEWHERE } else { &why };
        Problem::new(StatusCode::BAD_REQUEST, format!("reload failed, old config kept: {why}"))
    })?;
    if let Some(only) = only {
        keep_names(only, &mut done);
    }
    answer::json(done)
}

async fn pair(State(app): State<App>) -> Answer {
    answer::json(app.view.redundancy())
}

/// Hand the duty over to the peer.
async fn switchover(State(app): State<App>, caller: Caller) -> Answer {
    tracing::info!(who = %caller.name, "pair.switchover_asked");
    let done = app.view.redundancy_switchover(&caller.name).await;
    answer::json(done.map_err(|why| Problem::new(StatusCode::CONFLICT, why))?)
}
