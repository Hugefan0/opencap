//! `/api/v1/audit`: who changed what, the newest first. What is about the accounts is for an admin (RFC 0005 section 5).

use axum::extract::State;
use axum::routing::get;
use axum::Router;
use serde_json::json;

use opentag_core::config::audit::AuditFilter;
use opentag_core::config::Permission;

use crate::answer::{self, Answer};
use crate::extract::Caller;
use crate::params::Params;
use crate::state::App;
use crate::work::blocking;

pub(crate) fn routes() -> Router<App> {
    Router::new().route("/api/v1/audit", get(list))
}

/// The entries that tell who has an account and when they sign in, and those that have settings of the node in them: what somebody
/// without the one permission, the other, or both does not see.
const OF_THE_ACCOUNTS: &[&str] = &["user.", "role.", "session."];
const OF_THE_NODE: &[&str] = &["node.settings", "config."];
const OF_BOTH: &[&str] = &["user.", "role.", "session.", "node.settings", "config."];

/// `?limit=&offset=&action=&who=&target=`.
async fn list(State(app): State<App>, caller: Caller, params: Params) -> Answer {
    let limit = params.int("limit", 1..=1000)?.unwrap_or(100);
    let offset = params.int("offset", 0..=usize::MAX)?.unwrap_or(0);
    let of = |name| params.text(name).map(str::to_string);
    let hidden = match (caller.role.has(Permission::ManageUsers), caller.role.has(Permission::NodeSettings)) {
        (true, true) => &[],
        (false, true) => OF_THE_ACCOUNTS,
        (true, false) => OF_THE_NODE,
        (false, false) => OF_BOTH,
    };
    let filter = AuditFilter { action: of("action"), who: of("who"), target: of("target"), hidden };
    let entries = blocking("the read of the audit log", move || app.audit.tail(limit, offset, &filter)).await?;
    answer::json(json!({"entries": entries, "limit": limit, "offset": offset}))
}
