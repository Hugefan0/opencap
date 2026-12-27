//! `/api/v1/users`: the accounts, for whoever may manage them (RFC 0005 section 4). The last change wins, so there is no `If-Match`. A name means the
//! same account in whatever case it is written. No answer has anything of a password.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, patch};
use axum::{Extension, Json, Router};
use opentag_core::accounts::{Account, NewAccount, Patch};
use serde_json::{json, Value};

use crate::answer::{self, Answer};
use crate::auth::{Client, Who};
use crate::fields::{required, Fields};
use crate::state::App;
use crate::work::blocking;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/users", get(list).post(create))
        .route("/api/v1/users/{name}", patch(change).delete(delete))
}

fn row(account: &Account) -> Value {
    let mut row = json!({"name": account.name, "role": account.role.as_str(), "enabled": account.enabled,
                         "change_password": account.change_password});
    if let Some(stations) = account.role.stations() {
        row["stations"] = stations.to_json();
    }
    row
}

/// All accounts by name, and whether the API can change them or why not.
async fn list(State(app): State<App>) -> Answer {
    // it tries whether a change could be written
    let looked =
        blocking("the read of the accounts", move || (app.auth.accounts().list(), app.auth.why_fixed(&app.audit)));
    let (accounts, why_fixed) = looked.await?;
    let users: Vec<Value> = accounts.iter().map(row).collect();
    let mut body = json!({"users": users, "writable": why_fixed.is_none()});
    if let Some(why) = why_fixed {
        body["writable_reason"] = json!(why.to_string());
        body["reason"] = json!(why.reason());
    }
    answer::json(body)
}

/// `{name, role, password, change_password}`, or `stations` in the place of `role`: `{"<station>": ["read", "write", "edit"]}`, with
/// `*` for all of them. Without `change_password` the account has to choose its own at the first sign-in.
async fn create(
    State(app): State<App>,
    Extension(who): Extension<Who>,
    Extension(client): Extension<Client>,
    body: Bytes,
) -> Answer {
    let mut fields = Fields::of(&body)?;
    let (name, role) = (fields.text("name")?, app.auth.role_in(&mut fields)?);
    let (password, change_password) = (fields.text("password")?, fields.flag("change_password")?);
    fields.end()?;
    let new = NewAccount {
        name: required("name", name)?,
        role: required("role", role)?,
        password: required("password", password)?,
        change_password,
    };
    let work = app.auth.change(who, &client, &app.audit, move |accounts, by, record| accounts.create(by, &new, record));
    let made = work.await?.as_ref().map(row);
    Ok((StatusCode::CREATED, Json(made)).into_response())
}

/// `{role or stations, enabled, password, change_password}`, any of them.
async fn change(
    State(app): State<App>,
    Path(name): Path<String>,
    Extension(who): Extension<Who>,
    Extension(client): Extension<Client>,
    body: Bytes,
) -> Answer {
    let mut fields = Fields::of(&body)?;
    let patch = Patch {
        role: app.auth.role_in(&mut fields)?,
        enabled: fields.flag("enabled")?,
        password: fields.text("password")?,
        change_password: fields.flag("change_password")?,
    };
    fields.end()?;
    let work = app
        .auth
        .change(who, &client, &app.audit, move |accounts, by, record| accounts.change(by, &name, &patch, record));
    answer::json(work.await?.as_ref().map(row))
}

async fn delete(
    State(app): State<App>,
    Path(name): Path<String>,
    Extension(who): Extension<Who>,
    Extension(client): Extension<Client>,
) -> Answer {
    // as the account wrote it, not as the path does
    let deleted = app.auth.accounts().find(&name).map_or_else(|| name.clone(), |account| account.name);
    let work =
        app.auth.change(who, &client, &app.audit, move |accounts, by, record| accounts.delete(by, &name, record));
    work.await?;
    answer::json(json!({"deleted": deleted}))
}
