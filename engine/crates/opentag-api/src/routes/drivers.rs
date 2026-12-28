//! `/api/v1/drivers`: the drivers this engine can poll with.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use serde_json::{json, Value};

use crate::answer::{self, Answer, Problem};
use crate::state::App;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/drivers", get(list))
        .route("/api/v1/drivers/{name}", get(one))
        .route("/api/v1/drivers/{name}/address-help", get(address_help))
}

/// The name, the transport, the usual port and the abilities of each.
async fn list(State(app): State<App>) -> Answer {
    let short = |entry: &Value| {
        json!({"name": entry["name"], "transport": entry["transport"], "default_port": entry["default_port"],
               "supports_identity": entry["supports_identity"], "supports_browse": entry["supports_browse"],
               "supports_discovery": entry["supports_discovery"]})
    };
    let drivers: Vec<Value> = app.view.drivers().iter().map(short).collect();
    answer::json(json!({"drivers": drivers}))
}

/// The whole entry of the catalogue, with the JSON Schema of the driver's `params`.
async fn one(State(app): State<App>, Path(name): Path<String>) -> Answer {
    answer::json(entry_of(&app, &name)?)
}

/// How an address of the driver is written (UI-07, D-775): the forms with an example and the dtype to begin with, and the examples.
async fn address_help(State(app): State<App>, Path(name): Path<String>) -> Answer {
    let entry = entry_of(&app, &name)?;
    answer::json(json!({"driver": name, "forms": entry["address_help"], "examples": entry["address_examples"],
                        "dtypes": entry["dtypes"]}))
}

fn entry_of(app: &App, name: &str) -> Result<Value, Problem> {
    let entry = app.view.drivers().into_iter().find(|entry| entry["name"] == name);
    entry.ok_or_else(|| Problem::new(StatusCode::NOT_FOUND, format!("unknown driver {name:?}")))
}
