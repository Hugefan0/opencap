//! First-login setup from the web UI: the first account and the MQTT broker settings (RFC 0005).
//!
//! Secrets never go into `node.yaml`, which keeps only the NAMES of environment variables. The setup writes the
//! values to `opentag.ui.env` next to it ([`ui_env`](super::ui_env)).

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use serde_json::{json, Value as Json};

use super::audit::{Actor, Change};
use super::loader::{load_node, NODE_FILE};
use super::models::{MqttCfg, PollerConfig};
use super::node_text;
use super::store::{self, Document, Note as Reason, Saved, Version};
use super::ui_env::{self, UiEnv, UI_ENV_FILE};
use crate::accounts::{Account, Accounts, Edited, Note, Record, Refused};
use crate::secrets;

/// The password variable written when `node.yaml` names none.
const DEFAULT_PASSWORD_ENV: &str = "OPENTAG_MQTT_PASSWORD";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupError {
    /// What was asked is not acceptable (400).
    Invalid(String),
    /// The files could not be written (500).
    Io(String),
    /// The account could not be made.
    Refused(Refused),
}

/// The broker settings the setup page sets. `None` leaves a field as `node.yaml` has it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MqttSetup {
    pub host: Option<String>,
    pub port: Option<i64>,
    pub tls: Option<bool>,
    /// `Some("")` clears the user name.
    pub username: Option<String>,
    /// `Some("")` or `None` keeps the stored password; a value replaces it.
    pub password: Option<String>,
    pub topic_prefix: Option<String>,
}

/// The first login: the first account of the node, which is an admin, and the broker.
#[derive(Clone)]
pub struct FirstLogin {
    pub name: String,
    pub password: String,
    pub mqtt: Option<MqttSetup>,
}

#[derive(Debug, Clone)]
pub struct FirstLoginDone {
    /// The account, to sign it in.
    pub account: Account,
    /// The MQTT connection settings changed: the broker link is built at start, so the engine must be restarted.
    pub mqtt_restart_needed: bool,
    pub notes: Vec<Note>,
}

/// What the setup page shows: the broker settings now in `node.yaml`, never a secret.
pub fn current(dir: &Path) -> Result<Json, String> {
    let node = load_node(dir).map_err(|e| e.to_string())?;
    let m = &node.mqtt;
    let stored = ui_env::stored(dir).unwrap_or_default();
    let password_set = m.password_env.as_deref().is_some_and(|name| {
        secrets::of_environment(name).is_some() || stored.get(name).is_some_and(|value| !value.is_empty())
    });
    Ok(json!({
        "host": m.host, "port": m.port, "tls": m.tls, "username": m.username,
        "topic_prefix": m.topic_prefix, "password_set": password_set,
    }))
}

/// Make the first account and write the settings of the broker: both or neither. `record` puts it into the audit log. It hashes a
/// password, so it takes long.
pub fn first_login(
    dir: &Path,
    accounts: &Accounts,
    asked: &FirstLogin,
    via: &str,
    record: Record<'_>,
) -> Result<FirstLoginDone, SetupError> {
    let planned = match &asked.mqtt {
        Some(mqtt) => plan_mqtt(dir, &load(dir)?, mqtt)?,
        None => Planned::default(),
    };
    // written when nobody else can change the accounts and the new file of the accounts is ready to be put in its place
    let written = RefCell::new(None);
    let not_written = RefCell::new(None);
    let write_and_record = |actor: &Actor, change: &Change| {
        let done = planned.write(dir, actor).map_err(|e| {
            *not_written.borrow_mut() = Some(e);
            String::new()
        })?;
        let files = done.files.iter().map(|file| file.display().to_string()).collect();
        *written.borrow_mut() = Some(done);
        record(actor, &Change { files: Some(files), ..change.clone() })
    };
    let made = accounts.first_login(&asked.name, &asked.password, via, &write_and_record);
    match made {
        Ok(Edited { account: Some(account), notes, .. }) => {
            Ok(FirstLoginDone { account, mqtt_restart_needed: planned.restart, notes })
        }
        Ok(_) => Err(SetupError::Io("the new account is gone already".into())),
        Err(refused) => {
            if let Some(written) = written.take() {
                written.undo();
            }
            Err(not_written.take().unwrap_or(SetupError::Refused(refused)))
        }
    }
}

fn load(dir: &Path) -> Result<PollerConfig, SetupError> {
    load_node(dir).map_err(|e| SetupError::Invalid(e.to_string()))
}

/// What to write, all of it checked.
#[derive(Default)]
struct Planned {
    /// For `opentag.ui.env`.
    env: Vec<(String, String)>,
    /// The new settings of the node, and the version they were made of.
    node: Option<String>,
    on: Option<Version>,
    restart: bool,
}

/// What was written, and what was there before.
struct Written<'a> {
    files: Vec<PathBuf>,
    /// `None`: nothing was written into it.
    env: Option<UiEnv<'a>>,
    node: Option<Saved>,
}

/// The new `mqtt:` block, validated as the engine will load it.
fn plan_mqtt(dir: &Path, node: &PollerConfig, m: &MqttSetup) -> Result<Planned, SetupError> {
    let mut env = Vec::new();
    let on = store::current(dir).ok();
    let old_text = store::node_text(dir).unwrap_or_default();
    let mut block = node_text::block(&old_text, "mqtt").map_err(SetupError::Invalid)?;
    let set = |block: &mut serde_json::Map<String, Json>, key: &str, v: Json| {
        block.insert(key.to_string(), v);
    };
    if let Some(h) = &m.host {
        let h = h.trim();
        if h.is_empty() || h.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(SetupError::Invalid("the broker host must be a name or an address".into()));
        }
        set(&mut block, "host", json!(h));
    }
    if let Some(p) = m.port {
        if !(1..=65535).contains(&p) {
            return Err(SetupError::Invalid(format!("the broker port {p} is not between 1 and 65535")));
        }
        set(&mut block, "port", json!(p));
    }
    if let Some(t) = m.tls {
        set(&mut block, "tls", json!(t));
    }
    if let Some(u) = &m.username {
        if u.is_empty() {
            block.remove("username");
        } else {
            set(&mut block, "username", json!(u));
        }
    }
    if let Some(t) = &m.topic_prefix {
        set(&mut block, "topic_prefix", json!(t.trim()));
    }
    if let Some(pw) = m.password.as_deref().filter(|p| !p.is_empty()) {
        let name = node.mqtt.password_env.clone().unwrap_or_else(|| DEFAULT_PASSWORD_ENV.to_string());
        set(&mut block, "password_env", json!(name));
        ui_env::check(&name, pw).map_err(SetupError::Invalid)?; // refused before anything is written
        env.push((name, pw.to_string()));
    }
    let new_text = node_text::with_block(&old_text, "mqtt", &block).map_err(SetupError::Invalid)?;
    let cfg: MqttCfg =
        serde_json::from_value(Json::Object(block)).map_err(|e| SetupError::Invalid(format!("mqtt: {e}")))?;
    cfg.validate().map_err(|e| SetupError::Invalid(format!("mqtt: {e}")))?;
    let restart = cfg != node.mqtt || !env.is_empty();
    Ok(Planned { env, node: Some(new_text), on, restart })
}

impl Planned {
    /// All of it or nothing: the env file first, then the settings of the node.
    fn write<'a>(&self, dir: &'a Path, actor: &Actor) -> Result<Written<'a>, SetupError> {
        let mut written = Written { files: Vec::new(), env: None, node: None };
        if !self.env.is_empty() {
            let mut env = UiEnv::read(dir).map_err(|e| SetupError::Io(format!("cannot read {UI_ENV_FILE}: {e}")))?;
            for (name, value) in &self.env {
                env.set(name, value).map_err(SetupError::Invalid)?;
            }
            env.write().map_err(|e| SetupError::Io(format!("cannot write {UI_ENV_FILE}: {e}")))?;
            written.files.push(dir.join(UI_ENV_FILE));
            written.env = Some(env);
        }
        if let Some(text) = &self.node {
            let note = Reason { actor, action: "setup.mqtt", target: "mqtt" };
            match store::save(dir, vec![Document::Node(text)], self.on.as_ref(), &note) {
                Ok(saved) => written.node = Some(saved),
                Err(e) => {
                    written.undo();
                    return Err(SetupError::Io(format!("cannot write the settings: {e}")));
                }
            }
            written.files.push(PathBuf::from(NODE_FILE));
        }
        Ok(written)
    }
}

impl Written<'_> {
    fn undo(&self) {
        if let Some(env) = &self.env {
            env.undo();
        }
        if let Some(node) = &self.node {
            let _ = node.undo();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::config::ui_env::parse_env;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("opentag-setup-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    const NODE: &str = "# my node\ninstance: t1\n\nmqtt:\n  host: localhost\n  port: 1883\n  qos: 0\n\n# the api\napi:\n  port: 8080\n";

    /// The first login of a node in `dir`, whose audit log works or does not.
    fn login(dir: &Path, name: &str, mqtt: MqttSetup, audit: Result<(), String>) -> Result<FirstLoginDone, SetupError> {
        use crate::accounts::{Cost, Place};
        let accounts = Accounts::open(Place::new(dir, None), Default::default(), Cost::FOR_TESTS);
        let asked = FirstLogin { name: name.into(), password: "a good password".into(), mqtt: Some(mqtt) };
        first_login(dir, &accounts, &asked, "ui", &|actor, change| {
            assert_eq!((change.action.as_str(), actor.who.as_str()), ("user.create", "setup"));
            assert_eq!(change.files.as_ref().map(Vec::len), Some(2), "it names what it wrote");
            audit.clone()
        })
    }

    #[test]
    fn the_first_login_makes_an_admin_and_writes_the_env_file_and_only_the_mqtt_block() {
        let d = dir("first");
        fs::write(d.join("node.yaml"), NODE).unwrap();
        let mqtt = MqttSetup {
            host: Some("broker.example".into()),
            port: Some(8883),
            tls: Some(true),
            username: Some("opentag".into()),
            password: Some("p w#d".into()),
            topic_prefix: None,
        };
        let done = login(&d, "anna", mqtt.clone(), Ok(())).unwrap();
        assert!(done.mqtt_restart_needed && done.account.name == "anna" && !done.account.change_password);
        assert!(d.join("users.json").exists());
        let env = fs::read_to_string(d.join(UI_ENV_FILE)).unwrap();
        assert_eq!(parse_env(&env), [("OPENTAG_MQTT_PASSWORD".to_string(), "p w#d".to_string())], "no login is in it");
        let node = crate::config::store::text(&d, "node.yaml").unwrap();
        assert!(node.contains("# my node") && node.contains("# the api") && node.contains("instance: t1"), "{node}");
        assert!(!node.contains("p w#d") && !node.contains("good password"), "{node}");
        let loaded = load_node(&d).unwrap();
        assert_eq!(
            (loaded.mqtt.host.as_str(), loaded.mqtt.port, loaded.mqtt.tls, loaded.mqtt.qos),
            ("broker.example", 8883, true, 0)
        );
        assert_eq!(loaded.mqtt.username.as_deref(), Some("opentag"));
        assert_eq!(loaded.api.port, 8080);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(d.join(UI_ENV_FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(current(&d).unwrap()["password_set"], true);

        let again = login(&d, "eve", mqtt, Ok(())).unwrap_err();
        assert_eq!(again, SetupError::Refused(Refused::NotTheFirst));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_first_login_that_fails_leaves_everything_as_it_was() {
        let d = dir("first-fails");
        let mqtt = || MqttSetup {
            host: Some("broker.example".into()),
            password: Some("of the broker".into()),
            ..Default::default()
        };
        for old_env in [None, Some("OTHER=x\n")] {
            fs::write(d.join("node.yaml"), NODE).unwrap();
            if let Some(old) = old_env {
                fs::write(d.join(UI_ENV_FILE), old).unwrap();
            }
            let refused = [
                login(&d, "anna", mqtt(), Err("the disk is full".into())).unwrap_err(),
                login(&d, "setup", mqtt(), Ok(())).unwrap_err(),
                login(&d, "anna", MqttSetup { port: Some(0), ..mqtt() }, Ok(())).unwrap_err(),
                login(&d, "anna", MqttSetup { password: Some("a\nb".into()), ..mqtt() }, Ok(())).unwrap_err(),
            ];
            assert_eq!(refused[0], SetupError::Refused(Refused::NotRecorded("the disk is full".into())));
            assert!(matches!(refused[1], SetupError::Refused(Refused::BadName(_))), "{refused:?}");
            assert!(matches!(refused[2..], [SetupError::Invalid(_), SetupError::Invalid(_)]), "{refused:?}");
            assert_eq!(crate::config::store::text(&d, "node.yaml").unwrap(), NODE);
            assert_eq!(fs::read_to_string(d.join(UI_ENV_FILE)).ok().as_deref(), old_env);
            assert!(!d.join("users.json").exists());
        }
        fs::create_dir_all(d.join(format!(".{UI_ENV_FILE}.tmp/something"))).unwrap();
        let refused = login(&d, "anna", mqtt(), Ok(())).unwrap_err();
        assert!(matches!(&refused, SetupError::Io(why) if why.contains(UI_ENV_FILE)), "{refused:?}");
        assert!(!d.join("users.json").exists());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_refused_value_writes_nothing() {
        let d = dir("refuse");
        fs::write(d.join("node.yaml"), NODE).unwrap();
        for mqtt in [
            MqttSetup { port: Some(70000), ..Default::default() },
            MqttSetup { host: Some("a b".into()), ..Default::default() },
            MqttSetup { topic_prefix: Some("a/#".into()), ..Default::default() },
        ] {
            let mqtt = MqttSetup { password: Some("p w#d".into()), ..mqtt };
            assert!(matches!(login(&d, "anna", mqtt, Ok(())), Err(SetupError::Invalid(_))));
        }
        assert!(!d.join(UI_ENV_FILE).exists() && !d.join("users.json").exists());
        assert_eq!(crate::config::store::text(&d, "node.yaml").unwrap(), NODE);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_second_password_of_the_broker_replaces_its_line() {
        let d = dir("twice");
        fs::write(d.join("node.yaml"), NODE).unwrap();
        for password in ["the first", "the second"] {
            let mqtt = MqttSetup { password: Some(password.into()), ..Default::default() };
            plan_mqtt(&d, &load(&d).unwrap(), &mqtt).unwrap().write(&d, &store::system("test")).unwrap();
        }
        let env = fs::read_to_string(d.join(UI_ENV_FILE)).unwrap();
        assert_eq!(parse_env(&env), [("OPENTAG_MQTT_PASSWORD".to_string(), "the second".to_string())]);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_node_without_an_mqtt_block_gets_one_and_an_empty_username_clears_it() {
        let d = dir("add");
        fs::write(d.join("node.yaml"), "instance: t1\n").unwrap();
        let set = |mqtt: MqttSetup| {
            plan_mqtt(&d, &load(&d).unwrap(), &mqtt).unwrap().write(&d, &store::system("test")).unwrap()
        };
        set(MqttSetup { host: Some("192.0.2.5".into()), username: Some("u".into()), ..Default::default() });
        assert_eq!(load_node(&d).unwrap().mqtt.username.as_deref(), Some("u"));
        set(MqttSetup { username: Some(String::new()), ..Default::default() });
        let n = load_node(&d).unwrap();
        assert_eq!((n.mqtt.host.as_str(), n.mqtt.username), ("192.0.2.5", None));
        fs::remove_dir_all(&d).unwrap();
    }
}
