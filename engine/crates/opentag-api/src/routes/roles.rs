//! `/api/v1/roles`: what somebody may do, by the name of their role (RFC 0005 section 12). Three roles are built in and stay as they are.
//! Whoever changes the others needs `users.manage`, and themselves every permission that a role has before or after.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, put};
use axum::{Extension, Json, Router};
use opentag_core::accounts::{OwnRole, Refused};
use opentag_core::config::{Permission, Permissions, Role};
use serde_json::{json, Value};

use crate::answer::{self, Answer, Problem};
use crate::auth::{Client, Who};
use crate::extract::Caller;
use crate::fields::{required, Fields};
use crate::state::App;
use crate::work::blocking;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/roles", get(list).post(create))
        .route("/api/v1/roles/{name}", put(replace).delete(delete))
}

/// More than enough to say what a role is for.
const LONGEST_DESCRIPTION: usize = 500;

fn row(role: &Role, description: &str) -> Value {
    json!({"name": role.as_str(), "description": description, "permissions": role.may().names(),
           "built_in": role.is_built_in()})
}

/// The built-in roles and then the others by name, with how many accounts have each for whoever may see the accounts, and all permissions
/// there are.
async fn list(State(app): State<App>, caller: Caller) -> Answer {
    let sees_accounts = caller.role.has(Permission::ManageUsers);
    let looked = blocking("the read of the roles", move || {
        let accounts = app.auth.accounts();
        let own = accounts.own_roles();
        let built_in = Role::BUILT_IN.into_iter().map(|role| OwnRole { role, description: String::new() });
        let used = if sees_accounts { accounts.list() } else { Vec::new() };
        let with_count = |own: OwnRole| {
            let mut row = row(&own.role, &own.description);
            if sees_accounts {
                row["accounts"] = json!(used.iter().filter(|account| account.role == own.role).count());
            }
            row
        };
        built_in.chain(own).map(with_count).collect::<Vec<_>>()
    });
    answer::json(json!({"roles": looked.await?, "permissions": Permissions::ALL.names()}))
}

/// `{description, permissions}`, and the `name` where the path has none.
fn wanted(mut fields: Fields, name: Option<String>) -> Result<OwnRole, Problem> {
    let name = name.map_or_else(|| required("name", fields.text("name")?), Ok)?;
    let names = |value: &Value| {
        let names = value.as_array()?.iter().map(Value::as_str).collect::<Option<Vec<_>>>()?;
        Permissions::named(names).ok()
    };
    let what = format!("a list of permissions: {}", Permissions::ALL.names().join(", "));
    let may = required("permissions", fields.take("permissions", &what, names)?)?;
    let description = fields.text("description")?.unwrap_or_default().trim().to_string();
    fields.end()?;
    if description.chars().count() > LONGEST_DESCRIPTION {
        let text = format!("description has at most {LONGEST_DESCRIPTION} characters");
        return Err(Problem::invalid(&["body", "description"], text));
    }
    if Role::built_in(&name).is_some() {
        return Err(Refused::BuiltIn(name).into());
    }
    let role = Role::new(&name, may).map_err(Refused::BadRole)?;
    Ok(OwnRole { role, description })
}

async fn create(
    State(app): State<App>,
    Extension(who): Extension<Who>,
    Extension(client): Extension<Client>,
    body: Bytes,
) -> Answer {
    let new = wanted(Fields::of(&body)?, None)?;
    let made = row(&new.role, &new.description);
    app.auth
        .change(who, &client, &app.audit, move |accounts, by, record| accounts.create_role(by, &new, record))
        .await?;
    Ok((StatusCode::CREATED, Json(made)).into_response())
}

/// Every account that has the role is signed out, and what it asked for ends, when its permissions change.
async fn replace(
    State(app): State<App>,
    Path(name): Path<String>,
    Extension(who): Extension<Who>,
    Extension(client): Extension<Client>,
    body: Bytes,
) -> Answer {
    let new = wanted(Fields::of(&body)?, Some(name))?;
    let made = row(&new.role, &new.description);
    app.auth
        .change(who, &client, &app.audit, move |accounts, by, record| accounts.change_role(by, &new, record))
        .await?;
    answer::json(made)
}

async fn delete(
    State(app): State<App>,
    Path(name): Path<String>,
    Extension(who): Extension<Who>,
    Extension(client): Extension<Client>,
) -> Answer {
    let gone = name.clone();
    app.auth
        .change(who, &client, &app.audit, move |accounts, by, record| accounts.delete_role(by, &name, record))
        .await?;
    answer::json(json!({"deleted": gone}))
}
