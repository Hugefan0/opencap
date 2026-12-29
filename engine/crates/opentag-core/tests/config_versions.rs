//! The settings of the node and older versions of the configuration, changed through the API or on the command line (ADR-0024).

mod common;

use std::path::PathBuf;

use opentag_core::config::audit::{Actor, AuditLog};
use opentag_core::config::restore::Writes;
use opentag_core::config::settings_edit::{read_settings, NewSettings, Rights};
use opentag_core::config::store::{self, Documents};
use opentag_core::config::writes::{ConfigWriter, Outcome, WriteFailure};
use opentag_core::config::{config_revision, Permissions, Role};
use serde_json::{json, Value as Json};

const NODE: &str = "# of this node\ninstance: t\n\nmqtt:\n  host: broker.example  # the old one\n  username: opentag\n  password_env: OPENTAG_TEST_NO_SECRET\n\napi:\n  users_file: accounts.json\n";

struct Node {
    dir: PathBuf,
    writer: ConfigWriter,
    audit: AuditLog,
}

fn project(writable: bool, address: &str) -> Json {
    let mut tag = json!({"name": "SETPOINT", "address": address, "dtype": "int16"});
    if writable {
        tag["write"] = json!({"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 100});
    }
    json!({"version": 2, "channels": [{"name": "Plant", "devices": [{"id": "Plant/PLC1", "channel": "Plant", "name": "PLC1",
        "driver": "simulator", "host": "127.0.0.1", "port": 502, "tags": [tag]}]}]})
}

fn actor() -> Actor {
    Actor { who: "ada".into(), role: "admin".into(), via: "api".into() }
}

const ADMIN: Rights = Rights { may: Role::Admin.may(), is_local: false };

/// Somebody who may change the settings and the grants, and not turn PLC writes on.
fn without_the_switch() -> Rights {
    let may = Permissions::named(["project.edit", "writes.grant", "node.settings"]).unwrap();
    Rights { may, is_local: false }
}

impl Node {
    fn new(name: &str, node: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("opentag-versions-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("project.json"), project(false, "400001").to_string()).unwrap();
        std::fs::write(dir.join("node.yaml"), node).unwrap();
        store::move_in(&dir).unwrap();
        let audit = AuditLog::new(Some(dir.join("audit.jsonl")));
        Self { writer: ConfigWriter::new(&dir), audit, dir }
    }

    fn change(&self, rights: Rights, values: Json) -> Result<Outcome, WriteFailure> {
        let (values, now) = (values.as_object().unwrap().clone(), config_revision(&self.dir));
        self.writer.change_settings(&self.audit, &actor(), rights, &NewSettings::Values(&values), Some(&now))
    }

    fn text(&self, rights: Rights, text: &str) -> Result<Outcome, WriteFailure> {
        let now = config_revision(&self.dir);
        self.writer.change_settings(&self.audit, &actor(), rights, &NewSettings::Text(text), Some(&now))
    }

    fn import(&self, project: Json) {
        let new = Documents { project: Some(project), node: None };
        self.writer.import_documents(&self.audit, &actor(), Rights::COMMAND_LINE, new).unwrap();
    }

    fn restore(&self, rights: Rights, id: i64, writes: Option<Writes>) -> Result<Outcome, WriteFailure> {
        let now = config_revision(&self.dir);
        self.writer.restore(&self.audit, &actor(), rights, id, writes, Some(&now))
    }

    fn node(&self) -> String {
        store::node_text(&self.dir).unwrap()
    }

    fn tag(&self) -> Json {
        store::project(&self.dir).unwrap()["channels"][0]["devices"][0]["tags"][0].take()
    }

    fn version(&self) -> i64 {
        store::current(&self.dir).unwrap().id
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn a_setting_changes_alone_and_the_rest_stays_as_it_is_written() {
    let n = Node::new("one", NODE);
    let done = n.change(ADMIN, json!({"log_level": "DEBUG", "saf.max_bytes": 1_000_000})).unwrap();
    assert_eq!(n.node(), format!("{NODE}\nlog_level: DEBUG\n\nsaf:\n  max_bytes: 1000000\n"));
    assert_eq!(done.changes.len(), 2, "{:?}", done.changes);
    // back to the default takes it out of the text
    n.change(ADMIN, json!({"log_level": null, "saf.max_bytes": null})).unwrap();
    assert_eq!(n.node().trim(), NODE.trim());
    let lost = n.change(ADMIN, json!({"mqtt.port": 8883})).unwrap();
    assert!(lost.comments_lost == ["node.yaml"] && n.node().starts_with("# of this node\n"));
    for wrong in [json!({"no_such": 1}), json!({"mqtt.port": "x"}), json!({"instance.name": "x"}), json!({"": 1})] {
        assert_eq!(n.change(ADMIN, wrong.clone()).unwrap_err().status, 422, "{wrong}");
    }
    let id = n.version();
    assert!(n.change(ADMIN, json!({"mqtt.port": 8883})).unwrap().files.is_empty() && n.version() == id);
}

#[test]
fn what_only_the_command_line_changes_is_refused_and_does_not_get_in_as_text_either() {
    let n = Node::new("locked", NODE);
    let before = n.node();
    for (path, value) in [
        ("api.users_file", json!(null)),
        ("api.manage_users", json!("command_line")),
        ("api.audit_log", json!("elsewhere.jsonl")),
        ("mqtt.password_env", json!("PATH")),
        ("saf.path", json!("/etc/x")),
        ("streams.file_dirs", json!(["/etc"])),
        ("opcua_server.users", json!([{"username_env": "HOME", "password_env": "PATH"}])),
        (
            "connections",
            json!({"x": {"type": "nats", "servers": ["tls://203.0.113.9"], "auth": "token_env", "token_env": "PATH"}}),
        ),
    ] {
        let refused = n.change(ADMIN, json!({path: value})).unwrap_err();
        assert!(
            refused.status == 403
                && (refused.message.contains("on the computer of the engine")
                    || path == "connections" && refused.message.contains("/api/v1/connections")),
            "{path}: {}",
            refused.message
        );
    }
    for text in [String::new(), before.replace("accounts.json", "others.json"), before.replace("NO_SECRET", "OTHER")] {
        assert_eq!(n.text(ADMIN, &text).unwrap_err().status, 403, "{text}");
    }
    assert_eq!(n.node(), before);
    n.change(Rights::COMMAND_LINE, json!({"mqtt.password_env": "OPENTAG_OTHER"})).unwrap();
    let viewer = Rights { may: Role::Viewer.may(), is_local: false };
    assert_eq!(n.change(viewer, json!({"log_level": "DEBUG"})).unwrap_err().status, 403);
}

/// Who may write through the OPC UA server is said where its users are: on the computer.
#[test]
fn a_user_of_the_opc_ua_server_is_not_given_a_write_role_over_the_api() {
    let server = "opcua_server: {security_policies: [Basic256Sha256_SignAndEncrypt], pki_dir: pki, x509_users: true, \
                  users: [{username_env: UA_U, password_env: UA_P}]}\n";
    let n = Node::new("write-role", &format!("{NODE}{server}"));
    let with_role = json!([{"username_env": "UA_U", "password_env": "UA_P", "write_role": "operator"}]);
    for (path, value) in
        [("opcua_server.users", with_role), ("opcua_server.x509_write_roles", json!({"hmi": "operator"}))]
    {
        let refused = n.change(ADMIN, json!({path: value.clone()})).unwrap_err();
        assert!(
            refused.status == 403 && refused.message.contains("on the computer of the engine"),
            "{path}: {refused:?}"
        );
        n.change(Rights::COMMAND_LINE, json!({path: value})).unwrap();
        // nor taken away: a role is changed where it was given
        assert_eq!(n.change(ADMIN, json!({path: null})).unwrap_err().status, 403, "{path}");
    }
}

#[test]
fn a_secret_that_is_set_goes_to_the_server_it_was_set_for() {
    // PATH is set wherever a test runs
    let n = Node::new("address", &NODE.replace("OPENTAG_TEST_NO_SECRET", "PATH"));
    for (path, value) in [("mqtt.host", json!("203.0.113.9")), ("mqtt.tls", json!(true)), ("mqtt.username", json!("x"))]
    {
        assert_eq!(n.change(ADMIN, json!({path: value})).unwrap_err().status, 403, "{path}");
    }
    let shown = read_settings(&n.dir).unwrap();
    let field = |path: &str| shown["settings"].as_array().unwrap().iter().find(|f| f["path"] == path).unwrap().clone();
    assert_eq!((&field("mqtt.host")["locked"], &field("mqtt.port")["kind"]), (&json!("address"), &json!("integer")));
    assert_eq!(field("mqtt.host")["value"], "broker.example");
    assert_eq!((&field("log_level")["locked"], &field("log_level")["value"]), (&json!(null), &json!(null)));
    let free = Node::new("no-secret", NODE);
    free.change(ADMIN, json!({"mqtt.host": "other.example"})).unwrap();
}

#[test]
fn writes_are_turned_on_by_who_may_and_only_where_the_password_is_asked_for() {
    let n = Node::new("switch", NODE);
    let on = json!({"writes.enabled": true, "writes.interfaces": ["rest"]});
    let text = format!("{NODE}\nwrites: {{enabled: true, interfaces: [rest]}}\n");
    for (rights, says) in [(without_the_switch(), "writes.switch"), (ADMIN, "/api/v1/writes/on")] {
        for refused in [n.change(rights, on.clone()), n.text(rights, &text)] {
            let refused = refused.unwrap_err();
            assert!(refused.status == 403 && refused.message.contains(says), "{}", refused.message);
        }
    }
    assert_eq!(n.writer.switch_writes_on(&n.audit, &actor(), without_the_switch()).unwrap_err().status, 403);
    n.writer.switch_writes_on(&n.audit, &actor(), ADMIN).unwrap();
    assert!(
        n.node().ends_with("writes:\n  enabled: true\n  interfaces:\n  - rest\n  manage_grants: api\n"),
        "{}",
        n.node()
    );
    // the rest of the block is an admin's, and so is turning them off
    n.change(ADMIN, json!({"writes.confirm_ttl_s": 45})).unwrap();
    assert_eq!(n.change(without_the_switch(), json!({"writes.confirm_ttl_s": 46})).unwrap_err().status, 403);
    n.change(ADMIN, json!({"writes.enabled": false})).unwrap();
    let log = std::fs::read_to_string(n.dir.join("audit.jsonl")).unwrap();
    assert!(log.contains("writes.switch_on") && log.contains("\"ada\""));
}

#[test]
fn an_admin_does_not_take_the_grants_back_from_the_command_line() {
    let n = Node::new("file", &format!("{NODE}writes: {{enabled: true, interfaces: [rest], manage_grants: api}}\n"));
    let open = n.version();
    n.change(ADMIN, json!({"writes.manage_grants": "file"})).unwrap();
    let refused = n.change(ADMIN, json!({"writes.manage_grants": "api"})).unwrap_err();
    assert!(refused.status == 403 && refused.message.contains("command line"), "{}", refused.message);
    n.restore(ADMIN, open, Some(Writes::AsThen)).unwrap();
    assert!(n.node().contains("manage_grants: file"), "{}", n.node());
    n.change(Rights::COMMAND_LINE, json!({"writes.manage_grants": "api"})).unwrap();
}

#[test]
fn going_back_does_not_bring_write_grants_back_unnoticed() {
    let n = Node::new("grants", &format!("{NODE}writes: {{enabled: true, interfaces: [rest], manage_grants: api}}\n"));
    n.import(project(true, "400001"));
    let writable = n.version();
    n.import(project(false, "400002"));
    let asked = n.restore(ADMIN, writable, None).unwrap_err();
    assert_eq!((asked.status, &asked.errors[0]["loc"]), (409, &json!(["Plant/PLC1#SETPOINT"])));
    assert_eq!(n.tag()["address"], "400002", "nothing was done");

    n.restore(ADMIN, writable, Some(Writes::AsNow)).unwrap();
    assert!(n.tag()["address"] == "400001" && n.tag().get("write").is_none(), "{}", n.tag());
    let editor = Rights { may: Permissions::named(["project.edit"]).unwrap(), is_local: false };
    assert_eq!(n.restore(editor, writable, Some(Writes::AsThen)).unwrap_err().status, 403);
    let done = n.restore(ADMIN, writable, Some(Writes::AsThen)).unwrap();
    assert!(n.tag()["write"].is_object() && done.data["writes"] == json!(["Plant/PLC1#SETPOINT"]));
    // and the other way: a grant of now would be gone
    assert_eq!(n.restore(ADMIN, 1, None).unwrap_err().status, 409);
    n.restore(ADMIN, 1, Some(Writes::AsNow)).unwrap();
    assert!(n.tag()["write"].is_object());
    assert_eq!(n.restore(ADMIN, 999, None).unwrap_err().status, 404);
}

#[test]
fn going_back_keeps_the_switch_the_accounts_and_the_secrets_of_now() {
    let n = Node::new("back", &format!("{NODE}writes: {{enabled: true, interfaces: [rest]}}\n"));
    let first = n.version();
    let cli = Rights::COMMAND_LINE;
    n.change(cli, json!({"writes.enabled": false, "api.users_file": "new.json", "mqtt.password_env": "OPENTAG_NEW", "log_level": "DEBUG"}))
        .unwrap();
    let asked = n.restore(ADMIN, first, None).unwrap_err();
    assert_eq!((asked.status, &asked.errors[0]["loc"]), (409, &json!(["writes"])));
    let done = n.restore(ADMIN, first, Some(Writes::AsThen)).unwrap();
    assert!(done.warnings.iter().any(|w| w.starts_with("writes stays as it is now")), "{:?}", done.warnings);
    assert!(n.node().contains("enabled: false"), "writes come back with the password only: {}", n.node());
    n.change(cli, json!({"log_level": "DEBUG"})).unwrap();
    let done = n.restore(ADMIN, first, Some(Writes::AsNow)).unwrap();
    let now = n.node();
    assert!(
        now.contains("enabled: false")
            && now.contains("new.json")
            && now.contains("OPENTAG_NEW")
            && !now.contains("DEBUG"),
        "{now}"
    );
    assert_eq!(done.warnings.iter().filter(|w| w.contains("stays as it is now")).count(), 2, "{:?}", done.warnings);
    // on the computer the secrets go back too, and who can sign in does not
    n.restore(cli, first, Some(Writes::AsThen)).unwrap();
    let now = n.node();
    assert!(now.contains("enabled: true") && now.contains("new.json") && now.contains("NO_SECRET"), "{now}");
}

#[test]
fn whoever_edits_the_project_does_not_go_back_with_the_settings() {
    let n = Node::new("editor", NODE);
    let editor = Rights { may: Permissions::named(["project.edit"]).unwrap(), is_local: false };
    n.import(project(false, "400002"));
    n.restore(editor, 1, None).unwrap();
    assert_eq!(n.tag()["address"], "400001");
    let before = n.version();
    n.change(ADMIN, json!({"log_level": "DEBUG"})).unwrap();
    assert_eq!(n.restore(editor, before, None).unwrap_err().status, 403);
    let settings = Rights { may: Permissions::named(["node.settings"]).unwrap(), is_local: false };
    n.restore(settings, before, None).unwrap();
}

#[test]
fn what_the_command_line_did_is_told_once() {
    let n = Node::new("told", NODE);
    let cli = Actor { via: "cli".into(), ..actor() };
    let no_log = AuditLog::new(None);
    let new = Documents { project: Some(project(false, "400007")), node: None };
    n.writer.import_documents(&no_log, &cli, Rights::COMMAND_LINE, new).unwrap();
    n.change(ADMIN, json!({"log_level": "DEBUG"})).unwrap();
    let found = store::not_audited(&n.dir).unwrap();
    assert_eq!(found.iter().map(|v| v.action.as_str()).collect::<Vec<_>>(), ["config.move_in", "config.import"]);
    store::set_audited(&n.dir, found[1].id).unwrap();
    assert!(store::not_audited(&n.dir).unwrap().is_empty());
}

/// D-772: a version with a path that is not in force would choose a file of the computer over the API.
#[test]
fn a_version_that_names_another_key_of_a_device_comes_back_on_the_command_line_only() {
    let n = Node::new("files", NODE);
    let with_key = |key: &str| {
        let mut p = project(false, "400001");
        let device = &mut p["channels"][0]["devices"][0];
        (device["driver"], device["tags"]) = (json!("iec104"), json!([]));
        device["params"] = json!({"private_key": key});
        p
    };
    n.import(with_key("old.key"));
    let old = n.version();
    n.import(with_key("new.key"));
    let now = n.version();
    let refused = n.restore(ADMIN, old, None).unwrap_err();
    assert_eq!((refused.status, n.version()), (403, now), "{refused:?}");
    assert!(refused.message.contains("params.private_key"), "{}", refused.message);
    n.restore(Rights::COMMAND_LINE, old, None).unwrap();
    let device = &store::project(&n.dir).unwrap()["channels"][0]["devices"][0];
    assert_eq!(device["params"]["private_key"], "old.key");
}

/// D-762 for the TLS of the IEC 104 server (D-772): its files are chosen on the computer, the redundancy groups anywhere.
#[test]
fn the_certificate_files_of_the_iec104_server_do_not_change_over_the_api() {
    let n =
        Node::new("iec104-tls", "iec104_server:\n  tls: {enabled: true, ca_file: a, certificate: b, private_key: c}\n");
    for file in ["ca_file", "certificate", "private_key"] {
        let path = format!("iec104_server.tls.{file}");
        let refused = n.change(ADMIN, json!({ &path: "/etc/shadow" })).unwrap_err();
        assert_eq!(refused.status, 403, "{refused:?}");
        assert!(refused.message.contains(&path) && refused.message.contains("a file or a folder"), "{refused:?}");
    }
    assert_eq!(n.text(ADMIN, "log_level: INFO\n").unwrap_err().status, 403, "the block does not go either");
    let groups = json!([{"name": "Centre", "clients": ["192.0.2.5", "198.51.100.5"]}]);
    n.change(ADMIN, json!({"iec104_server.redundancy_groups": groups})).unwrap();
    n.change(Rights::COMMAND_LINE, json!({"iec104_server.tls.private_key": "d"})).unwrap();
}

/// The same for the TLS of a redundant pair (D-807). That it is on, and the name of the other node, are settings like the others.
#[test]
fn the_certificate_files_of_a_pair_do_not_change_over_the_api() {
    let n = Node::new("pair-tls", "redundancy:\n  tls: {enabled: true, ca_file: a, certificate: b, private_key: c}\n");
    for file in ["ca_file", "certificate", "private_key"] {
        let path = format!("redundancy.tls.{file}");
        let refused = n.change(ADMIN, json!({ &path: "/etc/shadow" })).unwrap_err();
        assert_eq!(refused.status, 403, "{refused:?}");
        assert!(refused.message.contains(&path) && refused.message.contains("a file or a folder"), "{refused:?}");
    }
    n.change(ADMIN, json!({"redundancy.tls.peer_name": "node-b.example.com"})).unwrap();
    assert!(n.node().contains("node-b.example.com"), "{}", n.node());
    n.change(Rights::COMMAND_LINE, json!({"redundancy.tls.private_key": "d"})).unwrap();
}
