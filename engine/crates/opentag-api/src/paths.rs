//! What the guard has to know of a path before a handler sees the request: who may ask, and what it is about. A new
//! route that is not a read for every role is looked at here; the test below reads the contract and names one that
//! nobody has thought about.

use axum::http::Method;
use opentag_core::config::{Permission, Permissions, Role};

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

/// The search for devices of one channel (D-755). It asks the network from this node and changes nothing in the project.
fn is_discovery(path: &str) -> bool {
    let rest = path.strip_prefix("/api/v1/channels/");
    rest.and_then(|rest| rest.split_once('/')).is_some_and(|(_, rest)| rest == "discover")
}

/// What a request takes: any one of these permissions lets it through to its handler. A route that nobody has thought about here
/// takes all that an admin has; the test below goes through the contract and says what each of its operations takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Needs {
    AnyOf(Permissions),
    AllOfAnAdmin,
}

impl Needs {
    pub fn are_met_by(self, role: Role) -> bool {
        match self {
            Self::AnyOf(some) => role.may().has_any(some),
            Self::AllOfAnAdmin => role.is_admin(),
        }
    }

    /// For the text of a refusal.
    pub fn text(self) -> String {
        match self {
            Self::AnyOf(some) => match some.names()[..] {
                [one] => format!("the permission {one}"),
                ref several => format!("one of the permissions {}", several.join(", ")),
            },
            Self::AllOfAnAdmin => "the role admin".into(),
        }
    }
}

const fn one(permission: Permission) -> Needs {
    Needs::AnyOf(Permissions::of(&[permission]))
}

pub(crate) fn needs(method: &Method, path: &str) -> Needs {
    use Permission::*;
    let below = |collection: &str| is_at_or_below(path, collection);
    let is_read = is_read(method);
    // first what is not for everybody to read
    if below("/api/v1/users") {
        return one(ManageUsers);
    }
    if below("/api/v1/roles") {
        // whoever makes a grant chooses from them
        return if is_read { Needs::AnyOf(Permissions::of(&[ManageUsers, GrantWrites])) } else { one(ManageUsers) };
    }
    if is_discovery(path) {
        return one(ProbeDevices);
    }
    // the protocol trace says what every client of the node asks (D-783)
    if below("/api/v1/diagnostics") {
        return one(NodeSettings);
    }
    if below("/api/v1/node") {
        return one(NodeSettings);
    }
    if below("/api/v1/config") {
        // the versions of the configuration; the handler looks at what they have of the node, and at what going back to one changes
        return Needs::AnyOf(Permissions::of(&[EditProject, NodeSettings]));
    }
    if below("/api/v1/writes") && path != "/api/v1/writes/status" && is_read {
        return Needs::AnyOf(Permissions::of(&[WritePlc, ApproveWrites, Maintain]));
    }
    if is_read {
        return one(Read);
    }
    if below("/api/v1/writes") {
        return match path["/api/v1/writes".len()..].split('/').skip(1).collect::<Vec<_>>()[..] {
            // whoever sees that something is wrong stops it
            ["on"] => one(SwitchWrites),
            ["off"] => Needs::AnyOf(Permissions::of(&[
                WritePlc,
                ApproveWrites,
                Maintain,
                GrantWrites,
                OperateNode,
                NodeSettings,
                SwitchWrites,
            ])),
            ["maintenance", ..] => one(Maintain),
            [_, "approve"] => one(ApproveWrites),
            [_, "cancel"] => Needs::AnyOf(Permissions::of(&[WritePlc, Maintain])),
            _ => one(WritePlc),
        };
    }
    if acknowledges(method, path) {
        return one(AcknowledgeAlarms);
    }
    if below("/api/v1/devices") || below("/devices") {
        // the handler knows which of them it takes: it has the path as the router reads it
        return match path {
            "/api/v1/devices/test" | "/api/v1/devices/browse" => one(ProbeDevices),
            _ if below("/devices") => one(ProbeDevices),
            _ => Needs::AnyOf(Permissions::of(&[EditProject, ProbeDevices, GrantWrites])),
        };
    }
    if is_project_edit(method, path) || (*method == Method::POST && path.ends_with("/_preview")) {
        return one(EditProject);
    }
    if below("/api/v1/connections") || below("/api/v1/opcua-server") {
        return one(NodeSettings);
    }
    let operates =
        ["/api/v1/reload", "/reload", "/api/v1/redundancy", "/api/v1/north", "/api/v1/streams", "/api/v1/derived"];
    if operates.into_iter().any(below) {
        return one(OperateNode);
    }
    Needs::AllOfAnAdmin
}

/// What a request takes of whoever has access to some stations only: one of these permissions at one of their stations. `None`: it is
/// about the whole node, and not for them. This is the list of the routes whose handlers look at the station and answer with nothing
/// of another one, so a route that nobody has thought about is refused.
pub(crate) fn needs_at_a_station(method: &Method, path: &str) -> Option<Permissions> {
    use Permission::*;
    const WRITERS: Permissions = Permissions::of(&[WritePlc, ApproveWrites]);
    let of = |permission| Some(Permissions::of(&[permission]));
    let parts: Vec<&str> = path.strip_prefix("/api/v1/")?.split('/').collect();
    if is_read(method) {
        return match parts[..] {
            ["status" | "events" | "ws" | "channels" | "devices" | "drivers" | "browse" | "alarms" | "history"]
            | ["drivers", _]
            | ["drivers", _, "address-help"]
            | ["channels", _]
            | ["channels", _, "devices"]
            | ["alarms", "history"]
            | ["history", "tags"]
            | ["project", "status" | "pending" | "schema"]
            | ["writes", "status"]
            // the handler answers only to who has the job's permission at its device (D-784)
            | ["jobs", _]
            | ["devices", ..] => of(Read),
            ["writes"] | ["writes", _] => Some(WRITERS),
            _ => None,
        };
    }
    match (method, &parts[..]) {
        (_, ["devices", "test" | "browse"]) => of(ProbeDevices),
        (_, ["devices", _, ..]) => Some(Permissions::of(&[EditProject, ProbeDevices])),
        (&Method::PATCH, ["channels", _]) | (&Method::POST, ["channels", _, "devices"]) => of(EditProject),
        // what somebody has changed is in force after it, and so is what others have
        (&Method::POST, ["reload"]) => of(EditProject),
        (&Method::POST, ["alarms", "ack-all"]) => of(AcknowledgeAlarms),
        (&Method::POST, ["alarms", _, "ack"]) if acknowledges(method, path) => of(AcknowledgeAlarms),
        // whoever sees that something is wrong stops it, for the whole node
        (&Method::POST, ["writes", "off"]) => Some(WRITERS),
        (&Method::POST, ["writes", "request" | "batch"]) => of(WritePlc),
        (&Method::POST, ["writes", "batch", _, "confirm"]) => of(WritePlc),
        (&Method::POST, ["writes", id, "confirm" | "cancel"]) if !["maintenance", "batch"].contains(id) => of(WritePlc),
        (&Method::POST, ["writes", id, "approve"]) if !["maintenance", "batch"].contains(id) => of(ApproveWrites),
        _ => None,
    }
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
/// node only is no edit: an outbox, a paused stream, a test message, a preview, a browse, a draft of a tag that is looked at,
/// a search for devices, the total of a totalizer.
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
        return *method != Method::POST || !ends(&["/test", "/browse", "/field-check", "/read-once", "/tags/validate"]);
    }
    (below("/api/v1/channels") && !is_discovery(path))
        || below("/api/v1/project/import")
        || below("/api/v1/config")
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

    /// What an operation needs, as the contract writes its path.
    fn needed(operation: &str) -> Needs {
        let (method, path) = operation.split_once(' ').unwrap();
        needs(&method.to_uppercase().parse().unwrap(), path)
    }

    #[test]
    fn a_search_for_devices_is_no_edit_of_its_channel() {
        // the router takes an empty name for a name too
        for path in
            ["/api/v1/channels/Line%201/discover", "/api/v1/channels/discover/discover", "/api/v1/channels//discover"]
        {
            for method in [Method::GET, Method::POST, Method::DELETE] {
                assert_eq!(needs(&method, path), one(Permission::ProbeDevices), "{path}");
                assert!(!is_project_edit(&method, path), "{path}");
            }
        }
        for path in [
            "/api/v1/channels/discover",
            "/api/v1/channels/discover/devices",
            "/api/v1/channels/Line%201/discover/x",
            "/api/v1/channels/Line%201/discoverx",
        ] {
            assert_eq!(needs(&Method::GET, path), one(Permission::Read), "{path}");
            assert_eq!(needs(&Method::DELETE, path), one(Permission::EditProject), "{path}");
        }
    }

    #[test]
    fn a_name_is_no_action() {
        for (operation, permission) in [
            ("post /api/v1/alarms/level:hi/ack", Permission::AcknowledgeAlarms),
            ("post /api/v1/alarms/definitions", Permission::EditProject),
            ("delete /api/v1/streams/pause", Permission::EditProject),
            ("put /api/v1/connections/_test", Permission::NodeSettings),
            ("get /api/v1/usersx", Permission::Read),
        ] {
            assert_eq!(needed(operation), one(permission), "{operation}");
        }
        for odd in
            ["post /api/v1/alarms//ack", "delete /api/v1/alarms/x/ack", "post /api/v1/new-thing", "post /api/v1/usersx"]
        {
            assert_eq!(needed(odd), Needs::AllOfAnAdmin, "{odd}");
        }
    }

    /// `x-permission` of an operation in the contract is what it takes, any one of them. That the handlers agree is for
    /// `tests/api/roles.rs`, which asks all of them.
    #[test]
    fn the_guard_takes_what_the_contract_says() {
        let contract = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../api/openapi.json");
        let contract: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(contract).unwrap()).unwrap();
        for (path, operations) in contract["paths"].as_object().unwrap() {
            for (method, operation) in operations.as_object().unwrap().iter().filter(|(key, _)| *key != "parameters") {
                let http: Method = method.to_uppercase().parse().unwrap();
                let Some(said) = operation["x-permission"].as_array() else {
                    assert!(is_open(path) || is_for_everybody(&http, path), "{method} {path} says nothing");
                    continue;
                };
                let said = Permissions::named(said.iter().map(|name| name.as_str().unwrap())).unwrap();
                let Needs::AnyOf(taken) = needs(&http, path) else {
                    panic!("{method} {path}: nobody has thought about it")
                };
                // of one device the handler takes only one of what the guard lets through, and of its reads the ones that ask it
                let is_of_a_device = path.starts_with("/api/v1/devices/{device_id}");
                let is_of_an_import = path == "/api/v1/project/import/{import_id}";
                if (is_of_a_device && taken.has_all(said)) || (is_read(&http) && (is_of_a_device || is_of_an_import)) {
                    continue;
                }
                assert_eq!(taken, said, "{method} {path}");
            }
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
    const ON_THIS_NODE: [&str; 56] = [
        "delete /api/v1/channels/{channel}/discover",
        "delete /api/v1/connections/{name}",
        "delete /api/v1/diagnostics/north/{server}/trace",
        "delete /api/v1/opcua-server/certificates/{thumbprint}",
        "delete /api/v1/roles/{name}",
        "delete /api/v1/streams/{id}/dead",
        "delete /api/v1/users/{name}",
        "patch /api/v1/node/settings",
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
        "post /api/v1/devices/{device_id}/tags/validate",
        "post /api/v1/diagnostics/north/{server}/trace",
        "post /api/v1/login",
        "post /api/v1/logout",
        "post /api/v1/north/{agent}/outbox/pause",
        "post /api/v1/north/{agent}/outbox/purge",
        "post /api/v1/north/{agent}/outbox/resume",
        "post /api/v1/opcua-server/certificates/{thumbprint}/reject",
        "post /api/v1/opcua-server/certificates/{thumbprint}/trust",
        "post /api/v1/redundancy/switchover",
        "post /api/v1/reload",
        "post /api/v1/roles",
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
        "post /api/v1/writes/on",
        "post /api/v1/writes/request",
        "post /api/v1/writes/{id}/approve",
        "post /api/v1/writes/{id}/cancel",
        "post /api/v1/writes/{id}/confirm",
        "post /devices/{device_id}/read-once",
        "post /reload",
        "put /api/v1/account/password",
        "put /api/v1/connections/{name}",
        "put /api/v1/node/settings",
        "put /api/v1/opcua-server/limits",
        "put /api/v1/roles/{name}",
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
