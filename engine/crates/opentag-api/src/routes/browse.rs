//! `GET /api/v1/browse`: the channels, devices, groups and tags of the project, one level at a time (UI-08, D-775).

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;

use opentag_core::config::browse::{system_prefixes, BrowseQuery};

use crate::answer::{self, quoted, Answer, Problem};
use crate::extract::Caller;
use crate::params::Params;
use crate::state::App;
use crate::work::off_runtime;

pub(crate) fn routes() -> Router<App> {
    Router::new().route("/api/v1/browse", get(browse))
}

/// `?path=&include_system=&q=&all=&limit=&offset=`: what is directly at the path, or with `q` or `all` the tags below it.
async fn browse(State(app): State<App>, caller: Caller, params: Params) -> Answer {
    let page = params.collection()?;
    let query = BrowseQuery {
        path: params.get("path").unwrap_or_default().to_string(),
        q: page.q,
        all: params.flag("all"),
        only: caller.sees_only(),
        limit: page.limit,
        offset: page.offset,
    };
    let with_system = params.flag("include_system");
    off_runtime(move || {
        let project = app.reader()?.browse()?;
        let mut system = Vec::new();
        if with_system {
            for prefix in system_prefixes(&query) {
                system.extend(app.view.system_tag_names(&prefix));
            }
        }
        let nothing = || Problem::new(StatusCode::NOT_FOUND, format!("nothing is at {}", quoted(&query.path)));
        answer::revised(project.page(&query, &system).ok_or_else(nothing)?)
    })
    .await
}
