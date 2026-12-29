//! A connection as the body of a request gives it: its settings as `node.yaml` has them, and its secrets in plain text.
//!
//! What a body may not do is decided here, once for the routes that save a connection and the one that tries it:
//!
//! - It cannot name a variable (`password_env`), or somebody could have the engine send any secret of the machine to a server
//!   of their choice. The name a saved connection has already is kept.
//! - A secret that is kept goes to the server it was typed in for. When anything changes about where it goes or how it is
//!   protected, it has to be typed in again.
//! - A `file` connection writes only below the folders that the node allows, or where it writes already.

use serde_json::{json, Map, Value as Json};

use crate::config::file_dirs;
use crate::config::loader::from_json;
use crate::config::streams::{validate_connections, ConnectionCfg};
use crate::config::writes::WriteFailure;

/// The secrets of all kinds, by their field in a body.
pub(super) const SECRETS: [&str; 4] = ["user", "password", "token", "nkey"];

/// The settings that name a file of this computer.
const FILES: [&str; 4] = ["ca_file", "certificate", "private_key", "creds_file"];

pub(super) struct Draft {
    /// What `node.yaml` gets.
    pub settings: Map<String, Json>,
    pub connection: ConnectionCfg,
    /// The secrets that came with the body.
    pub typed: Vec<Typed>,
}

pub(super) struct Typed {
    /// One of [`SECRETS`].
    pub secret: &'static str,
    pub variable: String,
    pub value: String,
}

/// How the variable of every secret begins that was typed into the web UI for a connection.
pub(super) const VARIABLES: &str = "OPENTAG_CONN_";

/// The variable for the `secret` of the connection `name`. No two connections have one in common, one with a number behind it
/// (`_2`) neither: a name has no `_`, and the secret is the last word.
pub(super) fn variable(name: &str, secret: &str) -> String {
    format!("{VARIABLES}{}_{}", name.replace('-', "_").to_ascii_uppercase(), secret.to_ascii_uppercase())
}

/// The secrets a connection with these settings logs in with, and whether it cannot do without.
fn logins(settings: &Map<String, Json>) -> &'static [(&'static str, bool)] {
    let word = |key: &str| settings.get(key).and_then(Json::as_str).unwrap_or("none");
    match (word("type"), word("auth"), word("sasl")) {
        ("mqtt", ..) if settings.get("username").is_some_and(|user| user != "") => &[("password", false)],
        ("http", "bearer_env", _) | ("nats", "token_env", _) => &[("token", true)],
        ("http", "basic_env", _) => &[("password", true)],
        ("postgres" | "mysql" | "sqlserver", ..) => &[("user", true), ("password", false)],
        ("nats", "nkey_env", _) => &[("nkey", true)],
        ("nats", "user_env", _) => &[("user", true), ("password", true)],
        ("kafka", _, sasl) if sasl != "none" => &[("user", true), ("password", true)],
        _ => &[],
    }
}

impl Draft {
    /// The connection `name` as `body` has it. `saved` is the one of that name now, `file_dirs` the folders that the node
    /// allows. A secret that the body leaves out (or has as an empty text) is kept, `null` takes it away. One that it has gets
    /// the variable that `variable` says.
    pub fn of(
        name: &str,
        body: &Map<String, Json>,
        saved: Option<&ConnectionCfg>,
        file_dirs: &[String],
        variable: &dyn Fn(&str) -> String,
    ) -> Result<Self, WriteFailure> {
        let mut settings = body.clone();
        settings.shift_remove("name");
        let kind = settings.get("type").and_then(Json::as_str).unwrap_or_default();
        // the secrets of another kind of connection are of no use to this one
        let saved = saved.filter(|saved| saved.kind() == kind);
        let mut typed: Vec<Typed> = Vec::new();
        let mut kept = Vec::new();
        for secret in SECRETS {
            let now = saved.and_then(|c| c.secrets().into_iter().find(|(field, _)| *field == secret)?.1);
            let field = format!("{secret}_env");
            match settings.shift_remove(&field) {
                Some(named) if !named.is_null() && now != named.as_str() => {
                    let what = format!(
                        "{field}: the API does not take the name of a variable; send the {secret} itself as {secret}, or \
                         leave both out to keep the one there is"
                    );
                    return Err(WriteFailure::invalid(what, &["body", &field]));
                }
                _ => {}
            }
            match settings.shift_remove(secret) {
                None => kept.extend(now.map(|now| (secret, now))),
                Some(Json::Null) => {}
                Some(Json::String(value)) if value.is_empty() => kept.extend(now.map(|now| (secret, now))),
                Some(Json::String(value)) if !value.chars().any(char::is_control) => {
                    typed.push(Typed { secret, variable: variable(secret), value });
                }
                Some(_) => {
                    let what = format!("{secret}: must be a text without control characters");
                    return Err(WriteFailure::invalid(what, &["body", secret]));
                }
            }
        }
        settings.retain(|_, value| !value.is_null());

        let logins = logins(&settings);
        kept.retain(|(secret, _)| logins.iter().any(|(login, _)| login == secret));
        for (secret, needed) in logins {
            let env = if let Some(typed) = typed.iter().find(|typed| typed.secret == *secret) {
                typed.variable.clone()
            } else if let Some((_, now)) = kept.iter().find(|(field, _)| field == secret) {
                now.to_string()
            } else if *needed {
                return Err(WriteFailure::invalid(format!("{secret}: this login needs it"), &["body", secret]));
            } else {
                continue;
            };
            settings.insert(format!("{secret}_env"), json!(env));
        }

        let connection = checked(name, &settings)?;
        if let Some(Typed { secret, .. }) = typed.iter().find(|t| logins.iter().all(|(login, _)| *login != t.secret)) {
            let what = format!("{secret}: with these settings the connection logs in without one");
            return Err(WriteFailure::invalid(what, &["body", secret]));
        }
        if let Some(saved) = saved {
            stays(saved, &connection, &kept)?;
        }
        let before = json!(saved);
        for field in FILES {
            let Some(file) = settings.get(field).and_then(Json::as_str) else { continue };
            let known: Vec<String> = before[field].as_str().map(String::from).into_iter().collect();
            if file_dirs::on_a_new_server(file, &known) {
                let what = format!(
                    "{field}: must be a file of this computer; one of another computer can be named in node.yaml"
                );
                return Err(WriteFailure::invalid(what, &["body", field]));
            }
        }
        if let ConnectionCfg::File(file) = &connection {
            // `saved` is a file connection too
            let as_it_is = saved.is_some_and(|saved| *saved == connection);
            if !as_it_is {
                file_dirs::check(&file.directory, file_dirs)
                    .map_err(|e| WriteFailure::invalid(format!("directory: {e}"), &["body", "directory"]))?;
            }
        }
        Ok(Self { settings, connection, typed })
    }
}

/// The settings as the engine reads them. A refusal names the field of the body.
fn checked(name: &str, settings: &Map<String, Json>) -> Result<ConnectionCfg, WriteFailure> {
    let refused = |why: String| {
        let place = why.split(": ").next().unwrap_or_default();
        // `brokers[1]` is the field `brokers`; a text without a field in front of it is about the whole
        let field = place.split(['[', '.']).next().filter(|field| settings.contains_key(*field));
        let loc: Vec<&str> = std::iter::once("body").chain(field).collect();
        WriteFailure::invalid(why.clone(), &loc)
    };
    let connection: ConnectionCfg = from_json(Json::Object(settings.clone())).map_err(refused)?;
    let one = [(name.to_string(), connection.clone())].into();
    let at = format!("connections.{name}");
    validate_connections(&one).map_err(|why| {
        refused(why.strip_prefix(&at).map_or(&*why, |why| why.trim_start_matches(['.', ':', ' '])).into())
    })?;
    Ok(connection)
}

/// Refuses to keep a secret for a connection that goes to another server or is less protected than before.
fn stays(old: &ConnectionCfg, new: &ConnectionCfg, kept: &[(&'static str, &str)]) -> Result<(), WriteFailure> {
    let Some(what) = moved(old, new).filter(|_| !kept.is_empty()) else { return Ok(()) };
    let errors: Vec<Json> = kept
        .iter()
        .map(|(secret, _)| {
            let called = if *secret == "user" { "user name" } else { secret };
            let msg = format!(
                "type the {called} again: {what} has changed, and a secret that is kept goes only where it was meant to"
            );
            json!({"loc": ["body", secret], "msg": msg, "type": "value_error"})
        })
        .collect();
    let message = errors.iter().filter_map(|e| e["msg"].as_str()).collect::<Vec<_>>().join("; ");
    Err(WriteFailure { status: 422, message, errors })
}

/// The setting that sends a secret somewhere else or protects it less. Every setting counts but those that are known to do
/// neither.
fn moved(old: &ConnectionCfg, new: &ConnectionCfg) -> Option<String> {
    const HARMLESS: [&str; 10] = [
        "auth",
        "certificate",
        "client_id",
        "creds_file",
        "database",
        "private_key",
        "statement_timeout_ms",
        "timeout_ms",
        "type",
        "username",
    ];
    let (old, new) = (json!(old), json!(new));
    let mut keys = [&old, &new].into_iter().filter_map(Json::as_object).flat_map(Map::keys);
    let found = keys.find(|key| {
        let (old, new) = (&old[key.as_str()], &new[key.as_str()]);
        old != new
            && match key.as_str() {
                key if HARMLESS.contains(&key) || SECRETS.iter().any(|s| key == format!("{s}_env")) => false,
                // more protection than before
                "tls" => new != true,
                "trust_server_certificate" => new == true,
                // only `plain` shows the password to the server
                "sasl" => new == "plain",
                _ => true,
            }
    });
    found.cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(value: Json) -> Map<String, Json> {
        value.as_object().unwrap().clone()
    }

    fn cfg(value: Json) -> ConnectionCfg {
        serde_json::from_value(value).unwrap()
    }

    fn draft(body: Json, saved: Option<&ConnectionCfg>) -> Result<Draft, WriteFailure> {
        Draft::of("my-bus", &map(body), saved, &["data/exports".into()], &|secret| variable("my-bus", secret))
    }

    fn refused(body: Json, saved: Option<&ConnectionCfg>) -> (Json, String) {
        let failure = draft(body, saved).err().expect("a refusal");
        assert_eq!(failure.status, 422);
        (failure.errors[0]["loc"].clone(), failure.message)
    }

    /// `body` with other fields; `null` takes one out.
    fn with(body: &Json, other: Json) -> Json {
        let mut body = map(body.clone());
        for (key, value) in map(other) {
            if value.is_null() {
                body.shift_remove(&key);
            } else {
                body.insert(key, value);
            }
        }
        Json::Object(body)
    }

    #[test]
    fn each_kind_gets_the_variables_of_the_secrets_it_logs_in_with() {
        let database = json!({"host": "db.example", "database": "plant"});
        for (body, secrets) in [
            (json!({"type": "mqtt", "host": "h"}), vec![]),
            (json!({"type": "mqtt", "host": "h", "username": "u"}), vec!["password"]),
            (json!({"type": "http", "base_url": "https://erp.example"}), vec![]),
            (json!({"type": "http", "base_url": "https://erp.example", "auth": "bearer_env"}), vec!["token"]),
            (
                json!({"type": "http", "base_url": "https://erp.example", "auth": "basic_env", "username": "u"}),
                vec!["password"],
            ),
            (with(&database, json!({"type": "postgres"})), vec!["user", "password"]),
            (with(&database, json!({"type": "mysql"})), vec!["user", "password"]),
            (with(&database, json!({"type": "sqlserver"})), vec!["user", "password"]),
            (json!({"type": "kafka", "brokers": ["k.example"]}), vec![]),
            (json!({"type": "kafka", "brokers": ["k.example"], "sasl": "scram_sha_256"}), vec!["user", "password"]),
            (json!({"type": "nats", "servers": ["tls://n.example"]}), vec![]),
            (json!({"type": "nats", "servers": ["tls://n.example"], "auth": "token_env"}), vec!["token"]),
            (json!({"type": "nats", "servers": ["tls://n.example"], "auth": "user_env"}), vec!["user", "password"]),
            (json!({"type": "nats", "servers": ["tls://n.example"], "auth": "nkey_env"}), vec!["nkey"]),
            (
                json!({"type": "nats", "servers": ["tls://n.example"], "auth": "creds_file", "creds_file": "/n.creds"}),
                vec![],
            ),
            (json!({"type": "file", "directory": "data/exports/a"}), vec![]),
        ] {
            let typed: Map<String, Json> = secrets.iter().map(|s| (s.to_string(), json!(format!("the {s}")))).collect();
            let made =
                draft(with(&body, Json::Object(typed)), None).unwrap_or_else(|e| panic!("{body}: {}", e.message));
            let names: Vec<String> = secrets.iter().map(|s| variable("my-bus", s)).collect();
            assert_eq!(made.connection.variables(), names, "{body}");
            assert_eq!(made.typed.len(), secrets.len());
            assert!(!json!(made.settings).to_string().contains("the "), "no secret in the file: {:?}", made.settings);
            for secret in SECRETS.iter().filter(|s| !secrets.contains(s)) {
                let (loc, why) = refused(with(&body, json!({*secret: "x"})), None);
                // a login that is not complete is refused first
                assert!(loc[0] == "body" && (why.contains("without one") || why.contains("needs it")), "{body}: {why}");
            }
        }
        assert_eq!(variable("my-bus", "password"), "OPENTAG_CONN_MY_BUS_PASSWORD");
        let (loc, why) = refused(json!({"type": "nats", "servers": ["tls://n.example"], "auth": "token_env"}), None);
        assert_eq!((loc, why.as_str()), (json!(["body", "token"]), "token: this login needs it"));
    }

    #[test]
    fn a_body_cannot_name_a_variable_but_the_one_there_is() {
        let body = json!({"type": "mqtt", "host": "h", "username": "u"});
        let saved = cfg(with(&body, json!({"password_env": "HISTORIAN_PASSWORD"})));
        let named = |name: &str| with(&body, json!({"password_env": name}));
        for saved in [None, Some(&saved)] {
            let (loc, why) = refused(named("OPENTAG_API_TOKEN"), saved);
            assert_eq!(loc, json!(["body", "password_env"]));
            assert!(why.contains("does not take the name of a variable"), "{why}");
        }
        // the name it would get in the web UI is another name too
        refused(named("OPENTAG_CONN_MY_BUS_PASSWORD"), Some(&saved));
        refused(with(&body, json!({"user_env": "HISTORIAN_PASSWORD"})), Some(&saved));
        let kept = draft(named("HISTORIAN_PASSWORD"), Some(&saved)).unwrap();
        assert_eq!(kept.connection, saved);
        // another kind of connection has none of its names
        let http = json!({"type": "http", "base_url": "http://h", "auth": "basic_env", "username": "u",
                          "password_env": "HISTORIAN_PASSWORD"});
        assert_eq!(refused(http, Some(&saved)).0, json!(["body", "password_env"]));
    }

    #[test]
    fn a_secret_that_is_left_out_is_kept_until_one_is_typed_in_or_taken_away() {
        let body = json!({"type": "mqtt", "host": "h", "username": "u"});
        let saved = cfg(with(&body, json!({"password_env": "HISTORIAN_PASSWORD"})));
        let variables = |body: Json| {
            let made = draft(body, Some(&saved)).unwrap();
            made.connection.variables().into_iter().map(str::to_string).collect::<Vec<_>>()
        };
        assert_eq!(variables(body.clone()), ["HISTORIAN_PASSWORD"]);
        assert_eq!(variables(with(&body, json!({"password": ""}))), ["HISTORIAN_PASSWORD"], "an empty field of a form");
        assert_eq!(variables(with(&body, json!({"password": "new"}))), ["OPENTAG_CONN_MY_BUS_PASSWORD"]);
        let mut without = map(body.clone());
        without.insert("password".into(), Json::Null);
        assert!(variables(Json::Object(without)).is_empty());
        assert!(variables(with(&body, json!({"username": null}))).is_empty(), "it logs in without one now");
        for wrong in [json!(3), json!("two\nlines")] {
            assert_eq!(refused(with(&body, json!({"password": wrong})), Some(&saved)).0, json!(["body", "password"]));
        }
    }

    #[test]
    fn a_kept_secret_does_not_go_to_another_server_or_with_less_protection() {
        let mqtt = json!({"type": "mqtt", "host": "h", "port": 8883, "tls": true, "username": "u", "client_id": "c"});
        let sql = json!({"type": "mysql", "host": "h", "database": "d", "ca_file": "/etc/ca.pem"});
        let kafka = json!({"type": "kafka", "brokers": ["a", "b"], "tls": true, "sasl": "scram_sha_256"});
        let nats = json!({"type": "nats", "servers": ["tls://a"], "tls": true, "auth": "token_env"});
        let http = json!({"type": "http", "base_url": "https://a", "auth": "bearer_env"});
        for (body, moves, harmless) in [
            (
                mqtt,
                vec![json!({"host": "x"}), json!({"port": 1883}), json!({"port": null}), json!({"tls": false})],
                vec![json!({"client_id": "x"}), json!({"username": "x"})],
            ),
            (
                sql,
                vec![
                    json!({"host": "x"}),
                    json!({"port": 3307}),
                    json!({"ca_file": "/tmp/other.pem"}),
                    json!({"ca_file": null}),
                    json!({"ca_file": null, "trust_server_certificate": true}),
                    json!({"ca_file": null, "tls": false}),
                ],
                vec![json!({"port": 3306}), json!({"database": "x"}), json!({"statement_timeout_ms": 500})],
            ),
            (
                kafka,
                vec![
                    json!({"brokers": ["a", "x"]}),
                    json!({"brokers": ["a"]}),
                    json!({"tls": false}),
                    json!({"ca_file": "/x"}),
                    json!({"sasl": "plain"}),
                ],
                vec![json!({"sasl": "scram_sha_512"}), json!({"timeout_ms": 500})],
            ),
            (
                nats,
                vec![json!({"servers": ["tls://x"]}), json!({"tls": null}), json!({"trust_server_certificate": true})],
                vec![json!({"timeout_ms": 500}), json!({"certificate": "/a.pem", "private_key": "/a.key"})],
            ),
            (
                http,
                vec![
                    json!({"base_url": "https://x"}),
                    json!({"base_url": "http://a"}),
                    json!({"ca_file": "/x"}),
                    json!({"trust_server_certificate": true}),
                ],
                vec![json!({"timeout_ms": 500}), json!({"certificate": "/a.pem", "private_key": "/a.key"})],
            ),
        ] {
            let mut saved = map(body.clone());
            for (secret, _) in logins(&map(body.clone())) {
                // one of the environment and not of the web UI: the rule is the same
                saved.insert(format!("{secret}_env"), json!("SET_BY_THE_ADMIN"));
            }
            let saved = cfg(Json::Object(saved));
            for change in moves {
                let body = with(&body, change.clone());
                let failure = draft(body.clone(), Some(&saved)).err().unwrap_or_else(|| panic!("{change} is taken"));
                assert!(failure.message.contains(" again"), "{change}: {}", failure.message);
                let kept: Vec<_> = saved.secrets().into_iter().filter(|(_, name)| name.is_some()).collect();
                assert_eq!(failure.errors.len(), kept.len(), "one for every secret to type in: {}", failure.message);
                // with new secrets the connection may go anywhere
                let typed: Map<String, Json> = kept.iter().map(|(s, _)| (s.to_string(), json!("new"))).collect();
                draft(with(&body, Json::Object(typed)), Some(&saved)).unwrap_or_else(|e| panic!("{}", e.message));
            }
            for change in harmless {
                let made = draft(with(&body, change.clone()), Some(&saved));
                made.unwrap_or_else(|e| panic!("{change}: {}", e.message));
            }
        }
        // more protection is no reason to ask
        let plain = json!({"type": "mysql", "host": "h", "database": "d", "trust_server_certificate": true});
        let saved = cfg(with(&plain, json!({"user_env": "U", "password_env": "P"})));
        assert!(draft(with(&plain, json!({"trust_server_certificate": null})), Some(&saved)).is_ok());
        let open = cfg(json!({"type": "mqtt", "host": "h", "username": "u", "password_env": "P"}));
        assert!(draft(json!({"type": "mqtt", "host": "h", "username": "u", "tls": true}), Some(&open)).is_ok());
        // only the one that is kept is asked for
        let (loc, why) = refused(with(&plain, json!({"host": "x", "password": "new"})), Some(&saved));
        assert_eq!(loc, json!(["body", "user"]));
        assert!(why.starts_with("type the user name again: host has changed") && !why.contains("password"), "{why}");
        // and none is asked for where there is none
        let anonymous = cfg(json!({"type": "mqtt", "host": "h"}));
        assert!(draft(json!({"type": "mqtt", "host": "x"}), Some(&anonymous)).is_ok());
    }

    #[test]
    fn a_file_connection_stays_below_the_folders_of_the_node_or_where_it_is() {
        let file = |directory: &str| json!({"type": "file", "directory": directory});
        assert!(draft(file("data/exports/erp"), None).is_ok());
        for outside in ["/etc", "data/exports/../../src", "data"] {
            let (loc, why) = refused(file(outside), None);
            assert_eq!(loc, json!(["body", "directory"]));
            assert!(why.contains("allows for file connections: data/exports"), "{why}");
        }
        let by_hand = cfg(file("/srv/exports"));
        assert!(draft(file("/srv/exports"), Some(&by_hand)).is_ok(), "it is kept as it is");
        refused(file("/srv/exports/sub"), Some(&by_hand));
        assert!(draft(file("data/exports"), Some(&by_hand)).is_ok());
    }

    /// Windows logs in to the server of such a path with the account of the engine, whoever chose the server.
    #[cfg(windows)]
    #[test]
    fn a_ca_file_of_another_computer_is_refused_unless_it_is_there_already() {
        let body = |file: &str| json!({"type": "mysql", "host": "h", "database": "d", "ca_file": file, "user": "u", "password": "p"});
        let mut by_hand = map(body(r"\\files\ca.pem"));
        by_hand.retain(|key, _| key != "user" && key != "password");
        by_hand.insert("user_env".into(), json!("U"));
        let by_hand = cfg(Json::Object(by_hand));
        assert_eq!(refused(body(r"\\files\ca.pem"), None).0, json!(["body", "ca_file"]));
        assert_eq!(refused(body(r"\\other\ca.pem"), Some(&by_hand)).0, json!(["body", "ca_file"]));
        assert!(draft(body(r"\\files\new.pem"), Some(&by_hand)).is_ok() && draft(body(r"C:\ca.pem"), None).is_ok());
    }

    #[test]
    fn a_refusal_names_the_field_of_the_body() {
        for (body, loc) in [
            (json!({"type": "mqtt", "host": "mqtts://h"}), json!(["body", "host"])),
            (json!({"type": "mqtt", "host": "h", "port": 0}), json!(["body", "port"])),
            (json!({"type": "kafka", "brokers": ["a", "http://b"]}), json!(["body", "brokers"])),
            (json!({"type": "ftp", "host": "h"}), json!(["body", "type"])),
            (json!({"type": "mqtt", "host": "h", "bogus": 1}), json!(["body"])),
            (json!({"host": "h"}), json!(["body"])),
        ] {
            let (at, why) = refused(body.clone(), None);
            assert_eq!(at, loc, "{body}: {why}");
            assert!(!why.contains("connections."), "{why}");
        }
    }
}
