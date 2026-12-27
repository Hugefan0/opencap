//! `opentag-engine user` as a person or a script runs it (RFC 0005 section 8): what it prints, its exit code, and what is in
//! `users.json` afterwards. The rules it enforces are tested in `opentag-core`.

use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};

struct Node(PathBuf);

impl Node {
    fn new(name: &str, node_yaml: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("opentag-user-cli-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("cfg")).unwrap();
        fs::write(dir.join("cfg/node.yaml"), node_yaml).unwrap();
        Self(dir)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_opentag-engine"));
        command.arg("user").args(args).arg("--config").arg(self.0.join("cfg"));
        command.env("SUDO_USER", "carl").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        command
    }

    /// Runs it with this on its input: the exit code, and what it printed to the output and to the errors.
    fn run(&self, args: &[&str], input: &str) -> (i32, String, String) {
        without_root(said(run(&mut self.command(args), input)))
    }

    fn ok(&self, args: &[&str], input: &str) -> String {
        let (code, out, err) = self.run(args, input);
        assert_eq!((code, err.as_str()), (0, ""), "{args:?}");
        out
    }

    fn users(&self) -> Value {
        serde_json::from_str(&fs::read_to_string(self.0.join("cfg/users.json")).unwrap()).unwrap()
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(command: &mut Command, input: &str) -> Output {
    let mut child = command.spawn().unwrap();
    // a command that refuses at once does not read it
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

fn said(output: Output) -> (i32, String, String) {
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
    (output.status.code().unwrap(), text(output.stdout), text(output.stderr))
}

/// Without what it says to root, who may run the tests: the folder is root's then.
fn without_root((code, out, err): (i32, String, String)) -> (i32, String, String) {
    (code, out, err.split_inclusive('\n').filter(|line| !line.contains("belongs to root")).collect())
}

const PLAIN: &str = "instance: plant-1\n";

#[test]
fn accounts_are_made_changed_listed_and_removed() {
    let node = Node::new("life", PLAIN);
    assert!(node.ok(&["list"], "").contains("no accounts in "));
    let made = node.ok(&["add", "Anna", "--role", "admin", "--password-stdin"], "a good password\n");
    assert_eq!(made, "the account Anna is made: admin\n", "the first account never has to change its password");
    let made = node.ok(&["add", "ben", "--password-stdin"], "another password\n");
    assert_eq!(made, "the account ben is made: viewer. It has to choose its own password at the next sign-in\n");
    node.ok(&["add", "script", "--role", "operator", "--password-stdin", "--keep-password"], "of the script\n");
    assert_eq!(
        node.ok(&["list"], "").lines().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).collect::<Vec<_>>(),
        [
            "NAME ROLE STATE PASSWORD",
            "Anna admin enabled",
            "ben viewer enabled has to be changed",
            "script operator enabled",
        ]
    );
    assert_eq!(node.ok(&["role", "BEN", "operator"], ""), "the account ben has the role operator now\n");
    assert_eq!(node.ok(&["role", "ben", "operator"], ""), "the account ben has the role operator already\n");
    assert_eq!(node.ok(&["disable", "script"], ""), "the account script is disabled now\n");
    assert_eq!(node.ok(&["enable", "script"], ""), "the account script is enabled now\n");
    let changed = node.ok(&["password", "BEN", "--password-stdin", "--keep-password"], "a third password\n");
    assert_eq!(changed, "the account ben has a new password\n");
    assert_eq!(node.ok(&["remove", "SCRIPT"], ""), "the account script is deleted\n");

    let users = node.users();
    let names: Vec<_> = users["users"].as_array().unwrap().iter().map(|u| u["name"].as_str().unwrap()).collect();
    assert_eq!((names, users.get("tokens")), (vec!["Anna", "ben"], None), "no engine has started yet");
    assert!(users["users"][0]["password"].as_str().unwrap().starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
    // what the engine will write to its audit log, and nothing for the change that was none
    let done: Vec<_> = users["done_by_command_line"].as_array().unwrap().iter().collect();
    let said: Vec<_> = done.iter().map(|d| [&d["action"], &d["account"]].map(|v| v.as_str().unwrap())).collect();
    let expected = [
        ["user.create", "Anna"],
        ["user.create", "ben"],
        ["user.create", "script"],
        ["user.change", "ben"],
        ["user.change", "script"],
        ["user.change", "script"],
        ["user.password", "ben"],
        ["user.delete", "script"],
    ];
    assert_eq!(said, expected);
    assert!(done.iter().all(|d| d["user"] == "carl" && d["time"].as_str().is_some_and(|t| t.ends_with('Z'))));
    assert!(!users.to_string().contains("good password") && !node.0.join("data").exists(), "it writes no audit log");
}

#[test]
fn what_is_refused_says_why_and_ends_with_1() {
    let node = Node::new("refused", PLAIN);
    let refused = |args: &[&str], input: &str, why: &str| {
        let (code, out, err) = node.run(args, input);
        assert_eq!((code, out.as_str()), (1, ""), "{args:?}: {err}");
        assert!(err.starts_with("user: ") && err.contains(why), "{args:?}: {err}");
        assert!(!err.contains("secret"), "{err}");
    };
    let good = "a secret password\n";
    refused(&["add", "olga", "--role", "operator", "--password-stdin"], good, "there is no enabled admin");
    refused(&["add", "system", "--role", "admin", "--password-stdin"], good, "reserved");
    refused(&["add", "a b", "--role", "admin", "--password-stdin"], good, "letters a to z");
    refused(&["add", "anna", "--role", "admin", "--password-stdin"], "secret\n", "10 to 256 characters");
    refused(&["add", "anna", "--role", "admin", "--password-stdin"], "", "10 to 256 characters");
    assert!(!node.0.join("cfg/users.json").exists());

    node.ok(&["add", "anna", "--role", "admin", "--password-stdin"], good);
    let before = node.users();
    refused(&["add", "ANNA", "--password-stdin"], good, "there is an account anna already");
    refused(&["password", "anna", "--password-stdin"], good, "has this password already");
    refused(&["password", "zoe", "--password-stdin"], good, "there is no account \"zoe\"");
    refused(&["role", "zoe", "admin"], "", "there is no account \"zoe\"");
    refused(&["role", "anna", "root"], "", "there is no role \"root\"");
    refused(&["remove", "zoe"], "", "there is no account \"zoe\"");
    refused(&["remove", "anna"], "", "the only enabled admin");
    refused(&["disable", "anna"], "", "the only enabled admin");
    refused(&["role", "anna", "viewer"], "", "the only enabled admin");
    assert_eq!(node.users(), before);

    fs::write(node.0.join("cfg/users.json"), "{\"version\": 7}").unwrap();
    for args in [&["list"][..], &["enable", "anna"], &["add", "eve", "--role", "admin", "--password-stdin"]] {
        refused(args, good, "a newer version of OpenTag");
    }
    assert_eq!(fs::read_to_string(node.0.join("cfg/users.json")).unwrap(), "{\"version\": 7}");

    // clap has the word for what is no command
    for args in [&["add"][..], &["add", "eve", "a password"], &["rename", "anna", "eve"]] {
        assert_eq!(node.run(args, "").0, 2, "{args:?}");
    }
}

/// The only way to a role that turns PLC writes on: nobody in the web UI has the permission to begin with.
#[test]
fn a_role_is_made_changed_given_and_deleted() {
    let node = Node::new("roles", PLAIN);
    let role = |args: &[&str]| {
        let done = std::process::Command::new(env!("CARGO_BIN_EXE_opentag-engine"))
            .arg("role")
            .args(args)
            .arg("--config")
            .arg(node.0.join("cfg"))
            .output()
            .unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (done.status.code().unwrap(), text(&done.stdout), text(&done.stderr))
    };
    let good = "a secret password\n";
    node.ok(&["add", "anna", "--role", "admin", "--password-stdin"], good);
    let made = role(&["add", "lead", "--may", "plc.write,writes.switch", "--description", "of a shift"]);
    assert_eq!((made.0, made.1.as_str()), (0, "the role lead is made: read, plc.write, writes.switch\n"), "{}", made.2);
    node.ok(&["add", "zoe", "--role", "lead", "--password-stdin"], good);
    let set = role(&["set", "lead", "--add", "alarms.ack", "--remove", "plc.write"]);
    assert_eq!(set.1, "the role lead has now: read, alarms.ack, writes.switch\n", "{}", set.2);
    let list = role(&["list"]).1;
    assert!(list.lines().count() == 5 && list.contains("read,alarms.ack,writes.switch"), "{list}");
    assert!(role(&["permissions"]).1.contains("node.settings"));
    for (args, why) in [
        (&["remove", "lead"][..], "accounts have this role: zoe"),
        (&["add", "admin"], "built in"),
        (&["add", "x", "--may", "root"], "no permission \"root\""),
        (&["set", "nobody", "--add", "read"], "no role \"nobody\""),
    ] {
        let (code, _, err) = role(args);
        assert!(code == 1 && err.starts_with("role: ") && err.contains(why), "{args:?}: {err}");
    }
    node.ok(&["role", "zoe", "viewer"], "");
    assert_eq!(role(&["remove", "lead"]).0, 0);
}

#[test]
fn a_folder_that_is_no_configuration_gets_no_accounts() {
    let node = Node::new("folder", PLAIN);
    fs::remove_file(node.0.join("cfg/node.yaml")).unwrap();
    let (code, _, err) = node.run(&["add", "anna", "--role", "admin", "--password-stdin"], "a good password");
    assert!(code == 1 && err.contains("has no configuration") && err.contains("--config"), "{err}");
    assert_eq!(fs::read_dir(node.0.join("cfg")).unwrap().count(), 0);

    fs::write(node.0.join("cfg/node.yaml"), "api: {usersfile: x}\n").unwrap();
    let (code, _, err) = node.run(&["list"], "");
    assert!(code == 1 && err.contains("usersfile"), "{err}");
}

#[test]
fn the_file_is_found_from_any_folder_and_the_command_line_is_always_allowed() {
    let node = Node::new("elsewhere", "api: {users_file: ../state/people.json, manage_users: command_line}\n");
    let mut command = Command::new(env!("CARGO_BIN_EXE_opentag-engine"));
    command
        .args(["user", "--config", "cfg", "add", "anna", "--role", "admin", "--password-stdin"])
        .current_dir(&node.0);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let (code, _, err) = without_root(said(run(&mut command, "a good password")));
    assert_eq!((code, err.as_str()), (0, ""));
    assert!(node.0.join("state/people.json").exists() && !node.0.join("cfg/users.json").exists());
    assert!(node.ok(&["list"], "").contains("anna"));
}

#[test]
fn on_a_node_of_a_pair_each_change_says_that_the_other_one_has_its_own_accounts() {
    let node = Node::new("pair", PAIR);
    let add = ["add", "anna", "--role", "admin", "--password-stdin"];
    let (code, _, err) = node.run(&add, "a good password");
    assert!(code == 0 && err.contains("redundant pair") && err.contains("there too"), "{err}");
    let (_, _, err) = node.run(&["password", "anna", "--password-stdin"], "another password");
    assert!(err.contains("redundant pair"), "{err}");
    assert_eq!(node.run(&["list"], "").2, "", "looking is no change");
}

const PAIR: &str = "instance: plant-1\nredundancy: {enabled: true, pair: p1, priority: primary, peer: '192.0.2.2:4850', secret_env: PAIR}\n";

/// `check` reads the same file, and its exit code tells a script that nobody could sign in.
#[test]
fn check_says_what_is_left_of_the_tokens_and_fails_when_the_accounts_cannot_be_read() {
    let node = Node::new("check", "api: {token_env: ADMIN_TOKEN}\n");
    fs::write(node.0.join("cfg/project.json"), r#"{"version": 2, "channels": []}"#).unwrap();
    fs::write(node.0.join("cfg/opentag.ui.env"), "ADMIN_TOKEN=a secret token\n").unwrap();
    let check_with = |env: &[(&str, &str)]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_opentag-engine"));
        command.arg("check").arg("--config").arg(node.0.join("cfg")).envs(env.iter().copied());
        said(command.stdin(Stdio::null()).output().unwrap())
    };
    let check = || check_with(&[]);
    let (code, out, _) = check();
    assert!(
        code == 0 && out.contains("WARNING: the API tokens are still needed (api.token_env and ADMIN_TOKEN)"),
        "{out}"
    );

    let converted = json!({"version": 1, "tokens": {"default": "admin"}, "users": []}).to_string();
    fs::write(node.0.join("cfg/users.json"), converted).unwrap();
    let (code, out, _) = check();
    // one part at a time: Windows shows a path with the separator that was typed
    let file = node.0.join("cfg").join("opentag.ui.env");
    let line = format!("and take the line of ADMIN_TOKEN out of {}", file.display());
    assert!(code == 0 && out.contains("take api.token_env out of node.yaml, ") && out.contains(&line), "{out}");
    assert!(!out.contains("a secret token") && !out.contains("unset"), "no environment has it: {out}");
    let (code, out, _) = check_with(&[("ADMIN_TOKEN", "a secret token")]);
    assert!(code == 0 && out.contains("take api.token_env out of node.yaml, and unset ADMIN_TOKEN"), "{out}");
    assert!(!out.contains("a secret token"));

    fs::write(node.0.join("cfg/users.json"), "").unwrap();
    let (code, _, err) = check();
    assert!(code == 1 && err.contains("accounts error: cannot understand") && err.contains("users.json"), "{err}");
}

/// Each is a process of its own, as when a script makes the accounts of a plant.
#[test]
fn many_at_once_lose_no_account() {
    let node = Node::new("many", PLAIN);
    node.ok(&["add", "anna", "--role", "admin", "--password-stdin"], "a good password");
    let names: Vec<String> = (0..12).map(|n| format!("user{n}")).collect();
    let children: Vec<_> = names
        .iter()
        .map(|name| {
            let mut child = node.command(&["add", name, "--password-stdin"]).spawn().unwrap();
            child.stdin.take().unwrap().write_all(b"a good password").unwrap();
            child
        })
        .collect();
    for child in children {
        let (code, _, err) = without_root(said(child.wait_with_output().unwrap()));
        assert_eq!((code, err.as_str()), (0, ""));
    }
    let users = node.users();
    assert_eq!(users["users"].as_array().unwrap().len(), 13);
    assert_eq!(users["done_by_command_line"].as_array().unwrap().len(), 13);
}

/// `setsid` starts it without a terminal, also when somebody runs the tests in one.
#[cfg(target_os = "linux")]
#[test]
fn without_a_terminal_it_names_the_way_that_needs_none() {
    let node = Node::new("no-terminal", PLAIN);
    let mut command = Command::new("setsid");
    command.args([
        "--wait",
        env!("CARGO_BIN_EXE_opentag-engine"),
        "user",
        "add",
        "anna",
        "--role",
        "admin",
        "--config",
    ]);
    command.arg(node.0.join("cfg")).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let (code, _, err) = said(run(&mut command, "a good password"));
    assert!(code == 1 && err.contains("--password-stdin"), "{err}");
    assert!(!node.0.join("cfg/users.json").exists());
}

/// `sudo opentag-engine user add` on an installed node, whose folder is root's and whose engine runs as a user of its own. The tests
/// can only try it as root.
#[cfg(unix)]
#[test]
fn what_root_makes_can_be_read_by_the_user_of_the_engine_or_it_says_who_has_to() {
    use std::os::unix::fs::{chown, MetadataExt, PermissionsExt};
    let node = Node::new("root", PLAIN);
    let cfg = node.0.join("cfg");
    let owner = |path: &std::path::Path| fs::metadata(path).map(|m| (m.uid(), m.gid())).unwrap();
    if owner(&cfg).0 != 0 {
        return;
    }
    let add =
        |name| said(run(&mut node.command(&["add", name, "--role", "admin", "--password-stdin"]), "a good password"));
    let (code, _, err) = add("anna");
    let file = cfg.join("users.json").display().to_string();
    assert!(code == 0 && err.contains("belongs to root") && err.contains(&format!("chown <user> {file}")), "{err}");

    for file in ["users.json", "users.json.lock"] {
        fs::remove_file(cfg.join(file)).unwrap();
    }
    fs::set_permissions(&cfg, fs::Permissions::from_mode(0o1775)).unwrap();
    chown(cfg.join("node.yaml"), Some(54_321), Some(54_322)).unwrap();
    for name in ["anna", "ben"] {
        let (code, _, err) = add(name);
        assert_eq!((code, err.as_str()), (0, ""));
        for file in ["users.json", "users.json.lock"] {
            assert_eq!(owner(&cfg.join(file)), (54_321, 54_322), "{file}");
        }
    }
}

#[test]
fn access_is_given_by_station() {
    let node = Node::new("stations", PLAIN);
    let project =
        r#"{"version": 2, "channels": [{"name": "North", "devices": []}, {"name": "South 2", "devices": []}]}"#;
    fs::write(node.0.join("cfg/project.json"), project).unwrap();
    node.ok(&["add", "anna", "--role", "admin", "--password-stdin"], "a good password\n");
    let args = ["add", "ben", "--read", "North", "--write", "South 2", "--password-stdin", "--keep-password"];
    node.ok(&args, "another password\n");
    assert_eq!(node.users()["users"][1]["stations"], json!({"North": ["read"], "South 2": ["read", "write"]}));
    assert!(node.ok(&["list"], "").contains("North: read; South 2: read, write"));
    // all that it has from now on; a station that is not there is said, and may be made later
    let (code, _, err) = node.run(&["access", "BEN", "--edit", "Nowhere"], "");
    assert!(code == 0 && err.contains("no channel \"Nowhere\""), "{err}");
    assert_eq!(node.users()["users"][1]["stations"], json!({"Nowhere": ["read", "edit"]}));
    node.ok(&["access", "ben", "--read", "*"], "");
    for wrong in [
        vec!["access", "ben"],
        vec!["access", "ben", "--read", "North/PLC"],
        vec!["access", "nobody", "--read", "*"],
        vec!["role", "ben", "stations"],
    ] {
        let (code, _, err) = node.run(&wrong, "");
        assert!(code != 0 && !err.is_empty(), "{wrong:?}");
    }
    node.ok(&["role", "ben", "viewer"], "");
    assert!(node.users()["users"][1].get("stations").is_none());
}
