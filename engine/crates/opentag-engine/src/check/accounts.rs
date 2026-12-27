//! What `check` says about the user accounts (RFC 0005): that nobody can sign in with the file as it is, and what is left of the API
//! tokens they came from.

use std::io::ErrorKind;
use std::path::Path;

use opentag_core::accounts::{tokens_left, Accounts, Cost, Place};
use opentag_core::config::ApiCfg;

#[derive(Debug, Default, PartialEq)]
pub struct Said {
    /// The check fails.
    pub error: Option<String>,
    pub warning: Option<String>,
}

pub fn check(config_dir: &Path, api: &ApiCfg, env: &dyn Fn(&str) -> Option<String>) -> Said {
    let place = Place::new(config_dir, api.users_file.as_deref());
    let accounts = Accounts::open(place, api.manage_users, Cost::STANDARD);
    let file = accounts.place().file();
    if let Some(problem) = accounts.overview().problem {
        // the file is private, so this is no news when somebody else than the engine's user runs the check
        let is_private = std::fs::File::open(file).is_err_and(|e| e.kind() == ErrorKind::PermissionDenied);
        return if is_private {
            Said { warning: Some(format!("the accounts are not checked: {problem}")), error: None }
        } else {
            Said { error: Some(format!("{problem}. Nobody can sign in")), warning: None }
        };
    }
    let of_tokens = tokens_left::all(&accounts, api, env);
    Said { warning: (!of_tokens.is_empty()).then(|| of_tokens.join(". ")), error: None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentag_core::config::loader::load_node;

    #[test]
    fn the_tokens_can_go_once_their_accounts_are_on_the_disk() {
        let dir = std::env::temp_dir().join(format!("opentag-check-accounts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let node = "api:\n  tokens: [{name: ops, role: admin, token_env: OPS}]\n";
        std::fs::write(dir.join("node.yaml"), node).unwrap();
        let api = load_node(&dir).unwrap().api;
        let env = |name: &str| (name == "OPS").then(|| "a secret token".to_string());
        let said = || {
            let Said { error, warning } = check(&dir, &api, &env);
            assert!(error.is_none(), "{error:?}");
            warning.unwrap()
        };
        assert!(said().contains("still needed (api.tokens and OPS)"), "{}", said());

        let engine = Accounts::open(Place::new(&dir, None), api.manage_users, Cost::FOR_TESTS);
        engine.start(&api, &env, &|_, _| Ok(()));
        assert!(said().contains("take api.tokens out of node.yaml, and unset OPS"), "{}", said());
        let without = ApiCfg { tokens: Vec::new(), ..api.clone() };
        std::fs::write(dir.join("node.yaml"), "instance: t\n").unwrap();
        assert_eq!(check(&dir, &without, &env), Said::default());

        std::fs::write(dir.join("users.json"), "{\"version\": 1").unwrap();
        let broken = check(&dir, &api, &env);
        assert!(broken.warning.is_none());
        assert!(broken.error.is_some_and(|e| e.contains("cannot understand") && e.contains("Nobody can sign in")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
