//! The routes of the API: a file for each thing it is about, with its paths in `routes()` and its handlers below. To add
//! a route, write it there and in the contract (`api/openapi.json`); a new file gets its line in [`all`].
//!
//! A path is written out where it is routed, once: `tests/api/openapi_drift.rs` reads the sources for them. Who may use
//! a route is decided before its handler runs, by the method and the path ([`paths`](crate::paths)): it says
//! which permission a request takes.

use axum::http::StatusCode;
use axum::Router;

use crate::answer::Problem;
use crate::state::{App, AppState};
use crate::ui;

mod alarms;
mod audit;
mod browse;
mod channels;
mod config;
mod connections;
mod derived;
pub(crate) mod devices;
mod diagnostics;
mod drivers;
mod health;
mod history;
mod import;
mod jobs;
mod legacy;
mod lists;
pub(crate) mod live;
mod logger;
pub(crate) mod login;
mod node;
mod north;
mod opcua;
mod outboxes;
mod project;
mod roles;
pub(crate) mod setup;
mod streams;
mod users;
#[cfg(feature = "writes")]
mod writes;

pub(crate) fn all(app: &AppState) -> Router<App> {
    let routes = Router::new()
        .merge(health::routes())
        .merge(legacy::routes())
        .merge(ui::routes())
        .merge(setup::routes())
        .merge(login::routes())
        .merge(users::routes())
        .merge(roles::routes())
        .merge(node::routes())
        .merge(live::routes())
        .merge(drivers::routes())
        .merge(browse::routes())
        .merge(project::routes())
        .merge(import::routes())
        .merge(audit::routes())
        .merge(channels::routes())
        .merge(devices::routes())
        .merge(derived::routes())
        .merge(diagnostics::routes())
        .merge(streams::routes())
        .merge(connections::routes())
        .merge(config::routes())
        .merge(alarms::routes())
        .merge(logger::routes())
        .merge(history::routes())
        .merge(jobs::routes())
        .merge(outboxes::routes())
        .merge(north::routes())
        .merge(opcua::routes());
    // on a node without a write pipeline these do not exist
    #[cfg(feature = "writes")]
    let routes = routes.merge(app.writes.clone().map_or_else(Router::new, writes::routes));
    #[cfg(not(feature = "writes"))]
    let _ = app;
    routes.fallback(not_found)
}

async fn not_found() -> Problem {
    Problem::new(StatusCode::NOT_FOUND, "Not Found")
}
