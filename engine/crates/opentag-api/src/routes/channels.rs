//! `/api/v1/channels`: the channels of the project, the devices of one, and the search for more ([`discover`]).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;

use opentag_core::config::reader::CHANNEL_SORT;
use opentag_core::config::Permission;

use crate::answer::{self, quoted, Answer, Problem};
use crate::extract::{Caller, Edit, JsonBody};
use crate::params::Params;
use crate::state::App;
use crate::work::off_runtime;

use super::devices::keep_seen;

mod discover;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/channels", get(list).post(create))
        .route("/api/v1/channels/{channel}", get(one).patch(change).delete(remove))
        .route("/api/v1/channels/{channel}/devices", get(devices).post(create_device))
        .route(
            "/api/v1/channels/{channel}/discover",
            get(discover::state).post(discover::start).delete(discover::cancel),
        )
}

/// 404 for a channel that is not there, or not for the caller.
fn must_see(caller: &Caller, name: &str) -> Result<(), Problem> {
    let unknown = || Problem::new(StatusCode::NOT_FOUND, format!("unknown channel {}", quoted(name)));
    caller.sees(name).then_some(()).ok_or_else(unknown)
}

async fn list(State(app): State<App>, caller: Caller, params: Params) -> Answer {
    off_runtime(move || {
        let reader = app.reader()?;
        let query = params.collection()?;
        let mut found = reader.list_channels()?;
        keep_seen(&caller, &mut found["channels"], "name");
        answer::page("channels", found["channels"].take(), &found["revision"], &query, &CHANNEL_SORT)
    })
    .await
}

async fn one(State(app): State<App>, Path(name): Path<String>, caller: Caller) -> Answer {
    must_see(&caller, &name)?;
    off_runtime(move || answer::revised(app.reader()?.get_channel(&name)?)).await
}

async fn create(edit: Edit, JsonBody(body): JsonBody) -> Answer {
    edit.create(move |writer, audit, actor, if_match| writer.create_channel(audit, actor, &body, if_match)).await
}

async fn change(
    Path(name): Path<String>,
    caller: Caller,
    params: Params,
    edit: Edit,
    JsonBody(body): JsonBody,
) -> Answer {
    must_see(&caller, &name)?;
    caller.must_have_at(Permission::EditProject, &name)?;
    if body.get("name").is_some_and(|new| new != name.as_str()) {
        // as a new channel does: the name of a station is what access is given by
        caller.must_have(Permission::EditProject)?;
    }
    edit.rename(params.flag("dry_run"), move |writer, how, audit, actor, if_match| {
        writer.update_channel_as(how, audit, actor, &name, &body, if_match)
    })
    .await
}

async fn remove(Path(name): Path<String>, edit: Edit) -> Answer {
    edit.make(move |writer, audit, actor, if_match| writer.delete_channel(audit, actor, &name, if_match)).await
}

async fn devices(State(app): State<App>, Path(name): Path<String>, caller: Caller) -> Answer {
    must_see(&caller, &name)?;
    off_runtime(move || {
        let reader = app.reader()?;
        reader.get_channel(&name)?;
        answer::revised(reader.list_devices(Some(&name))?)
    })
    .await
}

async fn create_device(Path(channel): Path<String>, caller: Caller, edit: Edit, JsonBody(body): JsonBody) -> Answer {
    must_see(&caller, &channel)?;
    caller.must_have_at(Permission::EditProject, &channel)?;
    edit.create(move |writer, audit, actor, if_match| writer.create_device(audit, actor, &channel, &body, if_match))
        .await
}
