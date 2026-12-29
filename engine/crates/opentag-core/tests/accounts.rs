//! The accounts of a node over real files: what the engine and the command line do to `users.json` one after the other and at the
//! same time, and what is left when a file cannot be read or written. The rules themselves are tested where they are written, in
//! `src/accounts/`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use opentag_core::accounts::{
    tokens_left, Account, Accounts, By, Cost, Edited, NewAccount, Note, Patch, Place, Refused, ADMIN_PASSWORD_ENV,
};
use opentag_core::config::audit::{Actor, AuditLog, Change};
use opentag_core::config::loader::load_node;
use opentag_core::config::ui_env::UI_ENV_FILE;
use opentag_core::config::{ApiCfg, ManageUsers, Role};
use opentag_core::time::Timestamp;
use opentag_shared::lock::FileLock;
use serde_json::{json, Value as Json};

const CLI: By<'static> = By::CommandLine { user: "root", now: Timestamp::UNIX_EPOCH };
const DESKTOP: By<'static> = By::Desktop { via: "ui" };

/// A configuration folder of the test's own, and what was written to the audit log for it.
struct Node {
    dir: PathBuf,
    audit: RefCell<Vec<String>>,
    audit_fails: RefCell<bool>,
}

impl Node {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("opentag-accounts-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("node.yaml"), "instance: plant-1\n").unwrap();
        Self { dir, audit: RefCell::default(), audit_fails: RefCell::new(false) }
    }

    fn open_as(&self, manage: ManageUsers) -> Accounts {
        Accounts::open(Place::new(&self.dir, None).with_lock_wait(Duration::ZERO), manage, Cost::FOR_TESTS)
    }

    /// The accounts as a process that has just begun has them.
    fn open(&self) -> Accounts {
        self.open_as(ManageUsers::Api)
    }

    fn record(&self, actor: &Actor, change: &Change) -> Result<(), String> {
        if *self.audit_fails.borrow() {
            return Err("the disk is full".into());
        }
        let line = format!("{} {} by {} via {}", change.action, change.target, actor.who, actor.via);
        self.audit.borrow_mut().push(line);
        Ok(())
    }

    /// What was written to the audit log since the last time.
    fn audited(&self) -> Vec<String> {
        self.audit.take()
    }

    fn start(&self, accounts: &Accounts, api: &ApiCfg, env: &[(&str, &str)]) -> String {
        let env = |name: &str| env.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string());
        texts(&accounts.start(api, &env, &|a, c| self.record(a, c)))
    }

    /// The names of what changed.
    fn refresh(&self, accounts: &Accounts) -> Vec<String> {
        accounts.refresh(&|a, c| self.record(a, c)).changed
    }

    fn add(&self, accounts: &Accounts, by: &By, name: &str, role: Role) -> Result<Edited, Refused> {
        let new = NewAccount { name: name.into(), role, password: password_of(name), change_password: Some(false) };
        accounts.create(by, &new, &|a, c| self.record(a, c))
    }

    fn change(&self, accounts: &Accounts, by: &By, name: &str, patch: Patch) -> Result<Edited, Refused> {
        accounts.change(by, name, &patch, &|a, c| self.record(a, c))
    }

    fn delete(&self, accounts: &Accounts, by: &By, name: &str) -> Result<Edited, Refused> {
        accounts.delete(by, name, &|a, c| self.record(a, c))
    }

    fn file(&self) -> PathBuf {
        self.dir.join("users.json")
    }

    fn text(&self) -> String {
        fs::read_to_string(self.file()).unwrap()
    }

    /// Nothing can be written here from now on, as in a container whose configuration is mounted read-only. The tests may run as
    /// root, whom no mode keeps out, so there is a folder where the lock should be.
    fn make_read_only(&self) {
        let _ = fs::remove_file(self.dir.join("users.json.lock"));
        fs::create_dir(self.dir.join("users.json.lock")).unwrap();
    }

    fn make_writable(&self) {
        fs::remove_dir(self.dir.join("users.json.lock")).unwrap();
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn password_of(name: &str) -> String {
    format!("the password of {name}")
}

fn names(accounts: &Accounts) -> Vec<String> {
    accounts.list().into_iter().map(|a| a.name).collect()
}

fn texts(notes: &[Note]) -> String {
    notes.iter().map(|n| n.text.clone() + "\n").collect()
}

fn api(value: serde_json::Value) -> ApiCfg {
    serde_json::from_value(value).unwrap()
}

/// A `node.yaml` that says nothing of tokens. `OPENTAG_API_TOKEN` is the variable of one all the same.
fn no_tokens() -> ApiCfg {
    api(json!({}))
}

fn role(role: Role) -> Patch {
    Patch { role: Some(role), ..Patch::default() }
}

fn disabled() -> Patch {
    Patch { enabled: Some(false), ..Patch::default() }
}

fn password(new: &str) -> Patch {
    Patch { password: Some(new.into()), ..Patch::default() }
}

fn signed_in(who: &Account) -> By<'_> {
    By::Account { who, via: "api", signed_in: &|| true }
}

#[test]
fn a_change_is_in_the_file_and_in_the_audit_log_and_in_force_at_once() {
    let node = Node::new("change");
    let engine = node.open();
    assert!(engine.offers_first_login() && engine.overview().accounts == 0);
    let first = engine.first_login("Anna", "a good password", "ui", &|a, c| node.record(a, c)).unwrap();
    let anna = first.account.unwrap();
    assert!(anna.role == Role::Admin && !anna.change_password && !engine.offers_first_login());
    let again = engine.first_login("eve", "a good password", "ui", &|a, c| node.record(a, c));
    assert_eq!(again.unwrap_err(), Refused::NotTheFirst);

    let me = signed_in(&anna);
    node.add(&engine, &me, "ben", Role::Viewer).unwrap();
    node.change(&engine, &me, "BEN", role(Role::Operator)).unwrap();
    assert!(!node.change(&engine, &me, "ben", role(Role::Operator)).unwrap().is_changed);
    node.change(&engine, &me, "ben", password("another password")).unwrap();
    assert_eq!(names(&engine), ["Anna", "ben"]);
    assert_eq!(names(&node.open()), ["Anna", "ben"], "another process reads the same");
    assert!(node.open().check("ben", "another password").is_some_and(|ben| ben.change_password));
    node.delete(&engine, &me, "ben").unwrap();
    assert_eq!((names(&engine), names(&node.open())), (vec!["Anna".to_string()], vec!["Anna".to_string()]));
    assert_eq!(
        node.audited(),
        [
            "user.create Anna by setup via ui",
            "user.create ben by Anna via api",
            "user.change ben by Anna via api",
            "user.password ben by Anna via api",
            "user.delete ben by Anna via api",
        ]
    );
    assert!(!node.text().contains("good password"));
}

#[cfg(unix)]
#[test]
fn nobody_else_on_the_computer_reads_the_file() {
    use std::os::unix::fs::PermissionsExt;
    let node = Node::new("private");
    node.add(&node.open(), &CLI, "anna", Role::Admin).unwrap();
    for file in ["users.json", "users.json.lock"] {
        assert_eq!(fs::metadata(node.dir.join(file)).unwrap().permissions().mode() & 0o777, 0o600, "{file}");
    }
    assert!(!node.dir.join(".users.json.tmp").exists());
}

#[test]
fn a_password_opens_the_account_it_belongs_to_and_no_disabled_one() {
    let node = Node::new("check");
    let engine = node.open();
    node.add(&engine, &CLI, "Anna", Role::Admin).unwrap();
    node.add(&engine, &CLI, "ben", Role::Viewer).unwrap();
    assert_eq!(
        engine.check("aNNA", "the password of Anna").unwrap().name,
        "Anna",
        "as it is stored, not as it was typed"
    );
    for (name, password) in [("Anna", "the password of ben"), ("zoe", "the password of zoe"), ("", ""), ("Anna", "")] {
        assert!(engine.check(name, password).is_none(), "{name} {password}");
    }
    node.change(&engine, &CLI, "ben", disabled()).unwrap();
    assert!(engine.check("ben", "the password of ben").is_none());
}

/// The fastest of three, because the machine may be busy. Without a hash the answer would be there in a thousandth of the time.
#[test]
fn the_time_a_check_takes_does_not_tell_whether_there_is_such_an_account() {
    let node = Node::new("time");
    let engine = Accounts::open(Place::new(&node.dir, None), ManageUsers::Api, Cost::STANDARD);
    node.add(&engine, &CLI, "anna", Role::Admin).unwrap();
    node.add(&engine, &CLI, "ben", Role::Viewer).unwrap();
    node.change(&engine, &CLI, "ben", disabled()).unwrap();
    let once = |name: &str| {
        let begun = Instant::now();
        assert!(engine.check(name, "a wrong password").is_none());
        begun.elapsed()
    };
    // the fastest of each, in turns until it shows, because the machine may be busy
    for name in ["ben", "nobody"] {
        let (mut of_anna, mut of_name) = (once("anna"), once(name));
        for _ in 0..30 {
            if 4 * of_name > of_anna {
                break;
            }
            of_anna = of_anna.min(once("anna"));
            of_name = of_name.min(once(name));
        }
        assert!(4 * of_name > of_anna, "{name}: {of_name:?}, a wrong password: {of_anna:?}");
    }
}

#[test]
fn a_name_or_a_password_that_breaks_the_rules_is_refused_before_anything_is_written() {
    let node = Node::new("rules");
    let engine = node.open();
    let create = |name: &str, password: &str| {
        let new = NewAccount { name: name.into(), role: Role::Admin, password: password.into(), change_password: None };
        engine.create(&CLI, &new, &|a, c| node.record(a, c)).unwrap_err()
    };
    assert!(matches!(create("system", "a good password"), Refused::BadName(_)));
    assert!(matches!(create("anna", "short"), Refused::BadPassword(_)));
    assert!(matches!(create("anna.example", "Anna.Example"), Refused::BadPassword(_)));
    assert!(!node.file().exists() && !node.dir.join("users.json.lock").exists());

    node.add(&engine, &CLI, "anna.example", Role::Admin).unwrap();
    for bad in ["short", "anna.EXAMPLE", "the password of anna.example"] {
        let refused = node.change(&engine, &CLI, "ANNA.example", password(bad)).unwrap_err();
        assert!(matches!(refused, Refused::BadPassword(_)), "{bad}: {refused}");
    }
    assert!(engine.check("anna.example", "the password of anna.example").is_some());
}

/// The rule holds for the password the account has when it is changed, not for the one it had when somebody began to type.
#[test]
fn the_password_that_somebody_else_has_just_set_is_the_one_that_must_differ() {
    let node = Node::new("just-set");
    let engine = node.open();
    node.add(&engine, &CLI, "anna", Role::Admin).unwrap();
    node.change(&node.open(), &CLI, "anna", password("set meanwhile")).unwrap();
    let refused = node.change(&engine, &CLI, "anna", password("set meanwhile")).unwrap_err();
    assert!(matches!(refused, Refused::BadPassword(_)), "{refused}");
    node.change(&engine, &CLI, "anna", password("the password of anna")).unwrap();
}

#[test]
fn somebody_changes_their_own_password_and_goes_on_while_everybody_else_with_it_does_not() {
    let node = Node::new("own");
    let engine = node.open();
    node.add(&engine, &CLI, "anna", Role::Admin).unwrap();
    let olga = node.add(&engine, &CLI, "olga", Role::Operator).unwrap().account.unwrap();
    let to_change = Patch { change_password: Some(true), ..Patch::default() };
    let olga_must = node.change(&engine, &CLI, "olga", to_change).unwrap().account.unwrap();
    assert!(engine.is_current(&olga_must) && !engine.is_current(&olga));
    node.refresh(&engine);
    node.audited();

    let own = |who: &Account, current: &str, new: &str| {
        engine.change_own_password(&signed_in(who), current, new, &|a, c| node.record(a, c))
    };
    let current = "the password of olga";
    assert_eq!(own(&olga_must, "a wrong one", "a new password").unwrap_err(), Refused::WrongCurrent);
    for bad in ["short", current, "with a\ttab in it"] {
        assert!(matches!(own(&olga_must, current, bad), Err(Refused::BadPassword(_))), "{bad}");
    }
    assert_eq!(own(&olga, current, "a new password").unwrap_err(), Refused::SignedOut, "she was let in as another one");
    let now = own(&olga_must, current, "a new password").unwrap().account.unwrap();
    assert!(!now.change_password && engine.is_current(&now) && !engine.is_current(&olga_must));
    assert!(engine.check("olga", "a new password").is_some() && engine.check("olga", current).is_none());
    assert_eq!(node.audited(), ["user.password olga by olga via api"]);
    assert_eq!(node.refresh(&engine), [""; 0], "whoever changed it knows");

    let desktop = engine.change_own_password(&DESKTOP, current, "a new password", &|a, c| node.record(a, c));
    assert_eq!(desktop.unwrap_err(), Refused::OwnAccount);
}

#[test]
fn a_session_that_ends_while_the_change_waits_changes_nothing() {
    let node = Node::new("ended");
    let engine = node.open();
    let anna = node.add(&engine, &CLI, "anna", Role::Admin).unwrap().account.unwrap();
    let asked = RefCell::new(0);
    let ends = || asked.replace_with(|n| *n + 1) == 0; // there at the first look, gone at the one under the lock
    let me = By::Account { who: &anna, via: "api", signed_in: &ends };
    assert_eq!(node.add(&engine, &me, "eve", Role::Admin).unwrap_err(), Refused::SignedOut);
    assert_eq!(names(&engine), ["anna"]);

    // her account became another one on the command line, and the engine has not looked at the file yet
    node.add(&node.open(), &CLI, "carl", Role::Admin).unwrap();
    node.change(&node.open(), &CLI, "anna", role(Role::Viewer)).unwrap();
    assert_eq!(node.add(&engine, &signed_in(&anna), "eve", Role::Admin).unwrap_err(), Refused::SignedOut);
    let own = engine
        .change_own_password(&signed_in(&anna), &password_of("anna"), "a new password", &|a, c| node.record(a, c));
    assert_eq!(own.unwrap_err(), Refused::SignedOut);
    assert_eq!(names(&node.open()), ["anna", "carl"]);
}

#[test]
fn many_writers_at_once_lose_no_change() {
    let node = Node::new("writers");
    let open = || {
        let place = Place::new(&node.dir, None).with_lock_wait(Duration::from_secs(60));
        Accounts::open(place, ManageUsers::Api, Cost::FOR_TESTS)
    };
    let create = |accounts: &Accounts, name: String| {
        let new = NewAccount { name, role: Role::Admin, password: "a good password".into(), change_password: None };
        accounts.create(&CLI, &new, &|_, _| Ok(())).unwrap();
    };
    let (shared, open, create) = (open(), &open, &create);
    std::thread::scope(|scope| {
        for writer in 0..8 {
            let shared = &shared;
            scope.spawn(move || {
                // half of them are threads of the engine, the others other processes: each has its own picture of the file
                let own = (writer % 2 == 0).then(open);
                for n in 0..10 {
                    create(own.as_ref().unwrap_or(shared), format!("w{writer}-{n}"));
                }
            });
        }
    });
    assert_eq!(names(&open()).len(), 80);
    shared.refresh(&|_, _| Ok(()));
    assert_eq!(names(&shared).len(), 80);
}

#[test]
fn while_somebody_else_holds_the_lock_a_change_is_refused_and_a_look_at_the_file_is_not_held_up() {
    let node = Node::new("locked");
    let engine = node.open();
    node.add(&engine, &DESKTOP, "anna", Role::Admin).unwrap();
    let before = node.text();
    let lock = node.dir.join("users.json.lock");
    let held = FileLock::take(&lock).unwrap().unwrap();
    let refused = node.add(&engine, &DESKTOP, "ben", Role::Viewer).unwrap_err();
    assert_eq!(refused, Refused::Busy(lock.display().to_string()));
    assert_eq!((node.text(), refused.reason()), (before, Some("accounts_read_only")));
    assert!(node.refresh(&engine).is_empty() && engine.why_fixed().is_none());
    drop(held);
    node.add(&engine, &DESKTOP, "ben", Role::Viewer).unwrap();
}

#[test]
fn a_file_that_cannot_be_understood_lets_nobody_in_and_is_left_as_it_is() {
    let node = Node::new("broken");
    let engine = node.open();
    let anna = node.add(&engine, &DESKTOP, "anna", Role::Admin).unwrap().account.unwrap();
    let good = node.text();
    for (bad, why) in [
        ("", "the end is missing"),
        (&good[..good.len() / 2], "cannot understand"),
        (r#"{"version": 4, "people": []}"#, "a newer version of OpenTag"),
    ] {
        fs::write(node.file(), bad).unwrap();
        fs::remove_file(node.dir.join("users.json.lock")).unwrap_or_default();
        for engine in [&engine, &node.open()] {
            node.refresh(engine);
            let overview = engine.overview();
            let problem = overview.problem.unwrap();
            assert!(problem.contains(why) && problem.contains(&node.file().display().to_string()), "{problem}");
            assert_eq!(
                (overview.accounts, engine.offers_first_login()),
                (0, false),
                "that is not the same as no accounts"
            );
            assert!(engine.check("anna", "the password of anna").is_none() && !engine.is_current(&anna));
            let refused = [
                node.add(engine, &DESKTOP, "eve", Role::Admin).unwrap_err(),
                node.add(engine, &CLI, "eve", Role::Admin).unwrap_err(),
                engine.first_login("eve", "a good password", "ui", &|a, c| node.record(a, c)).unwrap_err(),
                engine.why_fixed().unwrap(),
            ];
            assert_eq!(refused, [(); 4].map(|()| Refused::Unreadable(problem.clone())));
        }
        assert_eq!(node.text(), bad);
        // it would belong to whoever tried, and the engine could not open it
        assert!(!node.dir.join("users.json.lock").exists());
    }
    let said = engine.refresh(&|a, c| node.record(a, c)).notes;
    assert!(said.is_empty(), "it is said once: {said:?}");

    let started = node.open();
    let said = node.start(&started, &no_tokens(), &[("OPENTAG_API_TOKEN", "the old token")]);
    assert!(said.contains("nobody can sign in: cannot understand") && !said.contains("token"), "{said}");
    assert_eq!(names(&started), [""; 0], "the tokens do not get past a broken file");

    fs::write(node.file(), &good).unwrap();
    assert_eq!(node.refresh(&engine), [""; 0], "nobody was let in since");
    assert!(engine.is_current(&anna) && engine.overview().problem.is_none());
    node.refresh(&started);
    assert_eq!(names(&started), ["admin", "anna"], "what the start could not do is done then");
}

/// `OPENTAG_API_TOKEN` is set for the way back to an older version, say, and this node never had a token.
#[test]
fn a_file_that_can_be_read_again_after_the_start_makes_no_token_of_a_variable_that_nobody_named() {
    let node = Node::new("broken-start");
    let engine = node.open();
    node.start(&engine, &no_tokens(), &[]);
    node.add(&engine, &DESKTOP, "anna", Role::Admin).unwrap();
    let good = node.text();
    fs::write(node.file(), "").unwrap();
    let engine = node.open();
    node.start(&engine, &no_tokens(), &[("OPENTAG_API_TOKEN", "the old token")]);
    fs::write(node.file(), &good).unwrap();
    assert_eq!(texts(&engine.refresh(&|a, c| node.record(a, c)).notes), "", "there never was an account admin");
    assert_eq!((names(&engine), node.text()), (vec!["anna".to_string()], good));
}

#[test]
fn what_the_command_line_changes_is_in_force_at_the_next_look_and_told_once() {
    let node = Node::new("look");
    let engine = node.open();
    let mut let_in = Vec::new();
    for (name, role) in [("anna", Role::Admin), ("ben", Role::Viewer), ("carl", Role::Admin), ("dora", Role::Viewer)] {
        let_in.push(node.add(&engine, &DESKTOP, name, role).unwrap().account.unwrap());
    }
    assert_eq!(node.refresh(&engine), [""; 0]);

    let shell = node.open();
    node.change(&shell, &CLI, "anna", password("another password")).unwrap();
    node.change(&shell, &CLI, "ben", disabled()).unwrap();
    node.delete(&shell, &CLI, "carl").unwrap();
    node.add(&shell, &CLI, "eve", Role::Viewer).unwrap();
    // the engine writes the file before it looks at it, and so knows what is new there: it is told all the same
    node.change(&engine, &DESKTOP, "dora", role(Role::Operator)).unwrap();
    assert_eq!(let_in.iter().map(|a| engine.is_current(a)).collect::<Vec<_>>(), [false; 4]);
    assert_eq!(node.refresh(&engine), ["anna", "ben", "carl"]);
    assert_eq!(node.refresh(&engine), [""; 0]);
    assert_eq!(names(&engine), ["anna", "ben", "dora", "eve"]);
}

fn enabled_again() -> Patch {
    Patch { enabled: Some(true), ..Patch::default() }
}

/// An admin who cuts somebody off on the node and lets them in again means the sessions and the writes that wait.
#[test]
fn what_the_command_line_did_and_undid_is_a_change_by_somebody_else_whoever_takes_it_over() {
    type TakesOver = fn(&Node, &Accounts) -> Vec<String>;
    let takers: [(&str, TakesOver); 4] = [
        ("a look", |node, engine| node.refresh(engine)),
        ("the start", |node, engine| {
            node.start(engine, &no_tokens(), &[]);
            node.refresh(engine)
        }),
        ("a change of another account", |node, engine| {
            node.change(engine, &DESKTOP, "carl", role(Role::Operator)).unwrap();
            node.refresh(engine)
        }),
        ("a change that is none", |node, engine| {
            assert!(!node.change(engine, &DESKTOP, "carl", role(Role::Viewer)).unwrap().is_changed);
            node.refresh(engine)
        }),
    ];
    for (n, (what, takes_over)) in takers.into_iter().enumerate() {
        let node = Node::new(&format!("undone-{n}"));
        let engine = node.open();
        let mut let_in = Vec::new();
        for (name, role) in [("anna", Role::Admin), ("olga", Role::Operator), ("omar", Role::Operator)] {
            let_in.push(node.add(&engine, &DESKTOP, name, role).unwrap().account.unwrap());
        }
        node.add(&engine, &DESKTOP, "carl", Role::Viewer).unwrap();
        node.refresh(&engine);

        let shell = node.open();
        node.change(&shell, &CLI, "olga", disabled()).unwrap();
        node.change(&shell, &CLI, "OLGA", enabled_again()).unwrap();
        node.change(&shell, &CLI, "omar", role(Role::Viewer)).unwrap();
        node.change(&shell, &CLI, "omar", role(Role::Operator)).unwrap();
        node.add(&shell, &CLI, "eve", Role::Viewer).unwrap();
        assert_eq!(takes_over(&node, &engine), ["olga", "omar"], "{what}");
        assert_eq!(let_in.iter().map(|who| engine.is_current(who)).collect::<Vec<_>>(), [true, false, false], "{what}");
        for (before, name) in let_in.iter().zip(["anna", "olga", "omar"]) {
            let now = engine.find(name).unwrap();
            assert_eq!(now.person == before.person, name == "anna", "{what}: {name}");
            assert!(now.is_unchanged(before), "it looks as it did");
        }
    }
}

#[test]
fn what_the_command_line_did_and_undid_counts_once_however_long_it_stays_in_the_file() {
    let node = Node::new("counts-once");
    let engine = node.open();
    node.add(&engine, &DESKTOP, "anna", Role::Admin).unwrap();
    node.add(&engine, &DESKTOP, "olga", Role::Operator).unwrap();
    node.refresh(&engine);
    let toggle = || {
        node.change(&node.open(), &CLI, "olga", disabled()).unwrap();
        node.change(&node.open(), &CLI, "olga", enabled_again()).unwrap();
    };
    let olga = || engine.find("olga").unwrap();
    // no entry can be taken out of the file
    *node.audit_fails.borrow_mut() = true;
    toggle();
    assert_eq!(node.refresh(&engine), ["olga"]);
    let signed_in_again = olga();
    for _ in 0..3 {
        assert_eq!(node.refresh(&engine), [""; 0]);
    }
    let good = node.text();
    fs::write(node.file(), "").unwrap();
    assert_eq!(node.refresh(&engine), ["anna", "olga"], "nobody is let in then");
    fs::write(node.file(), &good).unwrap();
    assert_eq!(node.refresh(&engine), [""; 0]);
    assert!(engine.is_current(&signed_in_again));

    // the same once more, in the same second: the entries look the same, and are others
    toggle();
    assert_eq!(node.refresh(&engine), ["olga"]);
    assert!(!engine.is_current(&signed_in_again));
    let once_more = olga();
    *node.audit_fails.borrow_mut() = false;
    node.audited();
    for _ in 0..3 {
        assert_eq!(node.refresh(&engine), [""; 0]);
    }
    assert!(engine.is_current(&once_more) && !node.text().contains("done_by_command_line"));
    assert_eq!(node.audited(), ["user.change olga by root via cli"; 4]);
}

/// She is let in as the one she was, and the engine has not looked at the file yet.
#[test]
fn who_was_disabled_and_enabled_at_the_command_line_changes_nothing_any_more() {
    let node = Node::new("cut-off");
    let engine = node.open();
    let anna = node.add(&engine, &DESKTOP, "anna", Role::Admin).unwrap().account.unwrap();
    node.add(&engine, &DESKTOP, "carl", Role::Admin).unwrap();
    node.change(&node.open(), &CLI, "anna", disabled()).unwrap();
    node.change(&node.open(), &CLI, "anna", enabled_again()).unwrap();
    let before = node.text();
    assert_eq!(node.add(&engine, &signed_in(&anna), "eve", Role::Admin).unwrap_err(), Refused::SignedOut);
    let own = engine
        .change_own_password(&signed_in(&anna), &password_of("anna"), "a new password", &|a, c| node.record(a, c));
    assert_eq!(own.unwrap_err(), Refused::SignedOut);
    assert_eq!(node.text(), before);
    assert_eq!(node.refresh(&engine), ["anna"], "a change that failed does not hide it");
    assert!(!engine.is_current(&anna));
}

/// The same over the API, when the engine does not know the other half yet.
#[test]
fn a_change_that_undoes_what_the_command_line_did_makes_no_old_account_of_it() {
    let node = Node::new("undone-here");
    let engine = node.open();
    node.add(&engine, &DESKTOP, "anna", Role::Admin).unwrap();
    let olga = node.add(&engine, &DESKTOP, "olga", Role::Operator).unwrap().account.unwrap();
    node.change(&node.open(), &CLI, "olga", role(Role::Viewer)).unwrap();
    let now = node.change(&engine, &DESKTOP, "olga", role(Role::Operator)).unwrap().account.unwrap();
    assert!(now.is_unchanged(&olga) && now.person != olga.person && !engine.is_current(&olga));
}

/// Somebody may have been let in between two looks, so also what was there only then is told.
#[test]
fn an_account_that_came_and_went_between_two_looks_is_told_too() {
    let node = Node::new("between");
    let (engine, shell) = (node.open(), node.open());
    node.add(&engine, &DESKTOP, "anna", Role::Admin).unwrap();
    node.refresh(&engine);
    node.add(&shell, &CLI, "ben", Role::Viewer).unwrap();
    node.change(&engine, &DESKTOP, "anna", password("another password")).unwrap();
    let ben = engine.check("ben", "the password of ben").unwrap();
    node.delete(&shell, &CLI, "ben").unwrap();
    assert_eq!(node.refresh(&engine), ["ben"]);
    assert!(!engine.is_current(&ben));
}

#[test]
fn what_the_command_line_did_comes_into_the_audit_log_once_and_the_chain_holds() {
    let node = Node::new("audit");
    let log = AuditLog::new(Some(node.dir.join("audit.jsonl")));
    let record = |actor: &Actor, change: &Change| log.record(actor, change).map(|_| ()).map_err(|e| e.to_string());
    let engine = node.open();
    engine.start(&no_tokens(), &|_| None, &record);
    engine.create(&DESKTOP, &new("anna"), &record).unwrap();
    let shell = node.open();
    shell.create(&CLI, &new("ben"), &|_, _| panic!("the command line has no audit log")).unwrap();
    shell.change(&CLI, "ben", &disabled(), &|_, _| unreachable!()).unwrap();
    assert!(node.text().contains("done_by_command_line"));

    // a change of the engine leaves it for the next look
    engine.change(&DESKTOP, "anna", &password("another password"), &record).unwrap();
    engine.refresh(&record);
    engine.refresh(&record);
    assert!(!node.text().contains("done_by_command_line"));
    shell.delete(&CLI, "ben", &|_, _| unreachable!()).unwrap();
    // an engine that was not running then does it at its start
    node.open().start(&no_tokens(), &|_| None, &record);

    let text = fs::read_to_string(node.dir.join("audit.jsonl")).unwrap();
    let lines: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let said: Vec<_> =
        lines.iter().map(|l| [&l["action"], &l["target"], &l["who"], &l["via"]].map(|v| v.as_str().unwrap())).collect();
    let expected = [
        ["user.create", "anna", "desktop", "ui"],
        ["user.password", "anna", "desktop", "ui"],
        ["user.create", "ben", "root", "cli"],
        ["user.change", "ben", "root", "cli"],
        ["user.delete", "ben", "root", "cli"],
    ];
    assert_eq!(said, expected);
    assert_eq!(lines[3]["detail"], json!({"fields": ["enabled"], "enabled": false, "time": "1970-01-01T00:00:00Z"}));
    assert!(log.verify().ok());
    assert!(!text.contains("password of") && !text.contains("another password") && !text.contains("argon2"), "{text}");
}

fn new(name: &str) -> NewAccount {
    NewAccount { name: name.into(), role: Role::Admin, password: password_of(name), change_password: None }
}

#[test]
fn what_cannot_be_recorded_is_not_done_and_what_the_command_line_did_waits_for_it() {
    let node = Node::new("not-recorded");
    let engine = node.open();
    node.add(&engine, &DESKTOP, "anna", Role::Admin).unwrap();
    node.add(&node.open(), &CLI, "ben", Role::Viewer).unwrap();
    let before = node.text();
    node.audited();
    *node.audit_fails.borrow_mut() = true;

    let refused = node.add(&engine, &DESKTOP, "eve", Role::Admin).unwrap_err();
    assert_eq!(
        (refused.clone(), refused.reason()),
        (Refused::NotRecorded("the disk is full".into()), Some("not_recorded"))
    );
    let looks = [(); 3].map(|()| texts(&engine.refresh(&|a, c| node.record(a, c)).notes));
    assert!(looks[0].contains("not in the audit log yet") && looks[0].contains("the disk is full"), "{looks:?}");
    assert_eq!(looks[1..], ["", ""], "it is said once");
    assert_eq!(node.text(), before);
    assert!(names(&engine) == ["anna", "ben"] && !node.dir.join(".users.json.tmp").exists());

    *node.audit_fails.borrow_mut() = false;
    node.refresh(&engine);
    assert_eq!(node.audited(), ["user.create ben by root via cli"]);
}

#[test]
fn the_tokens_of_before_are_accounts_from_the_first_start_on() {
    let node = Node::new("tokens");
    let api = api(
        json!({"tokens": [{"name": "line 1", "role": "operator", "token_env": "LINE1"}, {"name": "gone", "token_env": "GONE"}]}),
    );
    let env = [("OPENTAG_API_TOKEN", "the old token"), ("LINE1", "x")];
    let engine = node.open();
    let said = node.start(&engine, &api, &env);
    assert!(said.contains(r#""line 1" is the account line-1 now"#) && said.contains("with GONE set"), "{said}");
    assert!(said.contains("unset OPENTAG_API_TOKEN and LINE1"), "their secrets are passwords in the clear: {said}");
    assert!(said.contains(r#"the API tokens, but for "gone", are accounts now"#), "{said}");
    assert!(!said.contains("the old token"));
    assert_eq!(node.audited(), ["user.create admin by engine via engine", "user.create line-1 by engine via engine"]);
    assert!(engine.check("admin", "the old token").is_some_and(|a| a.role == Role::Admin));
    assert!(engine.check("line-1", "x").is_some() && engine.overview().tokens_are_passwords);

    node.delete(&engine, &DESKTOP, "line-1").unwrap();
    node.change(&engine, &DESKTOP, "admin", password("a new password")).unwrap();
    assert!(!engine.overview().tokens_are_passwords);
    node.audited();
    let next = node.open();
    let said = node.start(&next, &api, &env);
    assert_eq!(
        (names(&next), node.audited().len()),
        (vec!["admin".to_string()], 0),
        "a deleted account does not come back"
    );
    assert!(next.check("admin", "the old token").is_none());
    assert!(!said.contains("is the account") && said.contains("unset"), "{said}");
}

/// The configuration of an old node is copied into a new one, say.
#[test]
fn a_token_that_comes_into_node_yaml_after_the_first_start_becomes_an_account_too() {
    let node = Node::new("later");
    let engine = node.open();
    assert_eq!(node.start(&engine, &no_tokens(), &[]), "");
    node.add(&engine, &DESKTOP, "anna", Role::Admin).unwrap();
    // a variable that nobody named did not make one at the first start, and makes none now
    let env = [("OPENTAG_API_TOKEN", "the old token"), ("OPS", "of ops")];
    assert_eq!(node.start(&node.open(), &no_tokens(), &env), "");
    assert_eq!(names(&node.open()), ["anna"]);

    let old = "api:\n  token_env: OPENTAG_API_TOKEN\n  tokens: [{name: ops, role: operator, token_env: OPS}]\n";
    fs::write(node.dir.join("node.yaml"), old).unwrap();
    let old = api(json!({"tokens": [{"name": "ops", "role": "operator", "token_env": "OPS"}]}));
    let said = node.start(&node.open(), &old, &[]);
    assert!(said.contains(r#""default" has no account"#) && said.contains(r#""ops" has no account"#), "{said}");
    assert!(!said.contains("accounts now") && !said.contains("unset"), "{said}");
    node.audited();
    let engine = node.open();
    let said = node.start(&engine, &old, &env);
    assert!(
        said.contains(r#""ops" is the account ops now"#) && said.contains("the API tokens are accounts now"),
        "{said}"
    );
    assert_eq!(node.audited(), ["user.create admin by engine via engine", "user.create ops by engine via engine"]);
    assert!(engine.check("admin", "the old token").is_some() && engine.check("ops", "of ops").is_some());
}

/// Whoever made or deleted an account of that name knows of no token that waits for its variable.
#[test]
fn a_token_makes_no_account_of_a_name_that_somebody_has_decided_about() {
    let node = Node::new("decided");
    let text = "api:\n  token_env: T\n  tokens: [{name: line 1, role: admin, token_env: L}, {name: ops, role: admin, token_env: O}]\n";
    fs::write(node.dir.join("node.yaml"), text).unwrap();
    let api = api(json!({"token_env": "T", "tokens": [
        {"name": "line 1", "role": "admin", "token_env": "L"}, {"name": "ops", "role": "admin", "token_env": "O"}]}));
    node.start(&node.open(), &api, &[]);
    // one is made and stays, one is deleted again, one by the engine and one by the command line
    let engine = node.open();
    node.start(&engine, &api, &[]);
    node.add(&engine, &DESKTOP, "admin", Role::Admin).unwrap();
    node.add(&engine, &DESKTOP, "Line-1", Role::Viewer).unwrap();
    node.delete(&engine, &DESKTOP, "line-1").unwrap();
    node.add(&node.open(), &CLI, "OPS", Role::Admin).unwrap();
    node.delete(&node.open(), &CLI, "admin").unwrap();

    for _ in 0..2 {
        let engine = node.open();
        let said = node.start(&engine, &api, &[("T", "a token"), ("L", "a token"), ("O", "a token")]);
        assert_eq!(names(&engine), ["OPS"], "{said}");
        for (token, account) in [("default", "admin"), ("line 1", "line-1"), ("ops", "OPS")] {
            let line = format!("{token:?} is not valid any more: there was an account {account} already");
            assert!(said.contains(&line), "{said}");
        }
        assert!(!said.contains("accounts now"), "{said}");
    }
}

/// By hand, say, to see whether the new version runs, and then by the service.
#[test]
fn a_start_without_the_environment_of_the_service_costs_no_token_its_account() {
    let node = Node::new("by-hand");
    fs::write(node.dir.join("node.yaml"), "api: {token_env: OPENTAG_API_TOKEN}\n").unwrap();
    let api = api(json!({"tokens": [{"name": "ops", "role": "operator", "token_env": "OPS"}]}));
    let engine = node.open();
    let said = node.start(&engine, &api, &[]);
    for (token, variable) in [("default", "OPENTAG_API_TOKEN"), ("ops", "OPS")] {
        assert!(said.contains(&format!("{token:?} has no account")), "{said}");
        assert!(said.contains(&format!("at the first start of the engine with {variable} set")), "{said}");
    }
    assert!(!said.contains("accounts now") && !said.contains("unset"), "{said}");
    assert_eq!(engine.overview().accounts, 0);

    let engine = node.open();
    let said = node.start(&engine, &api, &[("OPENTAG_API_TOKEN", "the old token"), ("OPS", "of ops")]);
    assert_eq!(names(&engine), ["admin", "ops"]);
    assert!(engine.check("admin", "the old token").is_some() && engine.check("ops", "of ops").is_some());
    assert!(said.contains("the API tokens are accounts now") && !said.contains("has no account"), "{said}");
    assert_eq!(node.audited(), ["user.create admin by engine via engine", "user.create ops by engine via engine"]);

    node.delete(&engine, &DESKTOP, "ops").unwrap();
    let engine = node.open();
    node.start(&engine, &api, &[("OPS", "of ops")]);
    assert_eq!(names(&engine), ["admin"], "a deleted account does not come back");
}

#[test]
fn an_account_made_before_the_first_start_does_not_cancel_the_conversion() {
    let node = Node::new("before");
    node.add(&node.open(), &CLI, "admin", Role::Admin).unwrap();
    assert!(!node.text().contains("tokens"), "no engine has started yet");
    let engine = node.open();
    let api = api(json!({"tokens": [{"name": "ops", "role": "operator", "token_env": "OPS"}]}));
    let said = node.start(&engine, &api, &[("OPENTAG_API_TOKEN", "the old token"), ("OPS", "of ops")]);
    assert_eq!(names(&engine), ["admin", "ops"]);
    assert!(said.contains(r#"the API token "default" is not valid any more"#), "{said}");
    assert!(
        said.contains("so none is made of the token: unset OPENTAG_API_TOKEN"),
        "node.yaml has nothing of it: {said}"
    );
    assert!(engine.check("admin", "the old token").is_none() && engine.check("ops", "of ops").is_some());
    assert_eq!(node.audited(), ["user.create admin by root via cli", "user.create ops by engine via engine"]);
}

#[test]
fn the_admin_of_the_environment_is_made_at_each_start_without_an_enabled_admin() {
    let node = Node::new("environment");
    let env = [(ADMIN_PASSWORD_ENV, "from the environment")];
    let engine = node.open();
    let nothing = node.start(&engine, &no_tokens(), &[]);
    assert_eq!((nothing.as_str(), engine.overview().accounts), ("", 0));
    assert!(engine.offers_first_login(), "the file is there, and no account");

    node.start(&engine, &no_tokens(), &env);
    assert!(engine.check("admin", "from the environment").is_some());
    node.add(&engine, &CLI, "anna", Role::Admin).unwrap();
    node.change(&engine, &CLI, "admin", disabled()).unwrap();
    let engine = node.open();
    node.start(&engine, &no_tokens(), &env);
    assert!(engine.check("admin", "from the environment").is_none(), "anna is an admin");

    // both were disabled by hand
    let text = node.text().replace(r#""enabled": true"#, r#""enabled": false"#);
    fs::write(node.file(), text).unwrap();
    let engine = node.open();
    node.start(&engine, &no_tokens(), &env);
    assert!(engine.check("admin", "from the environment").is_some());
}

#[test]
fn accounts_that_cannot_be_written_work_and_are_made_again_at_each_start() {
    let node = Node::new("read-only");
    node.make_read_only();
    let api = api(json!({"tokens": [{"name": "ops", "role": "operator", "token_env": "OPS"}]}));
    let env = [("OPS", "of ops"), (ADMIN_PASSWORD_ENV, "from the environment")];
    for _ in 0..2 {
        let engine = node.open();
        let said = node.start(&engine, &api, &env);
        assert!(said.contains("in memory only") && said.contains("api.users_file"), "{said}");
        assert!(
            said.contains("the API tokens are still needed (api.tokens and OPS)")
                || said.contains("still needed (OPS)"),
            "{said}"
        );
        assert!(!said.contains("unset"), "without them nobody could sign in after the next start: {said}");
        assert_eq!(names(&engine), ["admin", "ops"]);
        assert!(engine.check("ops", "of ops").is_some() && engine.check("admin", "from the environment").is_some());
        assert_eq!(node.audited().len(), 2);

        let ops = engine.find("ops").unwrap();
        for _ in 0..3 {
            assert_eq!(node.refresh(&engine), [""; 0]);
        }
        assert!(engine.is_current(&ops), "a session of it goes on");
        assert_eq!(node.audited(), [""; 0], "it is recorded once");

        let refused = node.add(&engine, &DESKTOP, "ben", Role::Viewer).unwrap_err();
        let path = node.dir.join("users.json.lock").display().to_string();
        assert!(matches!(&refused, Refused::ReadOnly(why) if why.contains(&path)), "{refused}");
        assert_eq!(refused.reason(), Some("accounts_read_only"));
        assert!(matches!(engine.why_fixed(), Some(Refused::ReadOnly(_))));
        let own = engine.change_own_password(&signed_in(&ops), "of ops", "a new password", &|a, c| node.record(a, c));
        assert!(matches!(own, Err(Refused::ReadOnly(_))));
        assert_eq!((names(&engine).len(), node.file().exists()), (2, false));
    }

    // somebody can write there now: the next change takes everything along
    let engine = node.open();
    node.start(&engine, &api, &env);
    node.audited();
    node.make_writable();
    node.add(&engine, &DESKTOP, "ben", Role::Viewer).unwrap();
    assert_eq!(names(&node.open()), ["admin", "ben", "ops"]);
    assert_eq!(node.audited(), ["user.create ben by desktop via ui"], "the others are recorded already");
    assert!(engine.why_fixed().is_none() && node.text().contains(r#""ops": "ops""#));
}

/// The start is no change of somebody else that would end what the account has open: nobody is let in yet.
#[test]
fn what_the_engine_makes_of_an_account_at_its_start_is_not_told_as_a_change_from_outside() {
    let node = Node::new("own-change");
    let api = api(json!({"tokens": [{"name": "admin", "role": "operator", "token_env": "OPS"}]}));
    node.start(&node.open(), &api, &[("OPS", "of ops")]);
    let engine = node.open();
    let said = node.start(&engine, &api, &[(ADMIN_PASSWORD_ENV, "from the environment")]);
    assert!(said.contains("the account admin has the password of OPENTAG_ADMIN_PASSWORD now"), "{said}");
    assert_eq!(node.refresh(&engine), [""; 0]);
    node.change(&node.open(), &CLI, "admin", password("from somebody else")).unwrap();
    assert_eq!(node.refresh(&engine), ["admin"]);
}

/// Whoever only sets `api.users_file` starts with an empty file.
#[test]
fn who_is_told_to_put_the_accounts_elsewhere_is_told_to_take_those_of_the_file_along() {
    let node = Node::new("take-along");
    let api = api(json!({"tokens": [{"name": "ops", "role": "operator", "token_env": "OPS"}]}));
    let file = node.file().display().to_string();
    let to_do = format!(" can write, and move {file} there so that no account is lost");
    // the log, and `check` with the same environment
    let said_now = || {
        let env = |name: &str| (name == "OPS").then(|| "of ops".to_string());
        let check = tokens_left::all(&node.open(), &api, &env).join("\n");
        [node.start(&node.open(), &api, &[("OPS", "of ops")]), check]
    };
    node.make_read_only();
    for said in said_now() {
        assert!(said.contains("et api.users_file") && !said.contains(&to_do), "there is nothing to move: {said}");
    }
    node.make_writable();
    node.add(&node.open(), &CLI, "anna", Role::Admin).unwrap();
    node.make_read_only();
    for said in said_now() {
        assert!(said.contains("et api.users_file") && said.contains(&to_do), "{said}");
    }
}

/// They were made with the command line, from where the configuration can be written. The start has nothing of its own but what it
/// would note in the file.
#[test]
fn accounts_that_are_in_the_file_are_not_called_in_memory_only() {
    let node = Node::new("in-the-file");
    node.add(&node.open(), &CLI, "anna", Role::Admin).unwrap();
    *node.audit_fails.borrow_mut() = true;
    // what the command line did is in force, and so is what the start makes: neither "was not made"
    let said = node.start(&node.open(), &no_tokens(), &[]);
    assert_eq!(
        said,
        "what the command line did is not in the audit log yet, which cannot be written: the disk is full\n"
    );
    let said = node.start(&node.open(), &no_tokens(), &[("OPENTAG_API_TOKEN", "the old token")]);
    let line = "in memory only until the engine can keep them: the audit log cannot be written: the disk is full";
    assert!(said.contains(line) && !said.contains("not made"), "{said}");
    *node.audit_fails.borrow_mut() = false;

    let held = FileLock::take(&node.dir.join("users.json.lock")).unwrap().unwrap();
    assert_eq!(node.start(&node.open(), &no_tokens(), &[]), "", "the next look writes it");
    drop(held);

    node.make_read_only();
    let said = node.start(&node.open(), &no_tokens(), &[]);
    assert!(said.contains("the engine cannot write the accounts: cannot write"), "{said}");
    assert!(said.contains("Set api.users_file in node.yaml to a file that the engine can write"), "{said}");
    assert!(!said.contains("in memory"), "{said}");
    let said = node.start(&node.open(), &no_tokens(), &[("OPENTAG_API_TOKEN", "the old token")]);
    let line = "the accounts made at the start are in memory only until the engine can keep them: cannot write";
    assert!(said.contains(line) && said.contains("Set api.users_file"), "{said}");
}

const TOKEN: &str = "the old token";
const FROM_ENV: &str = "from the environment";

/// One API token: what `node.yaml` has of it, what it is called, and its variable.
const TOKENS: [(&str, &str, &str); 3] = [
    ("api: {token_env: T}\n", "default", "T"),
    ("api: {tokens: [{name: Admin, role: operator, token_env: T}]}\n", "Admin", "T"),
    ("", "default", "OPENTAG_API_TOKEN"),
];

/// What was done to a node before the start that the test looks at, with the variable of the token.
type Before = fn(&Node, &ApiCfg, &str);
const BEFORE: [(&str, Before); 8] = [
    ("nothing", |_, _, _| {}),
    ("anna by hand", |node, _, _| drop(node.add(&node.open(), &CLI, "anna", Role::Admin).unwrap())),
    ("admin by hand", |node, _, _| drop(node.add(&node.open(), &CLI, "admin", Role::Admin).unwrap())),
    ("a start with the token", |node, api, variable| drop(node.start(&node.open(), api, &[(variable, TOKEN)]))),
    ("a start with the token, then anna by hand", |node, api, variable| {
        node.start(&node.open(), api, &[(variable, TOKEN)]);
        node.add(&node.open(), &CLI, "anna", Role::Admin).unwrap();
    }),
    ("a start with the token, whose account was deleted", |node, api, variable| {
        node.start(&node.open(), api, &[(variable, TOKEN)]);
        node.add(&node.open(), &DESKTOP, "anna", Role::Admin).unwrap();
        node.delete(&node.open(), &DESKTOP, "admin").unwrap();
    }),
    ("a start without the token", |node, api, _| drop(node.start(&node.open(), api, &[]))),
    ("a start without the token, then admin by hand", |node, api, _| {
        node.start(&node.open(), api, &[]);
        node.add(&node.open(), &CLI, "admin", Role::Admin).unwrap();
    }),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum File {
    CanBeWritten,
    ReadOnly,
    IsLocked,
}

#[derive(Debug)]
struct Case {
    /// Of [`TOKENS`].
    token: (&'static str, &'static str, &'static str),
    /// Of [`BEFORE`].
    before: usize,
    file: File,
    audit_fails: bool,
    /// The variable of the token.
    is_set: bool,
    /// `OPENTAG_ADMIN_PASSWORD`.
    has_password: bool,
    manage: ManageUsers,
}

/// Every sentence of the log and of `check` about the accounts is compared with what is so: with what is in force, with what is in the
/// file, and with what a restart makes of that. Whoever adds a sentence adds what makes it true.
#[test]
fn what_a_start_says_is_so_whatever_it_finds_and_whatever_it_cannot_write() {
    let mut compared = BTreeMap::<_, BTreeSet<bool>>::new();
    for (token, before) in TOKENS.into_iter().flat_map(|token| (0..BEFORE.len()).map(move |before| (token, before))) {
        for file in [File::CanBeWritten, File::ReadOnly, File::IsLocked] {
            for switches in 0..16 {
                let [audit_fails, is_set, has_password, by_hand] = [1, 2, 4, 8].map(|switch| switches & switch != 0);
                let manage = if by_hand { ManageUsers::CommandLine } else { ManageUsers::Api };
                let case = Case { token, before, file, audit_fails, is_set, has_password, manage };
                for (sentence, is_so) in what_one_start_says_is_so(&case) {
                    compared.entry(sentence).or_default().insert(is_so);
                }
            }
        }
    }
    for (sentence, seen) in compared {
        assert_eq!(seen.len(), 2, "{sentence:?} is said in no case, or in each");
    }
}

/// Can somebody sign in with the token as the password?
fn lets_the_token_in(accounts: &Accounts) -> bool {
    accounts.list().iter().any(|account| accounts.check(&account.name, TOKEN).is_some())
}

/// Gives each sentence of the log and of `check`, and whether it was said.
fn what_one_start_says_is_so(case: &Case) -> Vec<((&'static str, &'static str), bool)> {
    let &Case { token: (yaml, token, variable), before, file, audit_fails, is_set, has_password, manage } = case;
    let node = Node::new("said");
    let node_yaml = node.dir.join("node.yaml");
    fs::write(&node_yaml, format!("instance: plant-1\n{yaml}")).unwrap();
    let api = load_node(&node.dir).unwrap().api;
    BEFORE[before].1(&node, &api, variable);
    let text = || fs::read_to_string(node.file()).unwrap_or_default();
    let (found, had_account) = (text(), lets_the_token_in(&node.open()));

    *node.audit_fails.borrow_mut() = audit_fails;
    let mut held = None;
    match file {
        File::CanBeWritten => {}
        File::ReadOnly => node.make_read_only(),
        File::IsLocked => held = FileLock::take(&node.dir.join("users.json.lock")).unwrap(),
    }
    let password = has_password.then_some((ADMIN_PASSWORD_ENV, FROM_ENV));
    let env = |is_set: bool| Vec::from_iter(is_set.then_some((variable, TOKEN)).into_iter().chain(password));
    let engine = node.open_as(manage);
    let log = node.start(&engine, &api, &env(is_set));
    let case = format!("{case:?} after {}. The log:\n{log}", BEFORE[before].0);

    // what is so now
    let (disk, on_disk) = (node.open(), text());
    let is_kept = |account: &Account| disk.find(&account.name).is_some_and(|there| there.is_unchanged(account));
    let (in_force, lets_in) = (engine.list(), lets_the_token_in(&engine));
    let in_memory_only = !in_force.iter().all(is_kept);
    let has_admin = in_force.iter().any(|account| account.enabled && account.role == Role::Admin);
    let is_account = serde_json::from_str(&on_disk).is_ok_and(|disk: Json| disk["tokens"][token].is_string());
    let has_entries = found.contains("done_by_command_line");
    let unrecorded = audit_fails && file != File::IsLocked && (has_entries || in_memory_only);
    let read_only = file == File::ReadOnly && !unrecorded;
    let restart = |api: &ApiCfg, is_set: bool| {
        let next = Node::new("said-next");
        fs::copy(&node_yaml, next.dir.join("node.yaml")).unwrap();
        fs::write(next.file(), text()).unwrap();
        if text().is_empty() {
            fs::remove_file(next.file()).unwrap();
        }
        let engine = next.open();
        next.start(&engine, api, &env(is_set));
        lets_the_token_in(&engine)
    };
    let restart_lets_in = restart(&api, true);

    let var = |name: &str| env(is_set).iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string());
    let check: String = tokens_left::all(&disk, &api, &var).into_iter().map(|line| line + "\n").collect();
    let why_fixed = match () {
        () if manage == ManageUsers::CommandLine => Some("command_line"),
        () if unrecorded => Some("not_recorded"),
        () if file == File::ReadOnly => Some("accounts_read_only"),
        () => None,
    };
    let said_fixed = engine.why_fixed();
    assert_eq!(said_fixed.as_ref().and_then(Refused::reason), why_fixed, "{case}");
    // the page Users shows it to whoever only looks
    assert!(!said_fixed.is_some_and(|why| why.to_string().contains("not made")), "{case}");
    let look = || texts(&engine.refresh(&|a, c| node.record(a, c)).notes);
    assert_eq!(look(), "", "it is said once: {case}");

    // and once nothing is in the way any more
    drop(held);
    if file == File::ReadOnly {
        node.make_writable();
    }
    *node.audit_fails.borrow_mut() = false;
    let log_later = look();
    let is_missing = text() != on_disk;
    let restart_later_lets_in = if is_missing { restart(&api, true) } else { restart_lets_in };

    let (is_named, was_started) = (!yaml.is_empty(), found.contains("\"tokens\""));
    let no_account = (is_named || is_set && !was_started) && !lets_in && !is_account;
    let of_the_log = [
        ("its password is the token", lets_in && !had_account),
        ("has the password of OPENTAG_ADMIN_PASSWORD now", engine.check("admin", FROM_ENV).is_some()),
        ("what the command line did is not in the audit log yet", unrecorded && has_entries),
        ("are in memory only until", in_memory_only),
        ("until the engine can keep them: the audit log cannot be written", in_memory_only && unrecorded),
        ("until the engine can keep them: another program holds", in_memory_only && file == File::IsLocked),
        ("until the engine can keep them: cannot write", in_memory_only && read_only),
        ("the engine cannot write the accounts: cannot write", !in_memory_only && read_only && is_missing),
        ("Set api.users_file in node.yaml to a file that the engine can write", read_only && is_missing),
        ("no account is an enabled admin", !in_force.is_empty() && !has_admin),
        ("the API tokens are still needed", lets_in && !is_account),
        ("are accounts now", is_account && (is_named || is_set)),
        ("has no account. It gets one at the first start", no_account && restart_lets_in && restart_later_lets_in),
        ("is not valid any more", no_account && !restart_lets_in && !restart_later_lets_in),
        (" is not set", no_account && !is_set && restart_lets_in != restart_later_lets_in),
    ];
    let is_started = on_disk.contains("\"tokens\"");
    let of_check = [
        ("the API tokens are still needed", (is_named || is_set) && !is_started && restart_lets_in),
        ("are accounts now", (is_named || is_set) && is_account),
        ("has no account. It gets one at the first start", is_named && is_started && !is_account && restart_lets_in),
        ("is not valid any more", is_named && !is_account && !restart_lets_in),
    ];
    let mut compared = Vec::new();
    for (who, said, sentences) in [("log", &log, &of_the_log[..]), ("check", &check, &of_check[..])] {
        for &(sentence, is_so) in sentences {
            assert_eq!(said.contains(sentence), is_so, "{sentence:?} of {who}: {said}{case}");
            compared.push(((who, sentence), is_so));
        }
        let is_compared = |line: &str| sentences.iter().any(|(sentence, _)| line.contains(sentence));
        assert!(said.lines().all(is_compared), "a sentence of {who} is not in the table: {said}{case}");
    }
    let is_decided_now = log.contains(" is not set") && !restart_later_lets_in;
    assert_eq!(log_later.contains("is not valid any more"), is_decided_now, "{log_later}{case}");
    if check.contains("are accounts now") {
        // whoever does what it asks for locks nobody out
        assert_eq!(restart(&ApiCfg { tokens: Vec::new(), ..api.clone() }, false), lets_in, "{case}");
    }
    compared
}

/// The disk was full at the start, say, and has room again.
#[test]
fn accounts_that_could_not_be_written_at_the_start_are_written_as_soon_as_they_can() {
    let node = Node::new("room-again");
    let engine = node.open();
    node.make_read_only();
    node.start(&engine, &no_tokens(), &[("OPENTAG_API_TOKEN", "the old token")]);
    let admin = engine.find("admin").unwrap();
    for _ in 0..2 {
        assert_eq!(engine.refresh(&|a, c| node.record(a, c)).notes, [], "it was said at the start");
    }
    assert!(matches!(engine.why_fixed(), Some(Refused::ReadOnly(_))) && !node.file().exists());

    node.make_writable();
    assert_eq!(node.refresh(&engine), [""; 0]);
    assert_eq!((engine.why_fixed(), names(&node.open())), (None, vec!["admin".to_string()]));
    assert!(engine.is_current(&admin), "whoever signed in meanwhile goes on");
    assert_eq!(node.audited(), ["user.create admin by engine via engine"], "it is recorded once");
}

/// The lock is there from before, and the folder takes no new file.
#[test]
fn a_change_that_cannot_be_written_is_neither_recorded_nor_in_force() {
    let node = Node::new("no-new-file");
    let engine = node.open();
    node.add(&engine, &DESKTOP, "anna", Role::Admin).unwrap();
    node.audited();
    let before = node.text();
    fs::create_dir_all(node.dir.join(".users.json.tmp/something")).unwrap();
    let refused = node.add(&engine, &DESKTOP, "ben", Role::Viewer).unwrap_err();
    let path = node.file().display().to_string();
    assert!(matches!(&refused, Refused::ReadOnly(why) if why.contains(&path)), "{refused}");
    assert_eq!(engine.why_fixed(), Some(refused), "it is known before somebody tries");
    assert_eq!((node.audited().len(), names(&engine).len(), node.text()), (0, 1, before));
}

#[test]
fn accounts_that_came_while_the_file_was_locked_are_written_at_the_next_look() {
    let node = Node::new("locked-start");
    let held = FileLock::take(&node.dir.join("users.json.lock")).unwrap().unwrap();
    let engine = node.open();
    let said = node.start(&engine, &no_tokens(), &[("OPENTAG_API_TOKEN", "the old token")]);
    assert!(said.contains("in memory only until") && !said.contains("unset"), "{said}");
    let admin = engine.check("admin", "the old token").unwrap();
    assert_eq!(node.audited(), [""; 0]);
    drop(held);
    assert_eq!(node.refresh(&engine), [""; 0]);
    assert!(engine.is_current(&admin), "whoever signed in meanwhile stays");
    assert_eq!((names(&node.open()), node.audited().len()), (vec!["admin".to_string()], 1));
}

/// A file from outside, on a mount where the engine cannot write, with something of the command line in it.
#[test]
fn what_the_command_line_did_is_recorded_once_also_where_it_cannot_be_taken_out_of_the_file() {
    let node = Node::new("read-only-list");
    node.open().start(&no_tokens(), &|_| None, &|_, _| Ok(()));
    node.add(&node.open(), &CLI, "anna", Role::Admin).unwrap();
    node.make_read_only();
    let engine = node.open();
    for _ in 0..3 {
        node.refresh(&engine);
    }
    assert_eq!(node.audited(), ["user.create anna by root via cli"]);
    assert!(engine.check("anna", "the password of anna").is_some());
    node.make_writable();
    node.add(&engine, &DESKTOP, "ben", Role::Viewer).unwrap();
    node.refresh(&engine);
    assert_eq!(node.audited(), ["user.create ben by desktop via ui"]);
    assert!(!node.text().contains("done_by_command_line"));
}

/// The entries have the time in seconds: the second pair looks as the first one, which is recorded and still in the file.
#[test]
fn what_the_command_line_does_twice_within_a_second_is_recorded_twice() {
    let node = Node::new("twice");
    let engine = node.open();
    node.add(&engine, &DESKTOP, "anna", Role::Admin).unwrap();
    node.add(&engine, &DESKTOP, "olga", Role::Operator).unwrap();
    node.refresh(&engine);
    node.audited();
    let toggle = || {
        node.change(&node.open(), &CLI, "olga", disabled()).unwrap();
        node.change(&node.open(), &CLI, "olga", enabled_again()).unwrap();
    };
    for _ in 0..2 {
        toggle();
        node.make_read_only();
        for _ in 0..2 {
            node.refresh(&engine);
        }
        assert_eq!(node.audited(), ["user.change olga by root via cli"; 2]);
        node.make_writable();
    }
    // a change by the engine takes out of the file what is recorded, and nothing else
    toggle();
    node.add(&engine, &DESKTOP, "ben", Role::Viewer).unwrap();
    assert_eq!(node.audited(), ["user.create ben by desktop via ui"]);
    node.refresh(&engine);
    assert_eq!(node.audited(), ["user.change olga by root via cli"; 2]);
    assert!(!node.text().contains("done_by_command_line"));
}

#[test]
fn the_old_token_leaves_the_engines_own_file_when_it_is_no_password_any_more() {
    let node = Node::new("ui-env");
    let ui_env = node.dir.join(UI_ENV_FILE);
    let text = "# written by the engine\nOPENTAG_API_TOKEN=the old token\nOPS='of ops'\nOPENTAG_MQTT_PASSWORD=of the broker\nWALL=set by hand\n";
    fs::write(&ui_env, text).unwrap();
    let api = api(json!({"tokens": [
        {"name": "ops", "role": "operator", "token_env": "OPS"}, {"name": "wall", "token_env": "WALL"},
    ]}));
    let engine = node.open();
    let env = [("OPENTAG_API_TOKEN", "the old token"), ("OPS", "of ops"), ("WALL", "of the service")];
    let said = node.start(&engine, &api, &env);
    for (account, variable) in [("admin", "OPENTAG_API_TOKEN"), ("ops", "OPS")] {
        let what = format!("give {account} a new password, which takes {variable} out of {} as well", ui_env.display());
        assert!(said.contains(&what), "nobody finds it in the environment: {said}");
    }
    assert!(said.contains("unset WALL where the engine gets it from (it still holds a secret)"), "{said}");
    node.change(&engine, &CLI, "ops", role(Role::Viewer)).unwrap();
    assert_eq!(fs::read_to_string(&ui_env).unwrap(), text, "it is the password still");

    let admin = engine.find("admin").unwrap();
    engine
        .change_own_password(&signed_in(&admin), "the old token", "a new password", &|a, c| node.record(a, c))
        .unwrap();
    let edited = node.delete(&node.open(), &CLI, "ops").unwrap(); // the command line does it too
    assert_eq!(edited.notes, []);
    node.delete(&engine, &CLI, "wall").unwrap();
    let left = "# written by the engine\nOPENTAG_MQTT_PASSWORD=of the broker\nWALL=set by hand\n";
    assert_eq!(fs::read_to_string(&ui_env).unwrap(), left, "a line that was never the password of an account stays");
}

/// The engine looks at the file once a second, also while it changes that file itself.
#[test]
fn a_look_at_the_file_during_a_change_does_not_take_it_for_one_of_somebody_else() {
    let node = Node::new("beside");
    fs::write(node.dir.join(UI_ENV_FILE), "OPENTAG_API_TOKEN=the old token\n").unwrap();
    let engine = node.open();
    node.start(&engine, &no_tokens(), &[("OPENTAG_API_TOKEN", "the old token")]);
    let (admin, before) = (engine.find("admin").unwrap(), node.text());
    // the change is in the file of the accounts, and waits to take the token out of the other one
    let lock_file = node.dir.join(format!("{UI_ENV_FILE}.lock"));
    let held = FileLock::wait_private(&lock_file, None, Duration::ZERO).unwrap().unwrap();
    let nothing = |_: &Actor, _: &Change| Ok(());
    std::thread::scope(|s| {
        let changes = s.spawn(|| {
            engine.change_own_password(&signed_in(&admin), "the old token", "a new password", &nothing).unwrap()
        });
        // a change that failed has ended too, and says why below
        while node.text() == before && !changes.is_finished() {
            std::thread::yield_now();
        }
        assert_eq!(engine.refresh(&nothing).changed, [""; 0]);
        drop(held);
        assert_eq!(changes.join().unwrap().notes, []);
    });
    assert_eq!(engine.refresh(&nothing).changed, [""; 0]);
    assert_eq!(engine.find("admin").unwrap().person, admin.person);
    // what another program changes is told as before
    node.change(&node.open(), &CLI, "admin", password("from somebody else")).unwrap();
    assert_eq!(engine.refresh(&nothing).changed, ["admin"]);
    assert!(engine.find("admin").unwrap().person > admin.person);
}

#[test]
fn a_token_that_cannot_be_taken_out_of_the_engines_own_file_is_said() {
    let node = Node::new("ui-env-fixed");
    fs::write(node.dir.join(UI_ENV_FILE), "OPENTAG_API_TOKEN=the old token\n").unwrap();
    let engine = node.open();
    node.start(&engine, &no_tokens(), &[("OPENTAG_API_TOKEN", "the old token")]);
    fs::create_dir_all(node.dir.join(format!(".{UI_ENV_FILE}.tmp/something"))).unwrap();
    let notes = texts(&node.change(&engine, &CLI, "admin", password("a new password")).unwrap().notes);
    assert!(notes.contains("the old password of admin is still in the clear as OPENTAG_API_TOKEN"), "{notes}");
    assert!(engine.check("admin", "a new password").is_some(), "the change is made all the same");
}

#[test]
fn with_manage_users_command_line_the_api_changes_nothing_but_ones_own_password() {
    let node = Node::new("manage");
    let engine = node.open_as(ManageUsers::CommandLine);
    let first = engine.first_login("eve", "a good password", "ui", &|a, c| node.record(a, c));
    assert_eq!((first.unwrap_err(), engine.offers_first_login()), (Refused::CommandLineOnly, false));
    let anna = node.add(&engine, &CLI, "anna", Role::Admin).unwrap().account.unwrap();
    let me = signed_in(&anna);
    assert_eq!(node.add(&engine, &me, "eve", Role::Operator).unwrap_err(), Refused::CommandLineOnly);
    assert_eq!(node.change(&engine, &me, "anna", role(Role::Viewer)).unwrap_err(), Refused::CommandLineOnly);
    assert_eq!(node.delete(&engine, &me, "anna").unwrap_err(), Refused::CommandLineOnly);
    assert_eq!(engine.why_fixed(), Some(Refused::CommandLineOnly));
    engine.change_own_password(&me, "the password of anna", "a new password", &|a, c| node.record(a, c)).unwrap();
}

/// What root writes has the owner of the old file, also after a change of the engine's own env file. Only root can try it.
#[cfg(unix)]
#[test]
fn a_change_by_root_leaves_every_file_to_the_user_of_the_engine() {
    use std::os::unix::fs::{chown, MetadataExt};
    let node = Node::new("root");
    if fs::metadata(&node.dir).unwrap().uid() != 0 {
        return;
    }
    let owner = |file: &str| fs::metadata(node.dir.join(file)).map(|m| (m.uid(), m.gid())).unwrap();
    fs::write(node.dir.join(UI_ENV_FILE), "OPENTAG_API_TOKEN=the old token\nOTHER=x\n").unwrap();
    for file in ["node.yaml", UI_ENV_FILE] {
        chown(node.dir.join(file), Some(54_321), Some(54_322)).unwrap();
    }
    let engine = node.open();
    node.start(&engine, &no_tokens(), &[("OPENTAG_API_TOKEN", "the old token")]);
    node.change(&engine, &CLI, "admin", password("a new password")).unwrap();
    for file in ["users.json", "users.json.lock", UI_ENV_FILE] {
        assert_eq!(owner(file), (54_321, 54_322), "{file}");
    }
    assert_eq!(fs::read_to_string(node.dir.join(UI_ENV_FILE)).unwrap(), "OTHER=x\n");
}
