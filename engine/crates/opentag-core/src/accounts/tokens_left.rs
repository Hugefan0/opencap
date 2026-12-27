//! What is left of the API tokens (RFC 0005 section 7): the settings in `node.yaml` that name them and the variables that still hold
//! their secrets. Those are the passwords of accounts in the clear, so `check` and the log ask to take them away, but not before
//! the accounts are on the disk.

use std::borrow::Borrow;
use std::fmt::Display;
use std::path::Path;

use serde_json::Value as Json;

use super::facts::Facts;
use super::start::{account_of, DEFAULT_TOKEN};
use super::Accounts;
use crate::config::loader::{node_settings, NODE_FILE};
use crate::config::ui_env::{self, UI_ENV_FILE};
use crate::config::ApiCfg;
use crate::secrets;

const TOKEN_ENV: &str = "api.token_env";
const TOKENS: &str = "api.tokens";

/// The variables of an environment by their names.
type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Everything there is to say about them, for `check`: the engine that made the accounts is another program.
pub fn all(accounts: &Accounts, api: &ApiCfg, env: Env<'_>) -> Vec<String> {
    let users = accounts.users();
    let facts = Facts::of_file(accounts.place(), &users);
    let mut said = sentences(&facts, api, env);
    let named = named_of(api, accounts.place().config_dir());
    said.extend(named.filter_map(|(token, variable)| why_none(&facts, token, variable, true)));
    said
}

/// What became of an API token.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Became {
    /// The file has the account that was made of it, or had it until somebody deleted it.
    Account,
    /// Its account is in memory only, or no engine has started with this file yet: without the token there would be none.
    Unwritten,
    /// It gets no account, by what is in the file: the name was somebody's already.
    Nothing,
    /// It gets one at the first start with its variable.
    Waits,
    /// The engine has just made one of that name itself. As long as that is in memory only, the next start can go either way.
    Undecided,
}

impl Became {
    fn needs_its_token(self) -> bool {
        match self {
            Self::Account | Self::Nothing => false,
            Self::Unwritten | Self::Waits | Self::Undecided => true,
        }
    }
}

/// `None` for the default token when `node.yaml` does not name it and no start looks at its variable any more.
fn became(facts: &Facts<'_>, token: &str, is_named: bool) -> Option<Became> {
    let (file, in_force) = (facts.file, facts.in_force);
    let is_name_taken = file.awaits(token, is_named) && file.is_somebodys(&account_of(token));
    match () {
        () if file.is_account(token) => Some(Became::Account),
        () if file.is_without_account(token) || is_name_taken => Some(Became::Nothing),
        () if in_force.is_account(token) || in_force.tokens.is_none() => Some(Became::Unwritten),
        () if in_force.awaits(token, is_named) => Some(Became::Waits),
        () if in_force.is_without_account(token) => Some(Became::Undecided),
        () => None,
    }
}

/// Why this API token has no account, for the log and for `check`. `None` when there is one.
pub(super) fn why_none(facts: &Facts<'_>, token: &str, variable: &str, is_named: bool) -> Option<String> {
    let it = if token == DEFAULT_TOKEN { TOKEN_ENV } else { "it" };
    match became(facts, token, is_named)? {
        Became::Account | Became::Unwritten => None,
        Became::Nothing => {
            let wanted = account_of(token);
            let there = facts.file.find(&wanted).map_or(wanted.as_str(), |account| &account.name);
            let what_to_do = if is_named { format!("take {it} out of {NODE_FILE}") } else { format!("unset {variable}") };
            Some(format!(
                "the API token {token:?} is not valid any more: there was an account {there} already, so none is made of the token: \
                 {what_to_do}"
            ))
        }
        Became::Waits => Some(format!(
            "the API token {token:?} has no account. It gets one at the first start of the engine with {variable} set; if nobody \
             needs it, take {it} out of {NODE_FILE}"
        )),
        Became::Undecided => Some(format!("the API token {token:?} has no account: {variable} is not set")),
    }
}

/// Is `api.token_env` written in `node.yaml`? The variable has a name also when it is not.
pub(super) fn names_the_default_token(config_dir: &Path) -> bool {
    settings(config_dir).contains(&TOKEN_ENV)
}

/// The names of the API tokens that are written in `node.yaml`.
pub(super) fn named(config_dir: &Path) -> Vec<String> {
    let node = node_settings(config_dir).unwrap_or_default();
    let rows = node.get("api").and_then(|api| api.get("tokens")).and_then(Json::as_array);
    let listed = rows.into_iter().flatten().filter_map(|token| token.get("name")?.as_str());
    let default = names_the_default_token(config_dir).then_some(DEFAULT_TOKEN);
    default.into_iter().chain(listed).map(String::from).collect()
}

/// The tokens of `api` and their variables.
fn tokens(api: &ApiCfg) -> impl Iterator<Item = (&str, &str)> {
    let listed = api.tokens.iter().map(|token| (token.name.as_str(), token.token_env.as_str()));
    std::iter::once((DEFAULT_TOKEN, api.token_env.as_str())).chain(listed)
}

/// Those of them that are written in `node.yaml`.
fn named_of<'a>(api: &'a ApiCfg, config_dir: &Path) -> impl Iterator<Item = (&'a str, &'a str)> {
    let default = names_the_default_token(config_dir);
    tokens(api).filter(move |(name, _)| default || *name != DEFAULT_TOKEN)
}

fn is_set(env: Env<'_>, variable: &str) -> bool {
    env(variable).is_some_and(|value| !value.is_empty())
}

/// About those that became accounts: which of them are needed all the same, and what is left to do about the others.
pub(super) fn sentences(facts: &Facts<'_>, api: &ApiCfg, env: Env<'_>) -> Vec<String> {
    let place = facts.place;
    let written = settings(place.config_dir());
    let became = |name: &str| became(facts, name, name != DEFAULT_TOKEN || written.contains(&TOKEN_ENV));
    let is = |what: Became, name: &str| became(name) == Some(what);
    let quoted = |names: Vec<&str>| names.iter().map(|name| format!("{name:?}")).collect::<Vec<_>>();
    // where `node.yaml` names those of them, and their variables that are set
    let found = |what: Became| {
        let mut settings: Vec<String> = Vec::new();
        if written.contains(&TOKEN_ENV) && is(what, DEFAULT_TOKEN) {
            settings.push(TOKEN_ENV.into());
        }
        let these: Vec<&str> = api.tokens.iter().map(|t| t.name.as_str()).filter(|name| is(what, name)).collect();
        if written.contains(&TOKENS) && !these.is_empty() {
            let is_all = these.len() == api.tokens.len();
            settings.push(if is_all { TOKENS.into() } else { format!("{} of {TOKENS}", list(&quoted(these))) });
        }
        (settings, variables(tokens(api).filter(|(name, _)| is(what, name)), env))
    };

    // the variables may be set for the service only, so the settings alone are reason enough
    let (mut needed, their_variables) = found(Became::Unwritten);
    needed.extend(their_variables.into_iter().map(String::from));
    let needed = (!needed.is_empty()).then(|| {
        let what = format!(
            "the API tokens are still needed ({}): the accounts made of them are not in {} yet",
            list(&needed),
            place.file().display()
        );
        // the engine has tried, and says itself why it could not
        let is_tried = facts.in_force.tokens.is_some();
        let how = "The engine writes them there at its start; where it cannot, set api.users_file to a file that it can write";
        if is_tried { what } else { format!("{what}. {how}{}", facts.take_along()) }
    });

    let (settings, mut variables) = found(Became::Account);
    // two tokens can have the same one
    let is_needed =
        |(name, its): (&str, &str), variable| its == variable && became(name).is_some_and(Became::needs_its_token);
    variables.retain(|variable| !tokens(api).any(|token| is_needed(token, *variable)));
    // what the web UI of an older version stored is in a file of the engine, and nobody finds it in the environment
    let stored = ui_env::stored(place.config_dir()).unwrap_or_default();
    let is_stored = |name: &&str| secrets::of_environment(name).is_none() && stored.get(*name) == env(name).as_ref();
    let (stored, variables): (Vec<&str>, Vec<&str>) = variables.into_iter().partition(is_stored);
    let mut to_do = Vec::new();
    if !settings.is_empty() {
        to_do.push(format!("take {} out of {NODE_FILE}", list(&settings)));
    }
    if !variables.is_empty() {
        let one = variables.len() == 1;
        let (them, they) = if one { ("it", "it still holds a secret") } else { ("them", "they still hold secrets") };
        to_do.push(format!("unset {} where the engine gets {them} from ({they})", list(&variables)));
    }
    for name in stored {
        let file = place.config_dir().join(UI_ENV_FILE);
        let account = facts.file.accounts.iter().find(|a| a.token_env.as_deref() == Some(name));
        to_do.push(match account.map(|a| &a.name) {
            Some(account) => {
                format!("give {account} a new password, which takes {name} out of {} as well", file.display())
            }
            None => format!("take the line of {name} out of {}", file.display()),
        });
    }
    let named = named_of(api, place.config_dir()).map(|(name, _)| name);
    let others: Vec<&str> = named.filter(|name| !is(Became::Account, name)).collect();
    let but = if others.is_empty() { String::new() } else { format!(", but for {},", list(&quoted(others))) };
    let gone = (!to_do.is_empty()).then(|| {
        format!("the API tokens{but} are accounts now. When you are sure of the update, {}", to_do.join(", and "))
    });
    needed.into_iter().chain(gone).collect()
}

/// The variables of these tokens that are set, each once.
fn variables<'a>(tokens: impl Iterator<Item = (&'a str, &'a str)>, env: Env<'_>) -> Vec<&'a str> {
    let mut variables: Vec<&str> = Vec::new();
    for (_, name) in tokens {
        if !variables.contains(&name) && is_set(env, name) {
            variables.push(name);
        }
    }
    variables
}

/// The settings about tokens that are written in `node.yaml`, whether or not they say what the default is.
fn settings(config_dir: &Path) -> Vec<&'static str> {
    let node = node_settings(config_dir).unwrap_or_default();
    let is_there = |key: &str| node.get("api").and_then(|api| api.get(key)).is_some_and(|v| !v.is_null());
    [("token_env", TOKEN_ENV), ("tokens", TOKENS)]
        .into_iter()
        .filter(|(key, _)| is_there(key))
        .map(|(_, setting)| setting)
        .collect()
}

/// `a`, `a and b`, `a, b and c`.
fn list<T: Borrow<str> + Display>(names: &[T]) -> String {
    match names {
        [] => String::new(),
        [one] => one.to_string(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Cost, Place};
    use super::*;
    use crate::config::loader::node_from_text;
    use crate::config::ManageUsers;
    use serde_json::json;

    /// The sentence for a node with these lines under `api:` and these variables. `saved`: the engine made the accounts.
    fn said(name: &str, api: &str, set: &[&str], saved: bool) -> Option<String> {
        let mut said = said_of(name, api, set, saved.then(|| json!({"default": "admin", "ops": "ops"})));
        assert!(said.len() <= 1, "{said:?}");
        said.pop()
    }

    /// The same when this became of the tokens.
    fn said_of(name: &str, api: &str, set: &[&str], tokens: Option<Json>) -> Vec<String> {
        let dir = std::env::temp_dir().join(format!("opentag-tokens-left-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let text = format!("instance: plant-1\n{api}");
        std::fs::write(dir.join(NODE_FILE), &text).unwrap();
        let node = node_from_text(&text).unwrap();
        let env = |name: &str| set.contains(&name).then(|| "a secret".to_string());
        if let Some(tokens) = tokens {
            let users = json!({"version": 1, "tokens": tokens, "users": []});
            std::fs::write(dir.join("users.json"), users.to_string()).unwrap();
        }
        let accounts = Accounts::open(Place::new(&dir, None), ManageUsers::Api, Cost::FOR_TESTS);
        let said = all(&accounts, &node.api, &env);
        std::fs::remove_dir_all(&dir).unwrap();
        said
    }

    const BOTH: &str =
        "api:\n  token_env: MY_TOKEN\n  tokens:\n    - {name: ops, role: operator, token_env: OPS_TOKEN}\n";

    #[test]
    fn a_node_without_tokens_hears_nothing_of_them() {
        for saved in [true, false] {
            assert_eq!(said("none", "", &["OPS_TOKEN"], saved), None);
            assert_eq!(said("none", "api: {port: 8080}\n", &[], saved), None);
        }
    }

    #[test]
    fn once_the_accounts_are_on_the_disk_the_settings_and_the_secrets_are_named() {
        let all = said("all", BOTH, &["MY_TOKEN", "OPS_TOKEN", "OPENTAG_API_TOKEN"], true).unwrap();
        assert!(all.contains("take api.token_env and api.tokens out of node.yaml"), "{all}");
        assert!(all.contains("unset MY_TOKEN and OPS_TOKEN") && !all.contains("OPENTAG_API_TOKEN"), "{all}");
        assert!(!all.contains("a secret "), "{all}");

        let default = said("default", "", &["OPENTAG_API_TOKEN"], true).unwrap();
        assert!(default.contains("unset OPENTAG_API_TOKEN") && !default.contains("node.yaml"), "{default}");
        let settings = said("settings", "api: {token_env: OPENTAG_API_TOKEN}\n", &[], true).unwrap();
        assert!(settings.contains("take api.token_env out of node.yaml") && !settings.contains("unset"), "{settings}");
    }

    #[test]
    fn before_that_nobody_is_told_to_take_them_away() {
        for set in [&[][..], &["MY_TOKEN", "OPS_TOKEN"]] {
            let needed = said("needed", BOTH, set, false).unwrap();
            let users = format!("opentag-tokens-left-needed-{}", std::process::id())
                + std::path::MAIN_SEPARATOR_STR
                + "users.json";
            assert!(needed.contains("still needed") && needed.contains(&users), "{needed}");
            assert!(needed.contains("api.users_file") && !needed.contains("take "), "{needed}");
        }
        assert!(said("needed", "", &["OPENTAG_API_TOKEN"], false).unwrap().contains("(OPENTAG_API_TOKEN)"));
    }

    #[test]
    fn a_token_without_an_account_is_not_called_one_and_may_stay() {
        // the engine was started without its environment, or the tokens came into node.yaml later
        let all = said_of("nothing", BOTH, &["MY_TOKEN", "OPS_TOKEN"], Some(json!({})));
        let [default, ops] = &all[..] else { panic!("{all:?}") };
        assert!(default.contains(r#""default" has no account. It gets one at the first start"#), "{default}");
        assert!(default.contains("with MY_TOKEN set") && default.contains("take api.token_env out of"), "{default}");
        assert!(ops.contains(r#""ops" has no account"#) && ops.contains("with OPS_TOKEN set"), "{ops}");

        let two = BOTH.to_string() + "    - {name: wall, role: viewer, token_env: WALL_TOKEN}\n";
        let made = json!({"default": "admin", "ops": "ops"});
        let all = said_of("one", &two, &["MY_TOKEN", "OPS_TOKEN", "WALL_TOKEN"], Some(made));
        let [accounts, wall] = &all[..] else { panic!("{all:?}") };
        assert!(accounts.contains(r#"the API tokens, but for "wall", are accounts now"#), "{accounts}");
        assert!(accounts.contains(r#"take api.token_env and "ops" of api.tokens out of node.yaml"#), "{accounts}");
        assert!(accounts.contains("unset MY_TOKEN and OPS_TOKEN") && !accounts.contains("WALL_TOKEN"), "{accounts}");
        assert!(wall.contains(r#""wall" has no account"#) && wall.contains("with WALL_TOKEN set"), "{wall}");

        // a node that never named a token waits for none, whatever is set by now
        for set in [&[][..], &["OPENTAG_API_TOKEN"]] {
            assert_eq!(said_of("new", "", set, Some(json!({}))), [""; 0]);
        }
    }

    #[test]
    fn a_token_that_somebodys_account_stood_in_the_way_of_is_not_valid_and_not_called_an_account() {
        let all = said_of("taken", BOTH, &["MY_TOKEN", "OPS_TOKEN"], Some(json!({"default": "admin", "ops": null})));
        let [accounts, ops] = &all[..] else { panic!("{all:?}") };
        assert!(
            accounts.contains(r#"but for "ops", are accounts now"#) && !accounts.contains("OPS_TOKEN"),
            "{accounts}"
        );
        assert!(ops.contains(r#""ops" is not valid any more: there was an account ops already"#), "{ops}");
        assert!(ops.contains("take it out of node.yaml") && !ops.contains("gets one"), "{ops}");
    }
}
