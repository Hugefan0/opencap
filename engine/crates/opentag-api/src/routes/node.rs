//! What this node is and does: `/api/v1/about`, `/support`, `/auth-info`, `/whoami`, `/status`, `/events`,
//! `/system/tags`, `/reload`, and its place in a pair, `/redundancy`.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Extension, Router};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use opentag_core::config::{Permission, Role};
use opentag_core::eventlog::{rank, EventQuery};

use crate::answer::{self, Answer, Problem};
use crate::auth::{Client, Who};
use crate::extract::Caller;
use crate::params::Params;
use crate::state::{App, AppState};
use crate::work::{blocking, off_runtime};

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
        () if caller.role.has(Permission::EditProject) => None,
        () if open => Some(read_only),
        () => {
            let role = caller.role.as_str();
            Some(format!("this account has the {role} role: changes of the project need the permission project.edit"))
        }
    };
    let writable = refused.is_none();
    let mut body = json!({
        "name": caller.name,
        "role": caller.role.as_str(),
        "permissions": caller.role.may().names(),
        "change_password": who.has_to_choose_a_password(),
        "open": open,
        "config_writable": writable,
        "streams_writable": writable,
        "import_writable": writable,
    });
    if let Some(why) = refused {
        body["config_writable_reason"] = json!(why);
    }
    // the pipeline says whether the audit log can be written, which an entry on its way to the disk may hold
    body["writes"] = blocking("the state of the writes", move || plc_writes(&app, caller.role)).await?;
    answer::json(body)
}

/// What the caller can do with PLC writes (RFC 0002): `built` (the build has them), `enabled` (the node has turned them
/// on), `kill_switch`, the node's `interfaces`, `can_write` (the role may ask for a write, and writes are on) and
/// `can_maintain` (it may open a maintenance window). A tag still needs its own grant: whether one value may be written
/// only the pipeline says.
fn plc_writes(app: &AppState, role: Role) -> Value {
    #[cfg(feature = "writes")]
    if let Some(service) = &app.writes {
        let status = service.status();
        let on = status["enabled"] == true && status["kill_switch"] == false;
        return json!({"built": true, "enabled": status["enabled"], "kill_switch": status["kill_switch"],
                      "interfaces": status["interfaces"], "can_write": on && role.has(Permission::WritePlc),
                      "can_maintain": on && role.has(Permission::Maintain)});
    }
    let _ = (app, role);
    json!({"built": cfg!(feature = "writes"), "enabled": false, "kill_switch": false, "interfaces": [],
           "can_write": false, "can_maintain": false})
}

/// The health, the channels and the state of the configuration in one answer: what the UI asks every few seconds.
async fn status(State(app): State<App>) -> Answer {
    off_runtime(move || {
        let engine = &app.view;
        answer::json(json!({"health": engine.health(), "channels": engine.channels_summary(),
                            "config": engine.config_status()}))
    })
    .await
}

/// `?since=&severity=&source=&limit=&before=` (G6): the log of the node, the newest first.
async fn events(State(app): State<App>, params: Params) -> Answer {
    let bad = |name: &str| Problem::new(StatusCode::UNPROCESSABLE_ENTITY, format!("bad {name}"));
    let number = |name: &str| params.get(name).map(str::parse::<u64>).transpose().map_err(|_| bad(name));
    let (limit, before) = (number("limit")?, number("before")?);
    let severity = params.get("severity");
    if severity.is_some_and(|name| rank(name).is_none()) {
        return Err(bad("severity"));
    }
    let since = params.get("since").map(DateTime::parse_from_rfc3339).transpose().map_err(|_| bad("since"))?;
    answer::json(app.view.events(&EventQuery {
        // the log compares texts, so the time is written as the log writes it
        since: since.map(|t| t.with_timezone(&Utc).format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()),
        severity: severity.map(str::to_string),
        source: params.text("source").map(str::to_string),
        limit: limit.map(|n| n as usize),
        before,
    }))
}

/// The tags the node makes about itself, those whose path starts with `?prefix=`.
async fn system_tags(State(app): State<App>, params: Params) -> Answer {
    off_runtime(move || answer::json(app.view.system_tags(params.get("prefix").unwrap_or("")))).await
}

/// Load the configuration on disk. One that does not load leaves the running one as it is.
pub(super) async fn reload(State(app): State<App>, caller: Caller) -> Answer {
    let done = app.view.reload_by(&caller.name, caller.via).await;
    answer::json(
        done.map_err(|why| Problem::new(StatusCode::BAD_REQUEST, format!("reload failed, old config kept: {why}")))?,
    )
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
