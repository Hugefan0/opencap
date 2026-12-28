//! `/api/v1/devices`: a device in the project and as it runs.
//!
//! The id of a device is `<channel>/<device>`, so nothing below a device can have a route of its own: one route takes all
//! of it, [`At`] says what a path is about, and the handlers hand over:
//!
//! - [`running`]: what the engine has of the device now (`/status`, `/values`, `/plan`, `/dynamic-tags`, `/read-once`);
//! - [`probe`]: what is asked of the device itself (`/identity`, `/browse`, `/field-check`, and a test read);
//! - its write grants, which only their own two paths change (`/writes`, `/write-grants/{tag}`);
//! - [`tags`] and [`groups`]: its tags and their groups in the project.

use axum::body::Bytes;
use axum::extract::{FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde_json::Value;

use opentag_core::config::reader::DEVICE_SORT;
use opentag_core::config::Permission;

use crate::answer::{self, quoted, Answer, Problem};
use crate::extract::{Caller, Edit, JsonBody};
use crate::params::Params;
use crate::state::App;
use crate::work::off_runtime;

mod groups;
pub(crate) mod probe;
pub(super) mod running;
mod tags;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/devices", get(list))
        .route("/api/v1/devices/test", post(probe::test))
        .route("/api/v1/devices/browse", post(probe::browse_unsaved))
        .route("/api/v1/devices/{*path}", get(read).post(act).put(change).patch(change).delete(change))
}

/// What a path below `/api/v1/devices/` is about.
#[derive(Debug, PartialEq)]
struct At {
    /// The id of the device, `<channel>/<device>`.
    id: String,
    part: Part,
}

#[derive(Debug, PartialEq)]
enum Part {
    Device,
    Tags,
    Tag(String),
    Generate,
    Groups,
    Group(String),
    Status,
    Values,
    Plan,
    DynamicTags,
    ReadOnce,
    Identity,
    Browse,
    FieldCheck,
    /// The switch of the device for writes to it.
    Writes,
    /// The write grant of a tag. Its own path, because the name of a tag may end in anything.
    WriteGrant(String),
}

impl At {
    /// No name of a channel or a device has a `/`, so the third part of the path says what it is about. The end of the
    /// path does not: a tag may be called `status`, and a device `tags`. `None`: nothing is there.
    fn new(path: &str) -> Option<Self> {
        let mut parts = path.splitn(3, '/');
        let id = format!("{}/{}", parts.next()?, parts.next()?);
        let part = match parts.next() {
            None => Part::Device,
            Some("tags") => Part::Tags,
            Some("tags:generate") => Part::Generate,
            Some("groups") => Part::Groups,
            Some("status") => Part::Status,
            Some("values") => Part::Values,
            Some("plan") => Part::Plan,
            Some("dynamic-tags") => Part::DynamicTags,
            Some("read-once") => Part::ReadOnce,
            Some("identity") => Part::Identity,
            Some("browse") => Part::Browse,
            Some("field-check") => Part::FieldCheck,
            Some("writes") => Part::Writes,
            Some(below) => match below.split_once('/')? {
                (_, "") => return None,
                ("tags", name) => Part::Tag(name.into()),
                ("write-grants", name) => Part::WriteGrant(name.into()),
                ("groups", path) => Part::Group(path.into()),
                _ => return None,
            },
        };
        Some(Self { id, part })
    }
}

impl FromRequestParts<App> for At {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Response> {
        let Path(path) = Path::<String>::from_request_parts(parts, app).await.map_err(IntoResponse::into_response)?;
        let Ok(caller) = Caller::from_request_parts(parts, app).await;
        // a device of a station that somebody has no access to is not there for them
        let at = Self::new(&path).filter(|at| caller.sees(&at.id));
        at.ok_or_else(|| unknown(&path).into_response())
    }
}

impl Part {
    /// 403 for a request that is no read and that the caller may not make. The guard leaves this to the handler: only here a path has
    /// been taken apart, and `%77rites` is `writes`.
    fn is_for(&self, caller: &Caller, id: &str) -> Result<(), Problem> {
        let permission = match self {
            Part::ReadOnce | Part::Browse | Part::FieldCheck => Permission::ProbeDevices,
            Part::Writes | Part::WriteGrant(_) => Permission::GrantWrites,
            _ => Permission::EditProject,
        };
        caller.must_have_at(permission, id)
    }

    /// 405 for a method that is not one of [`Part::methods`].
    fn refuses(&self) -> Problem {
        let methods = self.methods();
        let refused = Problem::new(StatusCode::METHOD_NOT_ALLOWED, format!("this path takes {methods}"));
        refused.with_header(header::ALLOW, HeaderValue::from_static(methods))
    }

    fn methods(&self) -> &'static str {
        match self {
            Part::Device | Part::Tag(_) => "GET, PUT, PATCH, DELETE",
            Part::Tags => "GET, POST, PATCH, DELETE",
            Part::Group(_) => "GET, PATCH, DELETE",
            Part::Groups | Part::Browse => "GET, POST",
            Part::Status | Part::Values | Part::Plan | Part::DynamicTags | Part::Identity => "GET",
            Part::Generate | Part::ReadOnce | Part::FieldCheck => "POST",
            Part::Writes | Part::WriteGrant(_) => "PUT, DELETE",
        }
    }
}

/// Leaves out of a list what is of a station that the caller does not see. `path`: the field that begins with its name.
pub(super) fn keep_seen(caller: &Caller, list: &mut Value, path: &str) {
    if let (Some(only), Value::Array(items)) = (caller.sees_only(), list) {
        items.retain(|item| item[path].as_str().is_some_and(|path| only.show(path)));
    }
}

/// 404 for a device the project does not have.
pub(super) fn unknown(id: &str) -> Problem {
    Problem::new(StatusCode::NOT_FOUND, format!("unknown device {}", quoted(id)))
}

/// 404 for a device the engine does not poll.
fn not_polled(id: &str) -> Problem {
    Problem::new(StatusCode::NOT_FOUND, format!("device {} is not polled", quoted(id)))
}

/// `?channel=` and the parameters of a list.
async fn list(State(app): State<App>, caller: Caller, params: Params) -> Answer {
    off_runtime(move || {
        let reader = app.reader()?;
        let query = params.collection()?;
        let mut found = reader.list_devices(params.get("channel"))?;
        keep_seen(&caller, &mut found["devices"], "id");
        answer::page("devices", found["devices"].take(), &found["revision"], &query, &DEVICE_SORT)
    })
    .await
}

async fn read(State(app): State<App>, At { id, part }: At, params: Params, caller: Caller) -> Answer {
    match part {
        Part::Device => off_runtime(move || answer::revised(app.reader()?.get_device(&id)?)).await,
        Part::Tags => off_runtime(move || tags::page(app.reader()?, &id, &params)).await,
        Part::Tag(name) => off_runtime(move || answer::revised(app.reader()?.get_tag(&id, &name)?)).await,
        Part::Groups => groups::page(app, id, params).await,
        Part::Group(path) => groups::read(app, id, path).await,
        Part::Status => running::status(&app, &id),
        Part::Values => running::values(&app, &id, &params),
        Part::Plan => running::plan(&app, &id),
        Part::DynamicTags => running::dynamic_tags(&app, &id),
        Part::Identity => probe::identity(app, &caller, id, params.flag("refresh")).await,
        Part::Browse => probe::browse(app, &caller, &id, &params, &[], None).await,
        Part::Generate | Part::ReadOnce | Part::FieldCheck | Part::Writes | Part::WriteGrant(_) => Err(part.refuses()),
    }
}

async fn act(
    State(app): State<App>,
    At { id, part }: At,
    params: Params,
    caller: Caller,
    edit: Edit,
    headers: HeaderMap,
    body: Bytes,
) -> Answer {
    part.is_for(&caller, &id)?;
    match part {
        Part::Tags => tags::create(edit, id, &body).await,
        Part::Generate => tags::generate(edit, id, &params, &body).await,
        // nothing else is done with a POST to a tag, so one that is called `validate` loses nothing
        Part::Tag(name) if name == "validate" => tags::validate(app, id, &body).await,
        Part::Groups => groups::create(edit, id, &body).await,
        Part::ReadOnce => running::read_once(&app, &id).await,
        Part::Browse => probe::browse(app, &caller, &id, &params, &body, Some(&headers)).await,
        Part::FieldCheck => probe::field_check(&app, &caller, &id, &body).await,
        _ => Err(part.refuses()),
    }
}

/// `PUT` replaces, `PATCH` changes some fields, `DELETE` removes.
async fn change(
    At { id, part }: At,
    method: Method,
    params: Params,
    caller: Caller,
    edit: Edit,
    body: Bytes,
) -> Answer {
    part.is_for(&caller, &id)?;
    match part {
        Part::Device => change_device(edit, &method, id, &params, &caller, &body).await,
        Part::Tag(name) => tags::change_one(edit, &method, id, name, &body).await,
        Part::Tags if method != Method::PUT => tags::change_many(edit, &method, id, &body).await,
        Part::Group(path) if method != Method::PUT => groups::change(edit, &method, id, path, &params, &body).await,
        Part::Writes if method != Method::PATCH => {
            let block = block_of(&method, &body)?;
            edit.make(move |writer, audit, actor, if_match| {
                writer.set_device_writes(audit, actor, &id, block.as_ref(), if_match)
            })
            .await
        }
        Part::WriteGrant(tag) if method != Method::PATCH => {
            let block = block_of(&method, &body)?;
            edit.make(move |writer, audit, actor, if_match| {
                writer.set_tag_grant(audit, actor, &id, &tag, block.as_ref(), if_match)
            })
            .await
        }
        _ => Err(part.refuses()),
    }
}

/// What a `PUT` puts in place; nothing for a `DELETE`.
fn block_of(method: &Method, body: &[u8]) -> Result<Option<Value>, Problem> {
    if *method == Method::DELETE {
        return Ok(None);
    }
    JsonBody::parse(body).map(Some)
}

async fn change_device(
    edit: Edit,
    method: &Method,
    id: String,
    params: &Params,
    caller: &Caller,
    body: &[u8],
) -> Answer {
    if *method == Method::DELETE {
        return edit
            .make(move |writer, audit, actor, if_match| writer.delete_device(audit, actor, &id, if_match))
            .await;
    }
    let (body, some_fields) = (JsonBody::parse(body)?, *method == Method::PATCH);
    if let Some(channel) = body.get("channel").and_then(Value::as_str) {
        if !caller.sees(channel) {
            return Err(Problem::invalid(&["body", "channel"], format!("unknown channel {}", quoted(channel))));
        }
        caller.must_have_at(Permission::EditProject, channel)?;
    }
    edit.rename(params.flag("dry_run"), move |writer, how, audit, actor, if_match| {
        writer.update_device_as(how, audit, actor, &id, &body, some_fields, if_match)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_third_part_of_a_path_says_what_it_is_about() {
        let of = |id: &str, part| Some(At { id: id.into(), part });
        for (path, at) in [
            ("Line 1/PLC", of("Line 1/PLC", Part::Device)),
            ("Line 1/PLC/status", of("Line 1/PLC", Part::Status)),
            ("Line 1/PLC/tags", of("Line 1/PLC", Part::Tags)),
            ("Line 1/PLC/tags/status", of("Line 1/PLC", Part::Tag("status".into()))),
            ("Line 1/PLC/tags/a/tags/b", of("Line 1/PLC", Part::Tag("a/tags/b".into()))),
            ("Line 1/PLC/groups/values", of("Line 1/PLC", Part::Group("values".into()))),
            ("Line 1/PLC/writes", of("Line 1/PLC", Part::Writes)),
            ("Line 1/PLC/write-grants/a/b", of("Line 1/PLC", Part::WriteGrant("a/b".into()))),
            ("Line 1/PLC/write-grants/", None),
            ("Line 1/tags", of("Line 1/tags", Part::Device)),
            ("Line 1/status/status", of("Line 1/status", Part::Status)),
            ("Line 1", None),
            ("Line 1/PLC/stats", None),
            ("Line 1/PLC/tags/", None),
            ("Line 1/PLC/status/x", None),
        ] {
            assert_eq!(At::new(path), at, "{path}");
        }
    }
}
