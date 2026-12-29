//! What the nodes of a pair and their witness say to each other: JSON, a newline and the hexadecimal HMAC-SHA256 of the JSON
//! under the pair's secret. A datagram carries one message (the heartbeat, a call to the witness), and so does a frame of the
//! connection a standby copies the project over.

use std::net::SocketAddr;
use std::time::Instant;

use hmac::{Hmac, Mac};
use opentag_core::config::redundancy::PairPriority;
use opentag_core::secrets;
use opentag_core::text::hex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use super::machine::{PeerSeen, Role};

/// The version of the messages. A node drops what has another one.
pub const VERSION: u8 = 1;
/// Room for the longest datagram there is: on Windows one that does not fit is an error of the socket.
pub const DATAGRAM: usize = 65_535;

/// A node as a member of its pair: what its messages say of it, and what signs them.
#[derive(Clone)]
pub struct Member {
    pub pair: String,
    pub node: String,
    pub secret: Vec<u8>,
}

/// The heartbeat of a node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Heartbeat {
    pub v: u8,
    pub pair: String,
    pub node: String,
    /// A number made at start; with `seq` it drops a heartbeat that is replayed or reordered.
    pub boot: u64,
    pub seq: u64,
    pub role: Role,
    pub epoch: u64,
    pub priority: PairPriority,
    pub ready: bool,
    pub version: String,
    /// This node reaches the witness (only a pair with a witness sets it).
    #[serde(default)]
    pub witness_ok: bool,
    /// The primary asks the active secondary to hand over (`give_back: auto`).
    #[serde(default)]
    pub want_switch: bool,
    /// The revision of this node's project (`project.json` and `scripts/`): the standby copies the active's when they differ.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_rev: Option<String>,
    /// The revision of this node's alarm state: the standby copies the active's when they differ (R5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alarm_rev: Option<String>,
    /// This node copies over TLS and answers nobody without it (`redundancy.tls`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tls: bool,
}

impl Heartbeat {
    /// What the machine keeps of it.
    pub fn seen(self, at: Instant) -> PeerSeen {
        PeerSeen {
            at,
            node: self.node,
            role: self.role,
            epoch: self.epoch,
            priority: self.priority,
            ready: self.ready,
            witness_ok: self.witness_ok,
            want_switch: self.want_switch,
            project_rev: self.project_rev,
            alarm_rev: self.alarm_rev,
        }
    }
}

/// Why a message is not used.
#[derive(Debug, PartialEq, Eq)]
pub enum WireError {
    /// Not signed with the pair's secret.
    BadMac,
    /// Not a message of a pair, or one that this version cannot read.
    Malformed(String),
}

impl WireError {
    /// In words, for `what` (`an answer`).
    pub fn of(self, what: &str) -> String {
        match self {
            WireError::BadMac => format!("{what} that is not signed with the pair's secret"),
            WireError::Malformed(why) => format!("{what} that cannot be read: {why}"),
        }
    }
}

fn mac(body: &[u8], secret: &[u8]) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("hmac takes a key of any length");
    mac.update(body);
    mac
}

/// `message`, signed.
pub fn seal<T: Serialize>(message: &T, secret: &[u8]) -> Vec<u8> {
    let mut out = serde_json::to_vec(message).unwrap_or_default();
    let tag = hex(&mac(&out, secret).finalize().into_bytes());
    out.push(b'\n');
    out.extend_from_slice(tag.as_bytes());
    out
}

/// The message in `bytes`, when it is signed with the pair's secret.
pub fn open<T: DeserializeOwned>(bytes: &[u8], secret: &[u8]) -> Result<T, WireError> {
    let unsigned = || WireError::Malformed("no signature".into());
    let cut = bytes.iter().rposition(|b| *b == b'\n').ok_or_else(unsigned)?;
    let (body, tag) = (&bytes[..cut], &bytes[cut + 1..]);
    let digits = |pair: &[u8]| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok();
    let tag: Vec<u8> = tag.chunks(2).map(digits).collect::<Option<_>>().ok_or_else(unsigned)?;
    // in constant time
    mac(body, secret).verify_slice(&tag).map_err(|_| WireError::BadMac)?;
    serde_json::from_slice(body).map_err(|e| WireError::Malformed(e.to_string()))
}

/// The pair's secret from the environment variable `name`; `who` asks for it.
pub fn secret(who: &str, name: &str) -> Result<Vec<u8>, String> {
    secrets::value(name)
        .map(String::into_bytes)
        .ok_or_else(|| format!("{who}: the environment variable {name} is not set (the pair's secret)"))
}

/// The address behind `spec`. `what` goes before it in an error (`the witness `).
pub async fn resolve(what: &str, spec: &str) -> Result<SocketAddr, String> {
    tokio::net::lookup_host(spec)
        .await
        .map_err(|e| format!("redundancy: cannot resolve {what}{spec}: {e}"))?
        .next()
        .ok_or_else(|| format!("redundancy: {what}{spec} has no address"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_heartbeat_is_signed_and_a_forgery_a_wrong_key_and_garbage_are_refused() {
        let beat = Heartbeat {
            v: VERSION,
            pair: "plant-a".into(),
            node: "a".into(),
            boot: 9,
            seq: 3,
            role: Role::Active,
            epoch: 7,
            priority: PairPriority::Primary,
            ready: true,
            version: "1.0.1".into(),
            witness_ok: false,
            want_switch: false,
            project_rev: None,
            alarm_rev: None,
            tls: false,
        };
        let text = |beat: &Heartbeat| serde_json::to_string(beat).unwrap();
        assert!(!text(&beat).contains("tls"), "without it a heartbeat is what it always was");
        assert!(text(&Heartbeat { tls: true, ..beat.clone() }).ends_with(r#""tls":true}"#));
        let open = open::<Heartbeat>;
        let datagram = seal(&beat, b"secret");
        assert_eq!(open(&datagram, b"secret"), Ok(beat));
        assert_eq!(open(&datagram, b"other"), Err(WireError::BadMac));
        let mut forged = datagram.clone();
        let at = forged.iter().position(|b| *b == b'7').unwrap();
        forged[at] = b'8';
        assert_eq!(open(&forged, b"secret"), Err(WireError::BadMac), "a changed epoch");
        for garbage in [&b""[..], b"not json", b"{}\nzz", b"{}\n", b"\n"] {
            assert!(open(garbage, b"secret").is_err(), "{garbage:?}");
        }
        // signed, and not a heartbeat
        assert!(matches!(open(&seal(&"hello", b"secret"), b"secret"), Err(WireError::Malformed(_))));
    }
}
