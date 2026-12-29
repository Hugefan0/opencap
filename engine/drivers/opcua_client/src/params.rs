//! `Device.params` of an `opcua_client` device. Secrets are never params: only the NAMES of environment variables.

use serde_json::Value as Json;

use opcua::crypto::SecurityPolicy;
use opcua::types::MessageSecurityMode;

use opentag_core::config::Device;
use opentag_core::params::Params;
use opentag_core::pyfmt::py_repr_json;

pub const SECRET_KEYS: [(&str, &str); 5] = [
    ("username", "username_env"),
    ("user", "username_env"),
    ("password", "password_env"),
    ("passwd", "password_env"),
    ("private_key_password", "private_key_password_env"),
];

#[derive(Debug, Clone, PartialEq)]
pub struct OpcUaParams {
    pub endpoint: String,
    pub policy: SecurityPolicy,
    pub mode: MessageSecurityMode,
    pub username_env: Option<String>,
    pub password_env: Option<String>,
    /// send the user name and password over security policy None, where everybody on the network can read them (D-737)
    pub allow_insecure_password: bool,
    pub certificate: Option<String>,
    pub private_key: Option<String>,
    /// the variable with the password of the encrypted private key (D-802)
    pub private_key_password_env: Option<String>,
    /// the one certificate the server must have, instead of `trusted/` (D-803)
    pub server_certificate: Option<String>,
    /// client certificate store (own/, trusted/, rejected/); defaults to a folder of the user's own state directory
    /// (`pki::default_dir`, D-658)
    pub pki_dir: Option<String>,
    /// accept a server certificate that is not in `trusted/` (off: fail closed)
    pub trust_server_certs: bool,
    pub application_uri: String,
    /// nodes per Read request (and per block)
    pub max_items: usize,
    pub session_timeout_ms: u32,
    /// Requested lifetime of the secure channel's security token; the stack renews it after three quarters of it.
    /// `None` = the stack's 60 s.
    pub channel_lifetime_ms: Option<u32>,
    /// `update_mode: subscribe`: the tags are monitored items of a subscription and their values arrive
    /// between scans (D-461). Off (`poll`, the default): the Read service at the scan rate.
    pub subscribe: bool,
    /// Subscription publishing interval; `None` = the device's fastest scan rate, at most
    /// [`DEFAULT_PUBLISHING_MAX_MS`].
    pub publishing_interval_ms: Option<u32>,
    /// Monitored item sampling interval; `None` = each tag's scan rate, 0 = as fast as the server samples,
    /// -1 = the publishing interval (OPC UA Part 4, 7.21).
    pub sampling_interval_ms: Option<i64>,
    /// Monitored item queue size; `None` = enough for the samples of one publishing interval.
    pub queue_size: Option<u32>,
    /// A subscription without changes sends a keep-alive about this often.
    pub keepalive_ms: u32,
    /// Monitored items per subscription; `None` = one subscription for the device.
    pub max_items_per_subscription: Option<usize>,
}

/// The publishing interval is the fastest scan rate but not slower than this: a slow device still learns of
/// a change, and of a dead subscription, within seconds.
pub const DEFAULT_PUBLISHING_MAX_MS: u32 = 5000;

/// A whole number of at least `min`; one that is too large for a `u32` means the largest.
fn at_least(p: &Params, key: &str, min: i64) -> Result<Option<u32>, String> {
    Ok(p.at_least(key, min)?.map(|n: i64| u32::try_from(n).unwrap_or(u32::MAX)))
}

/// Text as it was written, not empty: a path or a name may have blanks.
fn string(p: &Params, key: &str) -> Result<Option<String>, String> {
    match p.get(key) {
        None => Ok(None),
        Some(Json::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
        Some(v) => Err(format!("opcua_client param {key}: expected a non-empty string, got {}", py_repr_json(v))),
    }
}

fn policy_of(text: &str) -> Option<SecurityPolicy> {
    Some(match text.to_lowercase().replace('_', "").as_str() {
        "none" => SecurityPolicy::None,
        "basic256sha256" => SecurityPolicy::Basic256Sha256,
        "aes128sha256rsaoaep" => SecurityPolicy::Aes128Sha256RsaOaep,
        "aes256sha256rsapss" => SecurityPolicy::Aes256Sha256RsaPss,
        _ => return None,
    })
}

impl OpcUaParams {
    pub fn from_device(device: &Device) -> Result<Self, String> {
        let p = Params::new("opcua_client", &device.params);
        let of_device = |e: String| format!("{}: {e}", device.id);
        for (key, env_key) in SECRET_KEYS {
            if device.params.contains_key(key) {
                return Err(of_device(format!(
                    "opcua_client param '{key}' is not allowed: put the secret in an environment variable and name it in {env_key}"
                )));
            }
        }
        let endpoint = string(&p, "endpoint")?.unwrap_or_else(|| format!("opc.tcp://{}:{}", device.host, device.port));
        if !endpoint.starts_with("opc.tcp://") {
            return Err(of_device(p.bad("endpoint", "must start with opc.tcp://")));
        }
        let policy = match string(&p, "security_policy")? {
            None => SecurityPolicy::None,
            Some(name) => policy_of(&name).ok_or_else(|| {
                of_device(p.bad(
                    "security_policy",
                    "expected None, Basic256Sha256, Aes128_Sha256_RsaOaep or Aes256_Sha256_RsaPss",
                ))
            })?,
        };
        let modes = [
            ("none", MessageSecurityMode::None),
            ("sign", MessageSecurityMode::Sign),
            ("signandencrypt", MessageSecurityMode::SignAndEncrypt),
        ];
        let mode = p
            .choice("message_mode", &modes, "expected None, Sign or SignAndEncrypt")
            .map_err(of_device)?
            .unwrap_or(MessageSecurityMode::None);
        if policy == SecurityPolicy::None && mode != MessageSecurityMode::None {
            return Err(of_device(format!(
                "opcua_client message_mode {mode:?} needs a security_policy other than None"
            )));
        }
        if policy != SecurityPolicy::None && mode == MessageSecurityMode::None {
            return Err(of_device(format!(
                "opcua_client security_policy {policy:?} needs message_mode Sign or SignAndEncrypt"
            )));
        }
        let certificate = string(&p, "certificate")?;
        let private_key = string(&p, "private_key")?;
        if policy != SecurityPolicy::None && (certificate.is_none() != private_key.is_none()) {
            return Err(of_device("opcua_client params certificate and private_key go together".into()));
        }
        // `exception` is KEPServerEX's name for the same mode
        let update_modes = [("poll", false), ("subscribe", true), ("exception", true)];
        let subscribe = p.choice("update_mode", &update_modes, "expected poll or subscribe")?.unwrap_or(false);
        // A polled device does not use the subscription params and, as before D-461, does not check them: a
        // project imported from KEPServerEX carries the two intervals whatever its values were.
        let of_subscription = |key: &str, min: i64| if subscribe { at_least(&p, key, min) } else { Ok(None) };
        let sampling_interval_ms = if subscribe { p.at_least("sampling_interval_ms", -1)? } else { None };
        Ok(Self {
            endpoint,
            policy,
            mode,
            username_env: string(&p, "username_env")?,
            password_env: string(&p, "password_env")?,
            allow_insecure_password: p.flag("allow_insecure_password", false)?,
            certificate,
            private_key,
            private_key_password_env: string(&p, "private_key_password_env")?,
            server_certificate: string(&p, "server_certificate")?,
            pki_dir: string(&p, "pki_dir")?,
            trust_server_certs: p.flag("trust_server_certs", false)?,
            application_uri: string(&p, "application_uri")?.unwrap_or_else(|| "urn:opentag:client".into()),
            max_items: p.at_least("max_items", 1)?.unwrap_or(100),
            session_timeout_ms: at_least(&p, "session_timeout_ms", 1000)?.unwrap_or(60_000),
            channel_lifetime_ms: at_least(&p, "channel_lifetime_ms", 1000)?,
            subscribe,
            publishing_interval_ms: of_subscription("publishing_interval_ms", 1)?,
            sampling_interval_ms,
            queue_size: of_subscription("queue_size", 1)?,
            keepalive_ms: of_subscription("keepalive_ms", 100)?.unwrap_or(5000),
            max_items_per_subscription: of_subscription("max_items_per_subscription", 1)?.map(|n| n as usize),
        })
    }
}
