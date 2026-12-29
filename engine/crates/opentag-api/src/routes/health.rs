//! What a monitoring system asks, without signing in: `/health`, `/health/live`, `/health/ready`, `/metrics`.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;

use crate::answer::{self, Answer};
use crate::state::App;
use crate::work::{blocking, off_runtime};

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/health", get(health))
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .route("/metrics", get(metrics))
}

async fn health(State(app): State<App>) -> Answer {
    // it asks the outboxes how full they are, and one of them may be busy
    answer::json(blocking("the health", move || app.view.health()).await?)
}

/// 200 while the process answers requests.
async fn live() -> Answer {
    answer::json(json!({"status": "live"}))
}

/// 200 once the configuration is loaded, the north side has started and every enabled device has finished one cycle or
/// is demoted; until then 503 with the devices still waited for. It does not go back (D-075).
async fn ready(State(app): State<App>) -> Response {
    let state = app.view.readiness();
    let status = if state["ready"] == true { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    (status, Json(state)).into_response()
}

async fn metrics(State(app): State<App>) -> Response {
    let text = off_runtime(move || app.view.metrics()).await;
    answer::written("text/plain; version=0.0.4; charset=utf-8", text)
}
