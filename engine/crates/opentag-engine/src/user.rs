//! `opentag-engine user`: the accounts of this node (RFC 0005 section 8), for whoever can log on to its computer. It makes the
//! first account of a node without a screen, and replaces a password that was forgotten.
//!
//! It changes `users.json` itself, whether the engine runs or not. A running engine sees that within a second, and writes what was
//! done here to its audit log. The password is never an argument: other people on the computer could see it.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context as _, Result};
use clap::{Args, Subcommand};
use opentag_core::accounts::{
    name, password, Account, Accounts, By, Cost, Edited, NewAccount, OwnRole, Patch, Place, Refused,
};
use opentag_core::config::loader::{load_node, NODE_FILE, PROJECT_FILE};
use opentag_core::config::reader::ConfigReader;
use opentag_core::config::store;
use opentag_core::config::{Permission, Permissions, Right, Role, Stations};
use opentag_core::time::Timestamp;

/// More than any password has, so that a wrong file does not fill the memory.
const MAX_INPUT_BYTES: u64 = 64 * 1024;

#[derive(Subcommand)]
pub enum UserCmd {
    /// The accounts of this node.
    List,
    /// Make an account. The first one of a node has to be an admin.
    Add {
        name: String,
        /// viewer, operator, admin, or a role made with `opentag-engine role`: it holds for the whole node
        #[arg(long, default_value = "viewer", conflicts_with_all = ["read", "write", "edit"])]
        role: String,
        #[command(flatten)]
        access: AccessArgs,
        #[command(flatten)]
        password: PasswordArgs,
    },
    /// Give an account another password, also when the old one was forgotten.
    Password {
        name: String,
        #[command(flatten)]
        password: PasswordArgs,
    },
    /// Give an account another role: viewer, operator, admin, or one made with `opentag-engine role`.
    Role { name: String, role: String },
    /// Give an account access to some stations only, in the place of its role: all that it has from now on. A station is a channel of
    /// the project.
    Access {
        name: String,
        #[command(flatten)]
        access: AccessArgs,
    },
    /// Let a disabled account sign in again.
    Enable { name: String },
    /// Keep an account from signing in. What it has open ends.
    Disable { name: String },
    /// Delete an account.
    Remove { name: String },
}

/// Each can be given several times.
#[derive(Args)]
pub struct AccessArgs {
    /// A station whose values, alarms and history they see; `*` is all of them
    #[arg(long, value_name = "STATION")]
    read: Vec<String>,
    /// A station whose PLCs they write to, where a tag may be written by operators, and whose alarms they acknowledge
    #[arg(long, value_name = "STATION")]
    write: Vec<String>,
    /// A station whose devices and tags they change
    #[arg(long, value_name = "STATION")]
    edit: Vec<String>,
}

impl AccessArgs {
    /// The role that has this access; `None` when there is none.
    fn role(self) -> Result<Option<Role>> {
        if self.read.is_empty() && self.write.is_empty() && self.edit.is_empty() {
            return Ok(None);
        }
        let of = |names: Vec<String>, right| names.into_iter().map(move |name| (name, right));
        let given = of(self.read, Right::Read).chain(of(self.write, Right::Write)).chain(of(self.edit, Right::Edit));
        Ok(Some(Role::at(Stations::new(given).map_err(|why| anyhow!(why))?)))
    }
}

/// `North: read; South: read, write`.
fn access_text(stations: &Stations) -> String {
    let stations = stations.to_json();
    let rights = |rights: &serde_json::Value| {
        rights.as_array().into_iter().flatten().filter_map(|right| right.as_str()).collect::<Vec<_>>().join(", ")
    };
    let each = stations.as_object().into_iter().flatten().map(|(name, of)| format!("{name}: {}", rights(of)));
    each.collect::<Vec<_>>().join("; ")
}

#[derive(Args)]
pub struct PasswordArgs {
    /// Read the password from the standard input instead of asking for it
    #[arg(long)]
    password_stdin: bool,
    /// The account goes on with this password (for a script). Without it a person has to choose their own at the next sign-in
    #[arg(long)]
    keep_password: bool,
}

/// Returns the exit code.
pub fn command(config_dir: &Path, cmd: UserCmd) -> i32 {
    exit_code("user", run(config_dir, cmd))
}

/// Of `opentag-engine role`.
pub fn role_command(config_dir: &Path, cmd: RoleCmd) -> i32 {
    exit_code("role", run_role(config_dir, cmd))
}

fn exit_code(command: &str, done: Result<()>) -> i32 {
    match done {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{command}: {e:#}");
            1
        }
    }
}

/// The accounts of the node of this folder, and what is to be said after a change of them.
fn open(config_dir: &Path) -> Result<(Accounts, After)> {
    // a mistyped folder must not get accounts that no engine reads
    if ![NODE_FILE, PROJECT_FILE].iter().any(|document| store::has(config_dir, document)) {
        bail!("{} has no configuration: --config is the configuration folder of the engine", config_dir.display());
    }
    let node = load_node(config_dir)?;
    let place = Place::new(config_dir, node.api.users_file.as_deref());
    let is_new = !place.file().exists();
    let accounts = Accounts::open(place, node.api.manage_users, Cost::STANDARD);
    if let Some(problem) = accounts.overview().problem {
        bail!("{problem}");
    }
    let channels = ConfigReader::new(config_dir).list_channels().ok().map(|found| {
        let names = found["channels"].as_array().into_iter().flatten().filter_map(|channel| channel["name"].as_str());
        names.map(str::to_string).collect()
    });
    Ok((accounts, After { is_new, is_paired: node.redundancy.enabled, channels }))
}

struct After {
    is_new: bool,
    is_paired: bool,
    /// Of the project, when it can be read.
    channels: Option<Vec<String>>,
}

impl After {
    /// A station may be made later, and a typing error gives access to nothing.
    fn warn_of_unknown(&self, role: Role) {
        let Some(channels) = &self.channels else { return };
        for name in role.stations().into_iter().flat_map(Stations::names) {
            if !channels.iter().any(|channel| channel == name) {
                eprintln!("user: the project has no channel {name:?} now");
            }
        }
    }

    fn say(&self, accounts: &Accounts, done: &str) {
        println!("{done}");
        if let Some(who) = accounts.place().who_has_to_read_it(self.is_new) {
            eprintln!("user: {who}");
        }
        if self.is_paired {
            eprintln!(
                "user: this node is one of a redundant pair, and the other one has its own accounts and roles: make the change there too"
            );
        }
    }
}

fn run(config_dir: &Path, cmd: UserCmd) -> Result<()> {
    let (accounts, after) = open(config_dir)?;
    let user = os_user();
    let shell = Shell { accounts, by: By::CommandLine { user: &user, now: Timestamp::now() } };
    let done = match cmd {
        UserCmd::List => return shell.list(),
        UserCmd::Add { name, role, access, password } => {
            let role = match access.role()? {
                Some(role) => role,
                None => shell.role(&role)?,
            };
            after.warn_of_unknown(role);
            shell.add(name, role, &password)?
        }
        UserCmd::Password { name, password } => shell.password(&name, &password)?,
        UserCmd::Role { name, role } => {
            let role = shell.role(&role)?;
            let edited = shell.change(&name, Patch { role: Some(role), ..Patch::default() })?;
            shell.is_now(&edited, &name, &format!("has the role {}", role.as_str()))
        }
        UserCmd::Access { name, access } => {
            let Some(role) = access.role()? else {
                bail!("say which stations: --read, --write or --edit with the name of a channel, or \"*\" for all of them");
            };
            after.warn_of_unknown(role);
            let edited = shell.change(&name, Patch { role: Some(role), ..Patch::default() })?;
            let access = role.stations().map(access_text).unwrap_or_default();
            shell.is_now(&edited, &name, &format!("has access to stations ({access})"))
        }
        UserCmd::Enable { name } => {
            let edited = shell.change(&name, Patch { enabled: Some(true), ..Patch::default() })?;
            shell.is_now(&edited, &name, "is enabled")
        }
        UserCmd::Disable { name } => {
            let edited = shell.change(&name, Patch { enabled: Some(false), ..Patch::default() })?;
            shell.is_now(&edited, &name, "is disabled")
        }
        UserCmd::Remove { name } => {
            let name = shell.there(&name)?.name;
            shell.say(&shell.accounts.delete(&shell.by, &name, &no_audit_log)?);
            format!("the account {name} is deleted")
        }
    };
    after.say(&shell.accounts, &done);
    Ok(())
}

#[derive(Subcommand)]
pub enum RoleCmd {
    /// The roles of this node, and what each may do.
    List,
    /// What a role can be given.
    Permissions,
    /// Make a role.
    Add {
        /// Small letters a to z, digits, - and _
        name: String,
        /// The permissions, for example `alarms.ack,plc.write`. Every role reads
        #[arg(long, value_delimiter = ',')]
        may: Vec<String>,
        /// What the role is for
        #[arg(long, default_value = "")]
        description: String,
    },
    /// Give a role other permissions. Whoever has it is signed out.
    Set {
        name: String,
        /// All its permissions from now on
        #[arg(long, value_delimiter = ',', conflicts_with_all = ["add", "remove"])]
        may: Option<Vec<String>>,
        /// Permissions it gets besides those it has
        #[arg(long, value_delimiter = ',')]
        add: Vec<String>,
        /// Permissions it loses
        #[arg(long, value_delimiter = ',')]
        remove: Vec<String>,
        #[arg(long)]
        description: Option<String>,
    },
    /// Delete a role that no account has.
    Remove { name: String },
}

/// The arguments of `opentag-engine role`.
#[derive(Args)]
pub struct RoleArgs {
    /// The configuration folder of the engine
    #[arg(short, long, global = true, default_value = "config")]
    pub config: PathBuf,
    #[command(subcommand)]
    pub cmd: RoleCmd,
}

fn permissions(names: &[String]) -> Result<Permissions> {
    let names = names.iter().map(|name| name.trim()).filter(|name| !name.is_empty());
    Permissions::named(names)
        .map_err(|unknown| anyhow!("there is no permission {unknown:?}, only {}", Permissions::ALL.names().join(", ")))
}

fn own_role(name: &str, may: Permissions, description: String) -> Result<OwnRole> {
    let role = Role::new(name, may).map_err(Refused::BadRole)?;
    Ok(OwnRole { role, description })
}

fn run_role(config_dir: &Path, cmd: RoleCmd) -> Result<()> {
    if matches!(cmd, RoleCmd::Permissions) {
        for one in Permission::ALL {
            println!("{:<14} {}", one.as_str(), one.about());
        }
        return Ok(());
    }
    let (accounts, after) = open(config_dir)?;
    let user = os_user();
    let by = By::CommandLine { user: &user, now: Timestamp::now() };
    let done = match cmd {
        RoleCmd::List | RoleCmd::Permissions => {
            println!("{:<20} {:<9} PERMISSIONS", "NAME", "ACCOUNTS");
            let all = Role::BUILT_IN.into_iter().chain(accounts.own_roles().into_iter().map(|own| own.role));
            let used = accounts.list();
            for role in all {
                let count = used.iter().filter(|account| account.role == role).count();
                println!("{:<20} {count:<9} {}", role.as_str(), role.may().names().join(","));
            }
            return Ok(());
        }
        RoleCmd::Add { name, may, description } => {
            let new = own_role(&name, permissions(&may)?, description)?;
            accounts.create_role(&by, &new, &no_audit_log)?;
            format!("the role {name} is made: {}", new.role.may().names().join(", "))
        }
        RoleCmd::Set { name, may, add, remove, description } => {
            let is_it = |own: &OwnRole| own.role.as_str() == name;
            let Some(was) = accounts.own_roles().into_iter().find(is_it) else {
                bail!(match Role::built_in(&name) {
                    Some(_) => Refused::BuiltIn(name),
                    None => Refused::UnknownRole(name),
                });
            };
            let base = may.as_deref().map_or(Ok(was.role.may()), permissions)?;
            let now = Permissions::of_both(base.without(permissions(&remove)?), permissions(&add)?);
            let new = own_role(&name, now, description.unwrap_or(was.description))?;
            let edited = accounts.change_role(&by, &new, &no_audit_log)?;
            let when = if edited.is_changed { "now" } else { "already" };
            format!("the role {name} has {when}: {}", new.role.may().names().join(", "))
        }
        RoleCmd::Remove { name } => {
            accounts.delete_role(&by, &name, &no_audit_log)?;
            format!("the role {name} is deleted")
        }
    };
    after.say(&accounts, &done);
    Ok(())
}

struct Shell<'a> {
    accounts: Accounts,
    by: By<'a>,
}

impl Shell<'_> {
    fn role(&self, name: &str) -> Result<Role, Refused> {
        self.accounts.role(name).ok_or_else(|| Refused::UnknownRole(name.into()))
    }

    fn list(&self) -> Result<()> {
        let all = self.accounts.list();
        if all.is_empty() {
            println!("no accounts in {}", self.accounts.place().file().display());
            return Ok(());
        }
        println!("{:<32} {:<12} {:<9} PASSWORD", "NAME", "ROLE", "STATE");
        for account in all {
            let state = if account.enabled { "enabled" } else { "disabled" };
            let password = match &account {
                a if a.change_password => "has to be changed",
                a if a.password_was_token() => "the API token of before",
                _ => "",
            };
            let line = format!("{:<32} {:<12} {state:<9} {password}", account.name, account.role.as_str());
            println!("{}", line.trim_end());
            if let Some(stations) = account.role.stations() {
                println!("    {}", access_text(stations));
            }
        }
        Ok(())
    }

    fn add(&self, name: String, role: Role, args: &PasswordArgs) -> Result<String> {
        // nobody types a password twice to hear that the name is no good
        name::check(&name).map_err(Refused::BadName)?;
        if let Some(there) = self.accounts.find(&name) {
            bail!(Refused::NameTaken(there.name));
        }
        if !role.is_admin() && !self.accounts.overview().has_admin {
            bail!("{} (--role admin)", Refused::FirstAdmin);
        }
        let password = args.password(&name)?;
        let new = NewAccount { name: name.clone(), role, password, change_password: args.change_password() };
        let edited = self.accounts.create(&self.by, &new, &no_audit_log)?;
        self.say(&edited);
        let then = must_change(edited.account.as_ref());
        Ok(format!("the account {name} is made: {}{then}", role.as_str()))
    }

    fn password(&self, name: &str, args: &PasswordArgs) -> Result<String> {
        let name = self.there(name)?.name;
        let password = Some(args.password(&name)?);
        let patch = Patch { password, change_password: args.change_password(), ..Patch::default() };
        let edited = self.change(&name, patch)?;
        Ok(format!("the account {name} has a new password{}", must_change(edited.account.as_ref())))
    }

    fn change(&self, name: &str, patch: Patch) -> Result<Edited> {
        let edited = self.accounts.change(&self.by, name, &patch, &no_audit_log)?;
        self.say(&edited);
        Ok(edited)
    }

    fn there(&self, name: &str) -> Result<Account, Refused> {
        self.accounts.find(name).ok_or_else(|| Refused::Unknown(name.into()))
    }

    fn is_now(&self, edited: &Edited, typed: &str, what: &str) -> String {
        let name = edited.account.as_ref().map_or(typed, |account| &account.name);
        let when = if edited.is_changed { "now" } else { "already" };
        format!("the account {name} {what} {when}")
    }

    fn say(&self, edited: &Edited) {
        for note in &edited.notes {
            eprintln!("user: {}", note.text);
        }
    }
}

fn must_change(account: Option<&Account>) -> &'static str {
    match account {
        Some(account) if account.change_password => ". It has to choose its own password at the next sign-in",
        _ => "",
    }
}

/// The command line leaves what it did in `users.json`, and the engine writes that to the audit log.
fn no_audit_log(_: &opentag_core::config::audit::Actor, _: &opentag_core::config::audit::Change) -> Result<(), String> {
    Ok(())
}

impl PasswordArgs {
    /// `None` leaves it to the rule: yes, but not for the first account.
    fn change_password(&self) -> Option<bool> {
        self.keep_password.then_some(false)
    }

    fn password(&self, name: &str) -> Result<String> {
        if self.password_stdin {
            return from_input(std::io::stdin().lock());
        }
        let ask = |prompt: String| {
            rpassword::prompt_password(prompt)
                .context("cannot ask for the password without a terminal: use --password-stdin")
        };
        let password = ask(format!("Password for {name}: "))?;
        password::check(&password, name).map_err(Refused::BadPassword)?;
        if ask("The same again: ".into())? != password {
            bail!("the two passwords are not the same");
        }
        Ok(password)
    }
}

/// The input without the line break that `echo` puts behind it.
fn from_input(input: impl std::io::Read) -> Result<String> {
    let mut text = String::new();
    input.take(MAX_INPUT_BYTES).read_to_string(&mut text).context("cannot read the password from the input")?;
    let text = text.strip_suffix('\n').unwrap_or(&text);
    Ok(text.strip_suffix('\r').unwrap_or(text).to_string())
}

/// Who runs this, for the audit log. With `sudo` that is who called it.
pub fn os_user() -> String {
    let names = ["SUDO_USER", "USER", "USERNAME", "LOGNAME"].into_iter().filter_map(|name| std::env::var(name).ok());
    names.into_iter().find(|name| !name.is_empty()).unwrap_or_else(|| "cli".into())
}

/// The arguments of `opentag-engine user`.
#[derive(Args)]
pub struct UserArgs {
    /// The configuration folder of the engine
    #[arg(short, long, global = true, default_value = "config")]
    pub config: PathBuf,
    #[command(subcommand)]
    pub cmd: UserCmd,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_from_the_input_loses_one_line_break_and_nothing_else() {
        for (input, password) in
            [("abc", "abc"), ("abc\n", "abc"), ("abc\r\n", "abc"), (" a b \n\n", " a b \n"), ("", "")]
        {
            assert_eq!(from_input(input.as_bytes()).unwrap(), password);
        }
        assert!(from_input(&b"\xff\xfe"[..]).is_err());
    }
}
