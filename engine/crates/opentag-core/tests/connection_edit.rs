//! The connections of the streams through the writer (`config::connection_edit`): what an edit does to `node.yaml`, to
//! `opentag.ui.env` and to the audit log. What a body may ask for is tested in `connection_edit/draft.rs`, the HTTP side in
//! `opentag-api`.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{actor, audited, broken_audit, directory, put};
use opentag_core::config::audit::AuditLog;
use opentag_core::config::config_revision;
use opentag_core::config::connection_edit::{read_connection, read_connections, read_trial};
use opentag_core::config::loader::load_config;
use opentag_core::config::writes::{ConfigWriter, Outcome, WriteFailure};
use serde_json::{json, Value};

const NODE: &str = "# the node of the packing hall
instance: t   # as on the label
streams: {max_streams: 9}

connections:
  historian: {type: mqtt, host: 192.0.2.30, username: tags, password_env: HISTORIAN_PASSWORD}
  erp: {type: http, base_url: https://erp.example/in}

# who reads the log
log_level: WARNING
";

const SECRET: &str = "s3cret-of-the-test";

struct Place {
    dir: PathBuf,
    writer: ConfigWriter,
    audit: AuditLog,
}

impl Place {
    fn new(name: &str) -> Self {
        Self::with_node(name, NODE)
    }

    /// A directory whose stream `packing` sends over `historian`.
    fn with_node(name: &str, node: &str) -> Self {
        let plant = json!({"version": 2, "title": "T", "channels": [{"name": "Plant A", "devices": [
            {"id": "Plant A/PLC1", "channel": "Plant A", "name": "PLC1", "driver": "simulator", "host": "192.0.2.1",
             "port": 502, "tags": [{"name": "FLOW_1", "address": "1", "dtype": "int16"}]}]}],
            "streams": [{"id": "packing", "select": {"include": ["Plant A/**"]},
                         "trigger": {"kind": "interval", "every_ms": 1000},
                         "shape": {"kind": "jq", "program": ".samples"},
                         "sink": {"type": "mqtt", "connection": "historian", "topic": "t"}}],
            "revision": 3, "name": "p"});
        let (dir, writer, audit) = directory(&format!("connection-edit-{name}"), &plant, node);
        Self { dir, writer, audit }
    }

    fn create(&self, body: Value) -> Result<Outcome, WriteFailure> {
        self.writer.create_connection(&self.audit, &actor(), &body, Some(&config_revision(&self.dir)))
    }

    fn replace(&self, name: &str, body: Value) -> Result<Outcome, WriteFailure> {
        self.writer.replace_connection(&self.audit, &actor(), name, &body, Some(&config_revision(&self.dir)))
    }

    fn delete(&self, name: &str) -> Result<Outcome, WriteFailure> {
        self.writer.delete_connection(&self.audit, &actor(), name, Some(&config_revision(&self.dir)))
    }

    fn one(&self, name: &str) -> Value {
        read_connection(&self.dir, name).unwrap().unwrap()
    }

    fn text(&self, file: &str) -> String {
        opentag_core::config::store::text(&self.dir, file).unwrap_or_default()
    }

    /// The lines of `opentag.ui.env` that set something.
    fn kept(&self) -> Vec<String> {
        self.text("opentag.ui.env").lines().filter(|line| !line.starts_with('#')).map(str::to_string).collect()
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn refused(result: Result<Outcome, WriteFailure>, status: u16) -> WriteFailure {
    let e = result.map(|o| (o.action, o.target)).unwrap_err();
    assert_eq!(e.status, status, "{}", e.message);
    e
}

fn historian() -> Value {
    json!({"type": "mqtt", "host": "192.0.2.30", "username": "tags"})
}

#[test]
fn a_connection_is_made_changed_and_deleted_and_the_rest_of_the_file_stays() {
    let p = Place::new("round-trip");
    let made = p
        .create(json!({"name": "mes-db", "type": "postgres", "host": "db.example", "database": "mes",
                       "user": "opentag", "password": SECRET}))
        .unwrap();
    assert_eq!((made.action.as_str(), made.target.as_str()), ("connection.create", "mes-db"));
    assert_eq!(made.files, ["opentag.ui.env", "node.yaml"]);
    assert_eq!(made.revision, config_revision(&p.dir));
    let by_ui = json!({"set": true, "kept_by": "ui"});
    assert_eq!(made.data["secrets"], json!({"user": by_ui, "password": by_ui}));
    assert_eq!(p.kept(), ["OPENTAG_CONN_MES_DB_USER=opentag", &format!("OPENTAG_CONN_MES_DB_PASSWORD={SECRET}")]);
    let text = p.text("node.yaml");
    for line in [
        "# the node of the packing hall",
        "instance: t   # as on the label",
        "# who reads the log",
        "log_level: WARNING",
    ] {
        assert!(text.lines().any(|l| l == line), "{line}\n{text}");
    }
    assert!(text.contains("password_env: OPENTAG_CONN_MES_DB_PASSWORD") && !text.contains("database: null"), "{text}");
    let node = load_config(&p.dir).unwrap().poller;
    assert_eq!(node.connections.keys().collect::<Vec<_>>(), ["erp", "historian", "mes-db"]);
    refused(p.create(json!({"name": "mes-db", "type": "file", "directory": "data/exports"})), 409);

    // a new password alone: under a new name, so node.yaml changes too
    let same = json!({"type": "postgres", "host": "db.example", "database": "mes", "password": "another"});
    let changed = p.replace("mes-db", same.clone()).unwrap();
    assert_eq!(changed.files, ["opentag.ui.env", "node.yaml"]);
    assert_eq!(changed.changes, [json!({"path": "connections.mes-db.password", "old": "set", "new": "changed"})]);
    assert_eq!(p.kept(), ["OPENTAG_CONN_MES_DB_USER=opentag", "OPENTAG_CONN_MES_DB_PASSWORD_2=another"]);
    let named = text.replace("OPENTAG_CONN_MES_DB_PASSWORD", "OPENTAG_CONN_MES_DB_PASSWORD_2");
    assert_eq!(p.text("node.yaml"), named);
    // and nothing at all is no change
    let mut nothing = same;
    nothing.as_object_mut().unwrap().shift_remove("password");
    let nothing = p.replace("mes-db", nothing).unwrap();
    assert!(nothing.files.is_empty() && nothing.changes.is_empty() && nothing.warnings.is_empty());

    let gone = p.delete("mes-db").unwrap();
    assert_eq!((gone.files.len(), &gone.data), (2, &Value::Null));
    assert!(p.kept().is_empty() && read_connection(&p.dir, "mes-db").unwrap().is_none());
    assert_eq!(audited(&p.dir), ["connection.create", "connection.update", "connection.delete"]);
    refused(p.delete("mes-db"), 404);
    refused(p.replace("mes-db", historian()), 404);
}

#[cfg(unix)]
#[test]
fn the_file_of_the_secrets_is_readable_by_the_engine_only() {
    use std::os::unix::fs::PermissionsExt;
    let p = Place::new("mode");
    p.create(json!({"name": "a", "type": "mqtt", "host": "h", "username": "u", "password": SECRET})).unwrap();
    assert_eq!(fs::metadata(p.dir.join("opentag.ui.env")).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn a_secret_is_in_no_other_file_and_in_no_answer() {
    let p = Place::new("leak");
    let body =
        json!({"name": "bus", "type": "nats", "servers": ["tls://nats.example"], "auth": "token_env", "token": SECRET});
    let made = p.create(body.clone()).unwrap();
    let mut said = format!("{:?} {:?} {:?}", made.changes, made.data, made.warnings);
    said += &format!("{} {}", p.one("bus"), read_connections(&p.dir).unwrap());
    let mut wrong = body;
    wrong["servers"] = json!(["nats://nats.example"]);
    let e = refused(p.replace("bus", wrong), 422);
    said += &format!("{} {:?}", e.message, e.errors);
    said += &format!("{:?}", p.delete("bus").unwrap().changes);
    for file in fs::read_dir(&p.dir).unwrap() {
        said += &String::from_utf8_lossy(&fs::read(file.unwrap().path()).unwrap());
    }
    assert!(said.contains("connection.create") && !said.contains(SECRET), "{said}");
}

#[test]
fn a_connection_of_the_environment_keeps_its_variable_until_a_secret_is_typed_in() {
    let p = Place::with_node("env", &NODE.replace("HISTORIAN_PASSWORD", "OPENTAG_TEST_HISTORIAN"));
    assert_eq!(p.one("historian")["secrets"], json!({"password": {"set": false, "kept_by": null}}));
    std::env::set_var("OPENTAG_TEST_HISTORIAN", SECRET);
    let one = p.one("historian");
    assert_eq!(one["secrets"], json!({"password": {"set": true, "kept_by": "environment"}}));
    assert_eq!((&one["used_by"], &one["file_dirs"]), (&json!(["packing"]), &json!(["data/exports"])));
    assert!(!one.to_string().contains("OPENTAG_TEST_HISTORIAN"), "the name is nobody's business: {one}");

    let mut body = historian();
    body["client_id"] = json!("opentag-packing");
    p.replace("historian", body.clone()).unwrap();
    assert!(p.text("node.yaml").contains("password_env: OPENTAG_TEST_HISTORIAN"));
    let mut moved = body.clone();
    moved["host"] = json!("203.0.113.7");
    let e = refused(p.replace("historian", moved.clone()), 422);
    assert!(e.message.contains("type the password again"), "{}", e.message);
    assert_eq!(e.errors[0]["loc"], json!(["body", "password"]));

    moved["password"] = json!("typed");
    p.replace("historian", moved).unwrap();
    assert!(p.text("node.yaml").contains("password_env: OPENTAG_CONN_HISTORIAN_PASSWORD"));
    assert_eq!(p.kept(), ["OPENTAG_CONN_HISTORIAN_PASSWORD=typed"]);
    assert_eq!(p.one("historian")["secrets"]["password"]["kept_by"], "ui");
}

#[test]
fn a_new_secret_is_never_under_a_name_that_the_old_settings_have() {
    // a reload or a power loss between the two files leaves the engine the old settings and the new secrets
    let p = Place::new("two-files");
    let body = |host: &str| json!({"name": "a", "type": "mqtt", "host": host, "username": "u", "password": host});
    p.create(body("first.example")).unwrap();
    for host in ["second.example", "third.example", "fourth.example"] {
        let old = p.text("node.yaml");
        p.replace("a", body(host)).unwrap();
        let [line] = &p.kept()[..] else { panic!("one secret: {:?}", p.kept()) };
        let (variable, value) = line.split_once('=').unwrap();
        assert_eq!(value, host);
        assert!(!old.lines().any(|line| line.ends_with(variable)), "{variable}\n{old}");
        assert!(p.text("node.yaml").lines().any(|line| line.ends_with(variable)));
    }
}

#[test]
fn a_connection_that_was_renamed_by_hand_keeps_its_secret_for_itself() {
    let p = Place::new("renamed");
    let http = |url: &str, token: &str| json!({"type": "http", "base_url": url, "auth": "bearer_env", "token": token});
    let named = |mut body: Value, name: &str| {
        body["name"] = json!(name);
        body
    };
    p.create(named(http("https://a.example", "old"), "mes")).unwrap();
    let renamed = p.text("node.yaml").replace("  mes:", "  mes-old:");
    put(&p.dir, "node.yaml", renamed);
    p.create(named(http("https://b.example", "new"), "mes")).unwrap();
    assert_eq!(p.kept(), ["OPENTAG_CONN_MES_TOKEN=old", "OPENTAG_CONN_MES_TOKEN_2=new"]);
    p.delete("mes-old").unwrap();
    assert_eq!(p.kept(), ["OPENTAG_CONN_MES_TOKEN_2=new"]);
}

#[test]
fn a_secret_that_is_typed_in_counts_also_where_the_environment_has_its_first_name() {
    let p = Place::new("wins");
    std::env::set_var("OPENTAG_CONN_WINS_TOKEN", "of the service");
    let body =
        json!({"name": "wins", "type": "http", "base_url": "https://a.example", "auth": "bearer_env", "token": SECRET});
    let made = p.create(body).unwrap();
    assert_eq!(made.data["secrets"]["token"]["kept_by"], "ui");
    assert_eq!(p.kept(), [format!("OPENTAG_CONN_WINS_TOKEN_2={SECRET}")]);
}

#[test]
fn what_nothing_names_any_more_leaves_the_file_of_the_secrets() {
    let node = NODE
        .replace("  erp:", "  twin: {type: mqtt, host: h, username: u, password_env: OPENTAG_CONN_A_PASSWORD}\n  erp:");
    let p = Place::with_node("unused", &node);
    fs::write(p.dir.join("opentag.ui.env"), "OPENTAG_API_TOKEN=x\n").unwrap();
    let kafka = json!({"type": "kafka", "brokers": ["k.example"], "tls": true, "sasl": "scram_sha_256", "user": "u", "password": "p"});
    let mut first = kafka.clone();
    first["name"] = json!("a");
    p.create(first).unwrap();
    // somebody wrote the name of its password into another one
    let password = "OPENTAG_CONN_A_PASSWORD_2=p";
    assert_eq!(p.kept(), ["OPENTAG_API_TOKEN=x", "OPENTAG_CONN_A_USER=u", password]);
    let shared = p
        .text("node.yaml")
        .replace("password_env: OPENTAG_CONN_A_PASSWORD\n", "password_env: OPENTAG_CONN_A_PASSWORD_2\n");
    put(&p.dir, "node.yaml", shared);
    // another kind of connection has no use for them
    p.replace("a", json!({"type": "http", "base_url": "https://a.example"})).unwrap();
    assert_eq!(p.kept(), ["OPENTAG_API_TOKEN=x", password]);
    let gone = p.delete("twin").unwrap();
    assert_eq!(gone.files, ["opentag.ui.env", "node.yaml"]);
    p.delete("a").unwrap();
    assert_eq!(p.kept(), ["OPENTAG_API_TOKEN=x"]);
}

#[test]
fn a_connection_in_use_stays_and_so_does_its_kind() {
    let p = Place::new("in-use");
    let e = refused(p.delete("historian"), 409);
    assert!(e.message.contains("is used by the stream packing"), "{}", e.message);
    assert_eq!(e.errors[0]["loc"], json!(["streams", "packing", "sink", "connection"]));
    let e = refused(p.replace("historian", json!({"type": "http", "base_url": "https://a.example"})), 422);
    assert!(e.message.contains("packing"), "{}", e.message);
    assert_eq!(e.errors[0]["loc"], json!(["body", "type"]));
    assert_eq!((p.text("node.yaml").as_str(), audited(&p.dir).len()), (NODE, 0));
    p.delete("erp").unwrap();
}

#[test]
fn a_change_that_cannot_be_audited_is_not_made() {
    let mut p = Place::new("audit");
    p.create(json!({"name": "a", "type": "mqtt", "host": "h", "username": "u", "password": "old"})).unwrap();
    let before = (p.text("node.yaml"), p.kept());
    p.audit = broken_audit(&p.dir);
    refused(p.replace("a", json!({"type": "mqtt", "host": "other", "username": "u", "password": SECRET})), 503);
    refused(p.delete("a"), 503);
    refused(p.create(json!({"name": "b", "type": "mqtt", "host": "h", "username": "u", "password": SECRET})), 503);
    assert_eq!((p.text("node.yaml"), p.kept()), before);
}

#[test]
fn an_edit_needs_the_revision_a_slug_and_a_file_that_loads() {
    let p = Place::new("refused");
    let body = json!({"name": "a", "type": "file", "directory": "data/exports"});
    for (rev, status) in [(None, 428), (Some("\"old\""), 412)] {
        refused(p.writer.create_connection(&p.audit, &actor(), &body, rev), status);
    }
    for name in [json!("Mes DB"), json!("a_b"), json!(""), json!(3), Value::Null, json!("a".repeat(41))] {
        let mut body = body.clone();
        body["name"] = name;
        assert_eq!(refused(p.create(body), 422).errors[0]["loc"], json!(["body", "name"]));
    }
    refused(p.create(json!([])), 422);
    let mut renamed = historian();
    renamed["name"] = json!("other");
    let e = refused(p.replace("historian", renamed), 422);
    assert!(e.message.contains("a name never changes"), "{}", e.message);
    put(&p.dir, "node.yaml", "instance: [");
    let e = refused(p.create(body), 409);
    assert!(e.message.contains("fix it by hand first"), "{}", e.message);
}

#[test]
fn a_comment_inside_the_block_is_lost_and_the_answer_says_so() {
    let p = Place::with_node("comments", &NODE.replace("  erp:", "  # the ERP\n  erp:"));
    let made = p.create(json!({"name": "a", "type": "file", "directory": "data/exports"})).unwrap();
    assert_eq!(made.comments_lost, ["node.yaml"]);
    assert!(!p.text("node.yaml").contains("# the ERP"));
}

#[test]
fn a_file_connection_that_is_written_by_hand_can_stay_where_it_is() {
    let outside = std::env::temp_dir().join("opentag-by-hand").display().to_string();
    let p = Place::with_node(
        "by-hand",
        &NODE.replace("  erp:", &format!("  shop: {{type: file, directory: {outside}}}\n  erp:")),
    );
    p.replace("shop", json!({"type": "file", "directory": outside})).unwrap();
    let below = json!({"type": "file", "directory": format!("{outside}/new")});
    let e = refused(p.replace("shop", below.clone()), 422);
    assert!(e.message.contains("data/exports"), "it names the folders: {}", e.message);
    let trial = |mut body: Value, name: &str| {
        body["name"] = json!(name);
        read_trial(&p.dir, &body).map(|_| ())
    };
    assert!(trial(json!({"type": "file", "directory": outside}), "shop").is_ok());
    assert!(trial(json!({"type": "file", "directory": outside}), "new").is_err());
    assert!(trial(below, "shop").is_err());
}

#[test]
fn a_trial_gets_the_secret_that_is_kept_only_for_the_connection_as_it_is_saved() {
    let p = Place::new("trial");
    p.create(json!({"name": "a", "type": "mqtt", "host": "h", "username": "u", "password": SECRET})).unwrap();
    let before = (p.text("node.yaml"), p.text("opentag.ui.env"));
    let body = json!({"type": "mqtt", "host": "h", "username": "u"});
    let with = |more: Value| {
        let mut body = body.clone();
        for (key, value) in more.as_object().unwrap() {
            body[key] = value.clone();
        }
        read_trial(&p.dir, &body)
    };
    let values =
        |more: Value| with(more).unwrap_or_else(|e| panic!("{}", e.message)).secrets.into_values().collect::<Vec<_>>();
    assert_eq!(values(json!({"name": "a"})), [SECRET]);
    assert_eq!(values(json!({"name": "a", "password": "typed"})), ["typed"]);
    assert_eq!(values(json!({"name": "a", "host": "203.0.113.7", "password": "typed"})), ["typed"]);
    assert!(values(json!({})).is_empty(), "no name, no secret of a saved one");
    assert!(values(json!({"name": "not-saved"})).is_empty());
    for (more, field) in [
        (json!({"name": "a", "host": "203.0.113.7"}), "password"),
        (json!({"name": "a", "port": 1884}), "password"),
        (json!({"name": "a", "password_env": "HISTORIAN_PASSWORD"}), "password_env"),
        (json!({"password_env": "OPENTAG_CONN_A_PASSWORD"}), "password_env"),
        (json!({"name": "A"}), "name"),
    ] {
        let e = with(more).err().unwrap();
        assert_eq!((e.status, &e.errors[0]["loc"]), (422, &json!(["body", field])), "{}", e.message);
        assert!(!e.message.contains(SECRET));
    }
    assert_eq!((p.text("node.yaml"), p.text("opentag.ui.env")), before, "nothing is saved");
    assert_eq!(audited(&p.dir), ["connection.create"]);
}

#[test]
fn a_file_with_no_connections_gets_its_first_and_loses_its_last() {
    let p = Place::with_node("first", NODE);
    let plain = "instance: t\n# the end\n";
    put(&p.dir, "node.yaml", plain);
    let project = p.text("project.json").replace("\"streams\"", "\"props\"");
    let mut project: Value = serde_json::from_str(&project).unwrap();
    project.as_object_mut().unwrap().shift_remove("props");
    put(&p.dir, "project.json", project.to_string());
    p.create(json!({"name": "a", "type": "file", "directory": "data/exports/a"})).unwrap();
    assert!(p.text("node.yaml").starts_with(plain), "{}", p.text("node.yaml"));
    p.delete("a").unwrap();
    assert!(!p.text("node.yaml").contains("connections"), "{}", p.text("node.yaml"));
    load_config(Path::new(&p.dir)).unwrap();
}
