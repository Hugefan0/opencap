//! `/api/v1/jobs/{id}`: how a long action went ([`crate::jobs`]).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;

use opentag_core::config::station_of;

use crate::answer::{self, Answer, Problem};
use crate::extract::Caller;
use crate::jobs::Asked;
use crate::state::App;
use crate::work::off_runtime;

pub(crate) fn routes() -> Router<App> {
    Router::new().route("/api/v1/jobs/{id}", get(read))
}

/// The permission of the action at the station of its device; of a device that is not saved, only whoever asked.
fn may_read(caller: &Caller, asked: &Asked) -> bool {
    let permission = asked.action.permission();
    match &asked.device {
        Some(device) => caller.role.has_at(permission, station_of(device)),
        None => caller.role.somewhere().has(permission) && caller.name == asked.name && caller.person == asked.person,
    }
}

/// 404 also for whoever may not read it, so that an answer says nothing of another station.
async fn read(State(app): State<App>, caller: Caller, Path(id): Path<String>) -> Answer {
    let found = app.jobs.get(&id).filter(|job| may_read(&caller, &job.asked));
    let found = found.ok_or_else(|| Problem::new(StatusCode::NOT_FOUND, "there is no such job (any more)"))?;
    // the result of a browse can be large
    off_runtime(move || answer::json(found.document())).await
}
