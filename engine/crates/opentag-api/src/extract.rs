//! What a handler takes from a request. Each is an extractor, so a handler says in its arguments what it needs:
//!
//! - [`Caller`]: who asks;
//! - [`Params`](crate::params::Params): the query;
//! - [`JsonBody`]: a document;
//! - [`Edit`]: a change of the configuration, with who makes it and `If-Match`;
//! - [`Act`]: an action on the running engine that is written to the audit log.
//!
//! They are taken in the order of the arguments, and the first that refuses is the answer.

use std::convert::Infallible;

use axum::body::Bytes;
use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use opentag_core::config::audit::{Actor, AuditLog, Change};
use opentag_core::config::move_edit::Rename;
use opentag_core::config::writes::{ConfigWriter, Outcome, WriteFailure};
use opentag_core::config::{station_of, Permission, Role, Stations};

use crate::answer::{self, quoted, Answer, Problem};
use crate::auth::{Client, Who};
use crate::refusals::UNKNOWN;
use crate::state::App;
use crate::view::EngineView;
use crate::work::blocking;

/// Who asks, as the guard found out. On the open paths nobody is known.
#[derive(Debug, Clone)]
pub(crate) struct Caller {
    /// The name of the account, as it is stored.
    pub name: String,
    pub role: Role,
    /// Of the account, which the write pipeline looks up again: [`Account::person`](opentag_core::accounts::Account::person).
    #[cfg_attr(not(feature = "writes"), allow(dead_code))]
    pub person: u64,
    /// `ui` for the web UI, else `api`.
    pub via: &'static str,
    /// The address the request came from: the write pipeline records it.
    #[cfg_attr(not(feature = "writes"), allow(dead_code))]
    pub client: String,
}

impl Caller {
    pub fn new(who: &Who, client: &Client) -> Self {
        let person = who.account().map_or(0, |account| account.person);
        Self { name: who.name().into(), role: who.role(), person, via: client.via, client: client.address.text() }
    }

    fn nobody() -> Self {
        Self { name: UNKNOWN.into(), role: Role::Viewer, person: 0, via: "api", client: UNKNOWN.into() }
    }

    /// 403 for whoever may not do this. For what the guard cannot tell from the method and the path.
    pub fn must_have(&self, permission: Permission) -> Result<(), Problem> {
        if self.role.has(permission) {
            return Ok(());
        }
        let (name, role) = (quoted(&self.name), self.role.as_str());
        let text = format!("{name} has the role {role}: this needs the permission {}", permission.as_str());
        Err(Problem::because(StatusCode::FORBIDDEN, "role", text))
    }

    /// Where they have access, when they do not see the whole node: an answer has nothing of another station then.
    pub fn sees_only(&self) -> Option<&'static Stations> {
        self.role.sees_only()
    }

    /// Does this device, this tag or this channel exist for them? `path` begins with the name of the station.
    pub fn sees(&self, path: &str) -> bool {
        self.role.has_at(Permission::Read, station_of(path))
    }

    /// 403 for whoever may not do this at the station that `path` begins with.
    pub fn must_have_at(&self, permission: Permission, path: &str) -> Result<(), Problem> {
        let station = station_of(path);
        if self.role.has_at(permission, station) {
            return Ok(());
        }
        if self.role.stations().is_none() {
            return self.must_have(permission);
        }
        let (name, station) = (quoted(&self.name), quoted(station));
        let text = format!("{name} lacks the permission {} at the station {station}", permission.as_str());
        Err(Problem::because(StatusCode::FORBIDDEN, "role", text))
    }

    /// 403 for whoever may do this at no station. For what belongs to none yet: a device that is not saved.
    pub fn must_have_somewhere(&self, permission: Permission) -> Result<(), Problem> {
        if self.role.somewhere().has(permission) {
            Ok(())
        } else {
            self.must_have(permission)
        }
    }

    /// The caller as the audit log names them.
    pub fn actor(self) -> Actor {
        Actor { who: self.name, role: self.role.as_str().into(), via: self.via.into() }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        Ok(parts.extensions.get().cloned().unwrap_or_else(Self::nobody))
    }
}

/// The body as a JSON document; 422 `json_invalid` when it is none.
pub(crate) struct JsonBody(pub Value);

impl JsonBody {
    pub fn parse(body: &[u8]) -> Result<Value, Problem> {
        serde_json::from_slice(body)
            .map_err(|e| Problem::invalid_as("json_invalid", &["body"], format!("invalid JSON: {e}")))
    }

    /// [`JsonBody::parse`] for the routes that refuse a body with a text, not with a list of faults: those that ask
    /// a device, and those of the write pipeline.
    pub fn parse_or_say(body: &[u8]) -> Result<Value, Problem> {
        serde_json::from_slice(body)
            .map_err(|e| Problem::new(StatusCode::UNPROCESSABLE_ENTITY, format!("invalid JSON: {e}")))
    }
}

impl<S: Send + Sync> FromRequest<S> for JsonBody {
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Response> {
        let body = Bytes::from_request(req, state).await.map_err(IntoResponse::into_response)?;
        Self::parse(&body).map(Self).map_err(IntoResponse::into_response)
    }
}

/// A change of the configuration: who makes it, and which revision of it they have seen.
pub(crate) struct Edit {
    app: App,
    actor: Actor,
    if_match: Option<String>,
}

impl FromRequestParts<App> for Edit {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Infallible> {
        let Ok(caller) = Caller::from_request_parts(parts, app).await;
        let if_match = parts.headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok()).map(str::to_string);
        Ok(Self { app: app.clone(), actor: caller.actor(), if_match })
    }
}

impl Edit {
    /// Make the change and answer with what it did. `change` is a call of one method of [`ConfigWriter`], which takes
    /// the audit log, who asks, and the revision of `If-Match` as they are handed to it.
    pub async fn make<F>(self, change: F) -> Answer
    where
        F: FnOnce(&ConfigWriter, &AuditLog, &Actor, Option<&str>) -> Result<Outcome, WriteFailure> + Send + 'static,
    {
        answer::revised(self.run("the change", change).await?.body())
    }

    /// [`Edit::make`] for a change that adds something: 201.
    pub async fn create<F>(self, change: F) -> Answer
    where
        F: FnOnce(&ConfigWriter, &AuditLog, &Actor, Option<&str>) -> Result<Outcome, WriteFailure> + Send + 'static,
    {
        let mut answer = self.make(change).await?;
        *answer.status_mut() = StatusCode::CREATED;
        Ok(answer)
    }

    /// [`Edit::make`] for a change that may give something another name: `dry_run` says what it would do and changes nothing.
    pub async fn rename<F>(self, dry_run: bool, change: F) -> Answer
    where
        F: FnOnce(&ConfigWriter, Rename<'_>, &AuditLog, &Actor, Option<&str>) -> Result<Outcome, WriteFailure>
            + Send
            + 'static,
    {
        let app = self.app.clone();
        let make = move |writer: &ConfigWriter, audit: &AuditLog, actor: &Actor, if_match: Option<&str>| {
            let access = app.auth.access(audit);
            change(writer, Rename { dry_run, access: Some(&access) }, audit, actor, if_match)
        };
        self.make(make).await
    }

    /// Something else that needs the writer: the preview of a change, a step of an import. 503 without a directory of
    /// the configuration. `what` is what a 500 calls it: "{what} failed".
    pub async fn run<T, F>(self, what: &str, work: F) -> Result<T, Problem>
    where
        T: Send + 'static,
        F: FnOnce(&ConfigWriter, &AuditLog, &Actor, Option<&str>) -> Result<T, WriteFailure> + Send + 'static,
    {
        let done = blocking(what, move || {
            let writer = self.app.writer()?;
            Ok(work(writer, &self.app.audit, &self.actor, self.if_match.as_deref())?)
        });
        done.await?
    }
}

/// An action on the running engine by somebody the audit log names.
pub(crate) struct Act {
    app: App,
    pub actor: Actor,
}

impl FromRequestParts<App> for Act {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Infallible> {
        let Ok(caller) = Caller::from_request_parts(parts, app).await;
        Ok(Self { app: app.clone(), actor: caller.actor() })
    }
}

/// Writes the record of an action, given what is about to be done. An `Err` stops the action.
pub(crate) type Record<'a> = &'a mut dyn FnMut(&Value) -> Result<(), String>;

impl Act {
    /// Do something that the engine records before it does it: when the record cannot be written, nothing is done.
    /// `action` and `target` are what the audit log calls it, `what` is what a 500 calls it.
    pub async fn run<E, F>(self, what: &str, action: impl Into<String>, target: String, act: F) -> Answer
    where
        E: Send + 'static,
        Problem: From<E>,
        F: FnOnce(&dyn EngineView, &str, Record<'_>) -> Result<Value, E> + Send + 'static,
    {
        let action = action.into();
        let done = blocking(what, move || {
            act(&*self.app.view, &target, &mut |detail| self.record(&action, &target, detail.clone()))
        });
        answer::json(done.await??)
    }

    /// Write a record to the audit log.
    pub fn record(&self, action: &str, target: &str, detail: Value) -> Result<(), String> {
        let change =
            Change { action: action.into(), target: target.into(), detail: Some(detail), ..Default::default() };
        self.app.audit.record(&self.actor, &change).map(drop).map_err(|e| e.to_string())
    }

    pub fn engine(&self) -> &dyn EngineView {
        &*self.app.view
    }
}

/// The answer when the record of an action could not be written.
pub(crate) fn not_recorded(why: &str) -> Problem {
    let text = format!("the audit log cannot be written, nothing was done: {why}");
    Problem::new(StatusCode::SERVICE_UNAVAILABLE, text)
}
