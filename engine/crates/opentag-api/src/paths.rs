//! What the guard has to know of a path before a handler sees the request: who may ask, and what it is about. A new
//! route that is not a read for every role is looked at here; the test below reads the contract and names one that
//! nobody has thought about.

use axum::http::Method;

/// Answered to everybody, whatever they send to say who they are: health and metrics, what the login page needs, the web UI. The first
/// login and the login take a small body; the others take none.
const OPEN: [&str; 10] = [
    "/health",
    "/health/ready",
    "/health/live",
    "/metrics",
    "/api/v1/auth-info",
    "/api/v1/about",
    "/api/v1/setup",
    "/api/v1/login",
    "/",
    "/ui",
];
const OPEN_BELOW: &str = "/ui/";

/// A method that changes nothing: every role may use it.
pub(crate) fn is_read(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

pub(crate) fn is_open(path: &str) -> bool {
    OPEN.contains(&path) || path.starts_with(OPEN_BELOW)
}

/// The routes that take the export of a whole plant as their body.
pub(crate) fn is_import(method: &Method, path: &str) -> bool {
    *method == Method::POST && is_at_or_below(path, "/api/v1/project/import")
}

/// What everybody who is signed in may do, whatever the role, and also before they have chosen a password of their own: ask who they are,
/// choose the password, and sign out.
pub(crate) fn is_for_everybody(method: &Method, path: &str) -> bool {
    match path {
        "/api/v1/whoami" => is_read(method),
        "/api/v1/account/password" => *method == Method::PUT,
        "/api/v1/logout" => *method == Method::POST,
        _ => false,
    }
}

/// A read that is not for every role: who has an account, and what a search for devices found in the network of the plant.
pub(crate) fn is_for_admins_to_read(path: &str) -> bool {
    is_at_or_below(path, "/api/v1/users") || is_discovery(path)
}

/// The search for devices of one channel (D-755). It asks the network from this node and changes nothing in the project.
fn is_discovery(path: &str) -> bool {
    let rest = path.strip_prefix("/api/v1/channels/");
    rest.and_then(|rest| rest.split_once('/')).is_some_and(|(_, rest)| rest == "discover")
}

/// What an `operator` may do besides reading: acknowledge an alarm, and ask for the write of a value (where the pipeline
/// decides, RFC 0002). Everything else that is not a read takes an admin.
pub(crate) fn is_for_operators(method: &Method, path: &str) -> bool {
    let writes = cfg!(feature = "writes") && is_at_or_below(path, "/api/v1/writes");
    writes || acknowledges(method, path)
}

fn acknowledges(method: &Method, path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/v1/alarms/").filter(|_| *method == Method::POST) else { return false };
    match rest.split('/').collect::<Vec<_>>().as_slice() {
        ["ack-all"] => true,
        [key, "ack"] => !key.is_empty() && *key != "definitions",
        _ => false,
    }
}

/// Does this request change the project (`project.json`, which a standby copies from the active node)? What acts on this
/// node only is no edit: an outbox, a paused stream, a test message, a preview, a browse, a search for devices, the total of a
/// totalizer.
pub(crate) fn is_project_edit(method: &Method, path: &str) -> bool {
    if is_read(method) {
        return false;
    }
    let below = |collection: &str| is_at_or_below(path, collection);
    // what follows the collection: an action comes after the id, so a stream may be called `pause`
    let after = |collection: &str| path[collection.len()..].split('/').skip(1).collect::<Vec<_>>();
    if below("/api/v1/derived") {
        let after = after("/api/v1/derived");
        return !(*method == Method::POST && matches!(after[..], ["_preview"] | [_, "reset-total"]));
    }
    if below("/api/v1/streams") {
        return match after("/api/v1/streams")[..] {
            ["_preview"] | [_, "pause" | "resume" | "test-publish"] => *method != Method::POST,
            [_, "dead"] => *method != Method::DELETE,
            _ => true,
        };
    }
    if below("/api/v1/devices") {
        // the id has a `/` in it, written as such or not, and no device has one of these names with a POST
        let ends = |with: &[&str]| with.iter().any(|end| path.ends_with(end));
        return *method != Method::POST || !ends(&["/test", "/browse", "/field-check", "/read-once"]);
    }
    (below("/api/v1/channels") && !is_discovery(path))
        || below("/api/v1/project/import")
        || below("/api/v1/alarms/definitions")
        || below("/api/v1/logger/groups")
}

fn is_at_or_below(path: &str, collection: &str) -> bool {
    path.strip_prefix(collection).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_open_paths_are_a_short_list() {
        for open in ["/health", "/health/live", "/health/ready", "/api/v1/about", "/ui/app.js"] {
            assert!(is_open(open), "{open}");
        }
        assert!(!is_open("/uix") && !is_open("/channels") && !is_open("/api/v1/support"));
        assert!(!is_open("/api/v1/login/x") && !is_open("/api/v1/logout") && !is_open("/api/v1/whoami"));
    }

    #[test]
    fn an_account_without_a_password_of_its_own_has_three_routes() {
        for (method, path) in [
            (Method::GET, "/api/v1/whoami"),
            (Method::PUT, "/api/v1/account/password"),
            (Method::POST, "/api/v1/logout"),
        ] {
            assert!(is_for_everybody(&method, path), "{method} {path}");
        }
        for (method, path) in [
            (Method::POST, "/api/v1/whoami"),
            (Method::GET, "/api/v1/status"),
            (Method::PUT, "/api/v1/account/password/x"),
            (Method::PATCH, "/api/v1/users/anna"),
        ] {
            assert!(!is_for_everybody(&method, path), "{method} {path}");
        }
    }

    #[test]
    fn the_accounts_are_for_an_admin_to_read() {
        assert!(is_for_admins_to_read("/api/v1/users") && is_for_admins_to_read("/api/v1/users/anna"));
        assert!(!is_for_admins_to_read("/api/v1/usersx") && !is_for_admins_to_read("/api/v1/audit"));
    }

    #[test]
    fn a_search_for_devices_is_for_an_admin_to_read_and_no_edit_of_its_channel() {
        // the router takes an empty name for a name too
        for path in
            ["/api/v1/channels/Line%201/discover", "/api/v1/channels/discover/discover", "/api/v1/channels//discover"]
        {
            assert!(is_for_admins_to_read(path), "{path}");
            assert!(!is_project_edit(&Method::POST, path) && !is_project_edit(&Method::DELETE, path), "{path}");
        }
        for path in [
            "/api/v1/channels/discover",
            "/api/v1/channels/discover/devices",
            "/api/v1/channels/Line%201/discover/x",
            "/api/v1/channels/Line%201/discoverx",
            "/api/v1/devices/Line%201/discover",
        ] {
            assert!(!is_for_admins_to_read(path) && is_project_edit(&Method::DELETE, path), "{path}");
        }
    }

    #[test]
    fn only_the_two_acknowledgements_of_the_alarms_are_open_to_an_operator() {
        for path in ["/api/v1/alarms/ack-all", "/api/v1/alarms/level:hi/ack"] {
            assert!(is_for_operators(&Method::POST, path), "{path}");
            assert!(!is_for_operators(&Method::DELETE, path), "{path}");
        }
        for path in [
            "/api/v1/alarms",
            "/api/v1/alarms/definitions",
            "/api/v1/alarms/definitions/ack",
            "/api/v1/alarms/definitions/x/ack",
            "/api/v1/alarms//ack",
            "/api/v1/streams/x/ack",
            "/api/v1/reload",
        ] {
            assert!(!is_for_operators(&Method::POST, path), "{path}");
        }
    }

    #[test]
    fn an_action_is_no_name_and_a_name_no_action() {
        for (method, path) in [
            (Method::DELETE, "/api/v1/streams/pause"),
            (Method::DELETE, "/api/v1/streams/dead"),
            (Method::PUT, "/api/v1/streams/test-publish"),
            (Method::PATCH, "/api/v1/derived/reset-total"),
            (Method::DELETE, "/api/v1/derived/_preview"),
        ] {
            assert!(is_project_edit(&method, path), "{method} {path} changes what has this name");
        }
        for (method, path) in [
            (Method::POST, "/api/v1/streams/pause/pause"),
            (Method::DELETE, "/api/v1/streams/pause/dead"),
            (Method::POST, "/api/v1/derived/reset-total/reset-total"),
        ] {
            assert!(!is_project_edit(&method, path), "{method} {path} acts on this node");
        }
    }

    /// What the contract has besides reads and changes of the project: it acts on this node only, so a standby does it too.
    /// An operation that is in neither list would be taken by a standby and lost at the next copy of the project.
    const ON_THIS_NODE: [&str; 47] = [
        "delete /api/v1/channels/{channel}/discover",
        "delete /api/v1/connections/{name}",
        "delete /api/v1/opcua-server/certificates/{thumbprint}",
        "delete /api/v1/streams/{id}/dead",
        "delete /api/v1/users/{name}",
        "patch /api/v1/users/{name}",
        "post /api/v1/alarms/ack-all",
        "post /api/v1/alarms/{key}/ack",
        "post /api/v1/channels/{channel}/discover",
        "post /api/v1/connections",
        "post /api/v1/connections/_test",
        "post /api/v1/derived/_preview",
        "post /api/v1/derived/{derived_id}/reset-total",
        "post /api/v1/devices/browse",
        "post /api/v1/devices/test",
        "post /api/v1/devices/{device_id}/browse",
        "post /api/v1/devices/{device_id}/field-check",
        "post /api/v1/devices/{device_id}/read-once",
        "post /api/v1/login",
        "post /api/v1/logout",
        "post /api/v1/north/{agent}/outbox/pause",
        "post /api/v1/north/{agent}/outbox/purge",
        "post /api/v1/north/{agent}/outbox/resume",
        "post /api/v1/opcua-server/certificates/{thumbprint}/reject",
        "post /api/v1/opcua-server/certificates/{thumbprint}/trust",
        "post /api/v1/redundancy/switchover",
        "post /api/v1/reload",
        "post /api/v1/setup",
        "post /api/v1/streams/_preview",
        "post /api/v1/streams/{id}/pause",
        "post /api/v1/streams/{id}/resume",
        "post /api/v1/streams/{id}/test-publish",
        "post /api/v1/users",
        "post /api/v1/writes/batch",
        "post /api/v1/writes/batch/{id}/confirm",
        "post /api/v1/writes/maintenance",
        "post /api/v1/writes/maintenance/close",
        "post /api/v1/writes/off",
        "post /api/v1/writes/request",
        "post /api/v1/writes/{id}/approve",
        "post /api/v1/writes/{id}/cancel",
        "post /api/v1/writes/{id}/confirm",
        "post /devices/{device_id}/read-once",
        "post /reload",
        "put /api/v1/account/password",
        // `node.yaml` is each node's own, and so are the accounts
        "put /api/v1/connections/{name}",
        "put /api/v1/opcua-server/limits",
    ];

    #[test]
    fn every_operation_of_the_contract_changes_the_project_or_acts_on_this_node() {
        let contract = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../api/openapi.json");
        let contract: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(contract).unwrap()).unwrap();
        let mut on_this_node = Vec::new();
        for (path, operations) in contract["paths"].as_object().unwrap() {
            for method in ["post", "put", "patch", "delete"].iter().filter(|m| operations.get(**m).is_some()) {
                // the id of a device has a `/` in it
                let asked = path.replace("{device_id}", "Line%201/PLC");
                if !is_project_edit(&method.to_uppercase().parse().unwrap(), &asked) {
                    on_this_node.push(format!("{method} {path}"));
                }
            }
        }
        on_this_node.sort();
        assert_eq!(on_this_node, ON_THIS_NODE);
    }
}
