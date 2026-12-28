//! The HTTP API of the engine: `/api/v1`, a few routes older than it, and the web UI. The contract is `api/openapi.json`;
//! `tests/api/openapi_drift.rs` holds the two together.
//!
//! A request passes [`guard`], which finds out who asks ([`auth`]) and reads the body, and reaches its handler in [`routes`]. The
//! handler takes what it needs from the request with the extractors of [`extract`] and [`params`] and answers with
//! [`answer`]. It asks the running engine through [`EngineView`], the project through the reader and the writer of
//! [`state`], and does not wait for a PLC, except where that is what it is for (`read-once`, a browse, a field check).
//!
//! The engine implements [`EngineView`], opens the accounts for an [`Auth`], and serves the [`router`].

mod answer;
mod auth;
mod extract;
mod fields;
mod guard;
mod jobs;
mod live;
mod params;
mod paths;
mod refusals;
mod routes;
mod serve;
mod state;
mod ui;
mod view;
mod work;

pub use auth::{Auth, Clock, Reach, DESKTOP};
pub use live::LiveCfg;
pub use refusals::{Refusal, RefusalLog};
pub use serve::{bind_api, serve};
pub use state::{router, ApiOptions};
pub use view::*;
