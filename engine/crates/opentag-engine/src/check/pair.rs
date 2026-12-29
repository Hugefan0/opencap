//! What `check` says about the certificate files of a redundant pair (`redundancy.tls`, D-807). The engine starts without them
//! and copies nothing, so this is where a mistake is found before a takeover needs the copy.

use std::io::ErrorKind;

use opentag_core::config::redundancy::RedundancyCfg;

use super::accounts::Said;
use crate::redundancy::{check_tls, tls_of};

pub fn check(cfg: &RedundancyCfg) -> Said {
    let Some(side) = Some(cfg).filter(|cfg| cfg.enabled && cfg.project_sync).and_then(tls_of) else {
        return Said::default();
    };
    let Err(why) = side.as_ref().map_err(Clone::clone).and_then(check_tls) else { return Said::default() };
    let why = format!("redundancy.tls: {why}");
    // the key is private, so this is no news when somebody else than the engine's user runs the check
    let is_closed = |path: &String| std::fs::File::open(path).is_err_and(|e| e.kind() == ErrorKind::PermissionDenied);
    if side.is_ok_and(|side| is_closed(&side.files.private_key)) {
        return Said { warning: Some(format!("the certificate of the pair is not checked: {why}")), error: None };
    }
    Said { error: Some(why), warning: None }
}

#[cfg(test)]
mod tests {
    use opentag_testkit::pki::Authority;
    use serde_json::json;

    use super::*;

    #[test]
    fn files_that_cannot_be_used_fail_the_check_and_only_where_the_pair_copies() {
        let ca = Authority::new();
        let own = ca.sign("node-a");
        let cfg = |key: &str| -> RedundancyCfg {
            serde_json::from_value(json!({"enabled": true, "pair": "p", "peer": "192.0.2.12:4850", "secret_env": "S",
                "tls": {"enabled": true, "ca_file": ca.ca_file, "certificate": own.certificate, "private_key": key}}))
            .unwrap()
        };
        assert_eq!(check(&cfg(&own.private_key)), Said::default());
        let missing = cfg("/no/such/node.key");
        let said = check(&missing);
        assert!(said.warning.is_none());
        let error = said.error.unwrap();
        assert!(error.starts_with("redundancy.tls: private_key /no/such/node.key: "), "{error}");
        let wrong_key = check(&cfg(&ca.sign("node-b").private_key)).error.unwrap();
        assert!(wrong_key.contains(&own.certificate), "{wrong_key}");
        assert_eq!(check(&RedundancyCfg { project_sync: false, ..missing.clone() }), Said::default());
        assert_eq!(check(&RedundancyCfg { enabled: false, ..missing }), Said::default());
    }
}
