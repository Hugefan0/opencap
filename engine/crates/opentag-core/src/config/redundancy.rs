//! `redundancy:` of `node.yaml` (RFC 0003): a pair of nodes, one active, one standby. A node's own file, never in the
//! project: copying a project to another site cannot change a role.

use serde::{Deserialize, Serialize};

/// Which node of the pair is preferred: it claims first when both start together, and wins a tie after a split.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairPriority {
    #[default]
    Primary,
    Secondary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WitnessKind {
    /// The broker both nodes use (RFC 0003 §5).
    #[default]
    Mqtt,
    /// `opentag-engine witness` on a third machine.
    Host,
    /// The peer heartbeat only: a split gives two actives that heal by epoch. Needs `i_accept_split_brain`.
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GiveBack {
    /// A node that returns stays standby until an admin switches over.
    #[default]
    Manual,
    Auto,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WitnessCfg {
    #[serde(default)]
    pub kind: WitnessKind,
    /// `host:port` of the witness host (`kind: host`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// `kind: none` only: yes, a cut between the nodes can make both of them poll until it heals.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub i_accept_split_brain: bool,
}

/// TLS with a certificate on both sides for the connection that the standby copies the project over (D-807). The heartbeats and
/// the calls to a witness are datagrams: they are signed and not encrypted. The files are chosen on the computer of the engine
/// (D-762), and what is in them is in no export.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairTls {
    #[serde(default)]
    pub enabled: bool,
    /// The authorities that sign the certificate of the other node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<String>,
    /// The certificate of this node, with the chain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_key: Option<String>,
    /// The name or the address in the certificate of the other node; without it the host of `redundancy.peer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_name: Option<String>,
}

impl PairTls {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// A text that is there and not blank.
fn said(text: &Option<String>) -> Option<&str> {
    text.as_deref().map(str::trim).filter(|t| !t.is_empty())
}

/// What can be the *subject alternative name* of a certificate: an address, or the name of a host without a wildcard.
fn is_name_of_a_certificate(name: &str) -> bool {
    let label = |l: &str| {
        (1..=63).contains(&l.len())
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    let is_number = |l: &str| l.bytes().all(|b| b.is_ascii_digit());
    name.parse::<std::net::IpAddr>().is_ok()
        || (name.len() <= 253 && name.split('.').all(label) && !name.rsplit('.').next().is_some_and(is_number))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedundancyCfg {
    #[serde(default)]
    pub enabled: bool,
    /// The pair id; the two nodes must agree.
    #[serde(default)]
    pub pair: String,
    #[serde(default)]
    pub priority: PairPriority,
    /// `host:port` of the other node's redundancy port.
    #[serde(default)]
    pub peer: String,
    #[serde(default = "d_listen")]
    pub listen: String,
    /// The name of the environment variable that holds the pair's secret (HMAC key of every peer message).
    #[serde(default)]
    pub secret_env: String,
    #[serde(default = "d_heartbeat")]
    pub heartbeat_ms: i64,
    /// Silence of the peer before this node considers taking over.
    #[serde(default = "d_takeover")]
    pub takeover_ms: i64,
    #[serde(default)]
    pub witness: WitnessCfg,
    #[serde(default)]
    pub give_back: GiveBack,
    /// The standby copies the project of the active node (`project.json` and `scripts/`, never `node.yaml`), and refuses
    /// edits of its own. Turn it off only if something else (configuration management) keeps the two projects equal.
    #[serde(default = "d_true")]
    pub project_sync: bool,
    /// `give_back: auto`: the primary asks for the duty back after it has stood by, ready, for this long.
    #[serde(default = "d_give_back_after")]
    pub give_back_after_s: i64,
    #[serde(default, skip_serializing_if = "PairTls::is_default")]
    pub tls: PairTls,
}

fn d_true() -> bool {
    true
}

fn d_give_back_after() -> i64 {
    300
}

fn d_listen() -> String {
    "0.0.0.0:4850".into()
}
fn d_heartbeat() -> i64 {
    1000
}
fn d_takeover() -> i64 {
    6000
}

impl Default for RedundancyCfg {
    fn default() -> Self {
        RedundancyCfg {
            enabled: false,
            pair: String::new(),
            priority: PairPriority::default(),
            peer: String::new(),
            listen: d_listen(),
            secret_env: String::new(),
            heartbeat_ms: d_heartbeat(),
            takeover_ms: d_takeover(),
            witness: WitnessCfg::default(),
            give_back: GiveBack::default(),
            give_back_after_s: d_give_back_after(),
            project_sync: true,
            tls: PairTls::default(),
        }
    }
}

fn host_port(field: &str, v: &str) -> Result<(), String> {
    let bad = || format!("redundancy.{field}: must be host:port (got {v:?})");
    let (host, port) = v.rsplit_once(':').ok_or_else(bad)?;
    if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control() || c == '/') {
        return Err(bad());
    }
    match port.parse::<u16>() {
        Ok(p) if p > 0 => Ok(()),
        _ => Err(bad()),
    }
}

impl RedundancyCfg {
    pub fn is_default(&self) -> bool {
        *self == RedundancyCfg::default()
    }

    /// What the certificate of the other node has to be for: `tls.peer_name`, or the host of `peer`.
    pub fn peer_name(&self) -> &str {
        said(&self.tls.peer_name).unwrap_or_else(|| {
            let host = self.peer.rsplit_once(':').map_or(self.peer.as_str(), |(host, _)| host);
            host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host)
        })
    }

    fn check_tls(&self) -> Result<(), String> {
        let tls = &self.tls;
        if !tls.enabled {
            return Ok(());
        }
        let files = [("ca_file", &tls.ca_file), ("certificate", &tls.certificate), ("private_key", &tls.private_key)];
        if let Some((name, _)) = files.iter().find(|(_, path)| said(path).is_none()) {
            return Err(format!("redundancy.tls: tls needs {name}, the path of a file"));
        }
        if !is_name_of_a_certificate(self.peer_name()) {
            return Err(format!(
                "redundancy.tls.peer_name: must be the host name or the address in the certificate of the other node (got {:?})",
                self.peer_name()
            ));
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        let slug = !self.pair.is_empty()
            && self.pair.len() <= 40
            && self.pair.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !self.pair.starts_with('-');
        if !slug {
            return Err("redundancy.pair: a slug of 1 to 40 characters [a-z0-9-], the same on both nodes".into());
        }
        host_port("peer", &self.peer)?;
        host_port("listen", &self.listen)?;
        self.check_tls()?;
        if !super::streams::is_env_name(&self.secret_env) {
            return Err(
                "redundancy.secret_env: must be the NAME of an environment variable that holds the pair's secret"
                    .into(),
            );
        }
        if !(100..=60_000).contains(&self.heartbeat_ms) {
            return Err(format!("redundancy.heartbeat_ms: {} is not between 100 and 60000", self.heartbeat_ms));
        }
        if self.takeover_ms < 3 * self.heartbeat_ms || self.takeover_ms > 600_000 {
            return Err(format!(
                "redundancy.takeover_ms: {} must be at least 3 x heartbeat_ms ({}) and at most 600000",
                self.takeover_ms,
                3 * self.heartbeat_ms
            ));
        }
        match self.witness.kind {
            WitnessKind::None => {
                if !self.witness.i_accept_split_brain {
                    return Err("redundancy.witness: kind none has no way to tell a dead peer from a cut network, so a cut can leave both nodes polling until it heals; set witness.i_accept_split_brain: true if the nodes are joined by a direct cable".into());
                }
            }
            WitnessKind::Host => {
                let Some(h) = self.witness.host.as_deref() else {
                    return Err("redundancy.witness.host: kind host needs the witness's host:port".into());
                };
                host_port("witness.host", h)?;
            }
            // the broker both nodes use for MQTT (RFC 0003 §5): best effort, no stronger than the broker
            WitnessKind::Mqtt => {}
        }
        if self.witness.kind != WitnessKind::Host && self.witness.host.is_some() {
            return Err("redundancy.witness.host: only for kind host".into());
        }
        if self.give_back == GiveBack::Auto && self.witness.kind == WitnessKind::None {
            return Err("redundancy.give_back: auto needs a witness (a hand-over releases the lease)".into());
        }
        if !(30..=86_400).contains(&self.give_back_after_s) {
            return Err(format!(
                "redundancy.give_back_after_s: {} is not between 30 and 86400",
                self.give_back_after_s
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok() -> RedundancyCfg {
        serde_json::from_value(serde_json::json!({
            "enabled": true, "pair": "plant-a", "priority": "primary", "peer": "192.0.2.12:4850",
            "secret_env": "OPENTAG_PAIR_SECRET", "witness": {"kind": "none", "i_accept_split_brain": true}
        }))
        .unwrap()
    }

    #[test]
    fn a_disabled_pair_needs_nothing_and_is_the_default() {
        assert!(RedundancyCfg::default().validate().is_ok());
        assert!(RedundancyCfg::default().is_default());
        assert!(ok().validate().is_ok());
    }

    #[test]
    fn the_pair_is_checked() {
        let bad = |f: &dyn Fn(&mut RedundancyCfg), what: &str| {
            let mut c = ok();
            f(&mut c);
            let e = c.validate().unwrap_err();
            assert!(e.contains(what), "{e}");
        };
        bad(&|c| c.pair = "Plant A".into(), "redundancy.pair");
        bad(&|c| c.peer = "192.0.2.12".into(), "redundancy.peer");
        bad(&|c| c.peer = "host:0".into(), "redundancy.peer");
        bad(&|c| c.listen = "nothing".into(), "redundancy.listen");
        bad(&|c| c.secret_env = "the secret itself!".into(), "secret_env");
        bad(&|c| c.heartbeat_ms = 10, "heartbeat_ms");
        bad(&|c| c.takeover_ms = 2000, "takeover_ms");
        bad(&|c| c.witness.i_accept_split_brain = false, "i_accept_split_brain");
        let mut mqtt = ok();
        mqtt.witness = WitnessCfg { kind: WitnessKind::Mqtt, host: None, i_accept_split_brain: false };
        assert!(mqtt.validate().is_ok(), "the broker is the default witness");
        mqtt.witness.host = Some("192.0.2.30:4851".into());
        assert!(mqtt.validate().unwrap_err().contains("only for kind host"));
        bad(&|c| c.witness.kind = WitnessKind::Host, "needs the witness");
        bad(
            &|c| {
                c.witness.kind = WitnessKind::Host;
                c.witness.host = Some("nowhere".into());
            },
            "witness.host",
        );
        bad(&|c| c.give_back = GiveBack::Auto, "needs a witness");
        bad(&|c| c.give_back_after_s = 5, "give_back_after_s");
        let mut host = ok();
        host.witness =
            WitnessCfg { kind: WitnessKind::Host, host: Some("192.0.2.30:4851".into()), i_accept_split_brain: false };
        host.give_back = GiveBack::Auto;
        assert!(host.validate().is_ok());
        let with_tls = |c: &mut RedundancyCfg, change: &dyn Fn(&mut PairTls)| {
            let path = |name: &str| Some(format!("/etc/opentag/pair/{name}"));
            let (ca_file, certificate, private_key) = (path("ca.pem"), path("node.pem"), path("node.key"));
            c.tls = PairTls { enabled: true, ca_file, certificate, private_key, peer_name: None };
            change(&mut c.tls);
        };
        for (name, text) in [("ca_file", None), ("certificate", Some(" ")), ("private_key", None)] {
            let without = |tls: &mut PairTls| match name {
                "ca_file" => tls.ca_file = text.map(String::from),
                "certificate" => tls.certificate = text.map(String::from),
                _ => tls.private_key = text.map(String::from),
            };
            bad(&|c| with_tls(c, &without), &format!("redundancy.tls: tls needs {name}"));
        }
        bad(&|c| with_tls(c, &|tls| tls.peer_name = Some("*.example.com".into())), "redundancy.tls.peer_name");
        bad(&|c| with_tls(c, &|tls| tls.peer_name = Some("node b".into())), "redundancy.tls.peer_name");
        let mut tls = ok();
        with_tls(&mut tls, &|_| ());
        assert!(tls.validate().is_ok());
        // the other node is known by the host it is reached at, unless the settings say another name
        tls.peer = "[2001:db8::12]:4850".into();
        assert_eq!((tls.peer_name(), tls.validate()), ("2001:db8::12", Ok(())));
        tls.tls.peer_name = Some(" node-b.example.com ".into());
        assert_eq!((tls.peer_name(), tls.validate()), ("node-b.example.com", Ok(())));
        // a mistake does not matter while it is off
        tls.tls = PairTls { ca_file: Some(String::new()), ..PairTls::default() };
        assert!(tls.validate().is_ok());

        // an unknown key is an error, and there is no field for the secret itself
        assert!(serde_json::from_value::<RedundancyCfg>(serde_json::json!({"secret": "x"})).is_err());
    }
}
