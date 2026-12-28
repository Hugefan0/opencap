//! Redaction of a field-check report (CONTRIBUTING rule 2: no real site data in a public repository). The report is
//! meant to be pasted into a public issue, so by default it carries no host name, IP or MAC address, serial number,
//! credential, or name or value of an environment variable. Pure: the environment is a function the caller passes.
//!
//! How it is applied: every string that comes from outside this module's caller (a driver's error text, a config
//! error, an identity field, a param) goes through the redactor exactly once, at the point where it enters the
//! report. Nothing is scanned twice, so a placeholder is never redacted again.
//!
//! What it cannot do: recognise a host name it was never told about (an SNMP `sysDescr` that contains the agent's
//! host name, say). The docs tell the operator to read the report before posting it.

use std::collections::HashMap;

use serde_json::{Map, Value as Json};

pub const REDACTED: &str = "[redacted]";
pub const HOST: &str = "[host]";
pub const IP: &str = "[ip]";
pub const MAC: &str = "[mac]";
pub const CONFIG_DIR: &str = "[config-dir]";

/// A name shorter than this, or one made of digits only, is not searched for inside a driver's message: it could
/// not be told apart from ordinary text. It is still replaced wherever the report itself writes a name.
const MIN_NAME_IN_TEXT: usize = 3;
/// A secret shorter than this is not searched for inside other texts (it would match by accident).
const MIN_SECRET_IN_TEXT: usize = 4;

/// What to hide.
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    enabled: bool,
    /// Texts to replace wherever they appear as a whole word, with their placeholder; longest first.
    literals: Vec<(String, String)>,
    /// `--redact-names`: channel, device and tag names and their aliases.
    aliases: HashMap<String, String>,
    /// The aliases that are searched for inside foreign text; longest first.
    names_in_text: Vec<(String, String)>,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Replace every whole-word occurrence of a table entry, in one pass over the text (what was put in is not looked
/// at again). The table is ordered longest first, so the longest entry at a position wins.
fn replace_words(text: &str, table: &[(String, String)]) -> String {
    if table.is_empty() || text.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut prev: Option<char> = None;
    let mut rest = text;
    'outer: while let Some(c) = rest.chars().next() {
        if !prev.is_some_and(is_word) || !is_word(c) {
            for (from, to) in table {
                if let Some(after) = rest.strip_prefix(from.as_str()) {
                    let last = from.chars().next_back().expect("no empty entry");
                    if !(is_word(last) && after.chars().next().is_some_and(is_word)) {
                        out.push_str(to);
                        prev = Some(last);
                        rest = after;
                        continue 'outer;
                    }
                }
            }
        }
        out.push(c);
        prev = Some(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// `n` when `text` is `n` decimal numbers of at most 255 joined by dots, and nothing else.
fn dotted_octets(text: &str) -> Option<usize> {
    let mut n = 0;
    for part in text.split('.') {
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if part.parse::<u16>().ok()? > 255 {
            return None;
        }
        n += 1;
    }
    Some(n)
}

/// An IPv6 address: hex groups and colons, with `::` or all eight groups.
fn is_ipv6(text: &str) -> bool {
    if text.matches(':').count() < 2 || !text.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
        return false;
    }
    let groups: Vec<&str> = text.split(':').collect();
    if groups.iter().any(|g| g.len() > 4) {
        return false;
    }
    let compressed = text.contains("::");
    let filled = groups.iter().filter(|g| !g.is_empty()).count();
    !text.contains(":::") && ((compressed && filled <= 7) || (!compressed && groups.len() == 8))
}

/// The length of a MAC address at the start of `b` (six pairs of hex digits joined by `:` or `-`), if one is there
/// and it ends there.
fn mac_at(b: &[u8]) -> Option<usize> {
    const LEN: usize = 17;
    if b.len() < LEN {
        return None;
    }
    let sep = b[2];
    if sep != b':' && sep != b'-' {
        return None;
    }
    for (i, c) in b[..LEN].iter().enumerate() {
        let ok = if i % 3 == 2 { *c == sep } else { c.is_ascii_hexdigit() };
        if !ok {
            return None;
        }
    }
    match b.get(LEN) {
        Some(c) if c.is_ascii_alphanumeric() => None,
        Some(c) if *c == sep && b.get(LEN + 1).is_some_and(u8::is_ascii_hexdigit) => None,
        _ => Some(LEN),
    }
}

/// One run of letters, digits, dots and colons: an address in it is replaced.
fn scrub_token(token: &str) -> String {
    let core = token.trim_end_matches(['.', ':']);
    let tail = &token[core.len()..];
    // IPv4 (four numbers) and an AMS NetId (six), with an optional port. Six numbers that start with 0, 1 or 2 are
    // an OID (`1.3.6.1.2.1`), not a NetId: a NetId starts with its device's IPv4 address.
    let (addr, port) = match core.split_once(':') {
        Some((a, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => (a, Some(p)),
        _ => (core, None),
    };
    let net_id = || addr.split('.').next().and_then(|first| first.parse::<u16>().ok()).is_some_and(|first| first >= 3);
    if dotted_octets(addr) == Some(4) || (dotted_octets(addr) == Some(6) && net_id()) {
        return match port {
            Some(p) => format!("{IP}:{p}{tail}"),
            None => format!("{IP}{tail}"),
        };
    }
    if is_ipv6(core) {
        return format!("{IP}{tail}");
    }
    token.to_string()
}

/// Replace IPv4 and IPv6 addresses, AMS NetIds and MAC addresses in a text. A version such as `v1.2.3.4`, a
/// five-part number and an OID are not addresses; a bare `1.2.3.4` is taken for one (a firmware version in a known
/// identity field does not come through here).
pub fn scrub_addresses(text: &str) -> String {
    let b = text.as_bytes();
    let is_token = |c: u8| c.is_ascii_alphanumeric() || c == b'.' || c == b':';
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < b.len() {
        let start = i;
        if !is_token(b[i]) {
            while i < b.len() && !is_token(b[i]) {
                i += 1;
            }
            out.push_str(&text[start..i]);
            continue;
        }
        if let Some(len) = mac_at(&b[i..]) {
            out.push_str(MAC);
            i += len;
            continue;
        }
        while i < b.len() && is_token(b[i]) {
            i += 1;
        }
        out.push_str(&scrub_token(&text[start..i]));
    }
    out
}

/// A param whose value is a secret or names one, whatever its type.
fn is_credential_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k == "env"
        || k.ends_with("_env")
        || ["password", "passwd", "secret", "token", "credential", "community", "username", "psk", "private_key"]
            .iter()
            .any(|w| k.contains(w))
        || k == "user"
}

/// A param that holds where something is on the network.
fn is_address_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    // whole words of the key: `security_policy` holds the letters "uri" and is not an address
    const WORDS: [&str; 10] = ["mac", "ip", "bbmd", "url", "uri", "server", "netid", "gateway", "peer", "connections"];
    k.split(['_', '-', '.']).any(|word| WORDS.contains(&word))
        || ["host", "endpoint", "net_id"].iter().any(|w| k.contains(w))
}

/// An identity field that identifies one device or its site, not its make: serial numbers, addresses, and the names
/// a site gives (an S7 `as_name`, a BACnet `object_name`, an SNMP `name`, `location` and `contact`).
fn is_private_identity_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    const MAKE: [&str; 5] = ["product_name", "vendor_name", "module_type_name", "model_name", "type_name"];
    if MAKE.contains(&k.as_str()) {
        return false;
    }
    k.contains("serial")
        || k.split('_').any(|word| word == "mac")
        || k.contains("net_id")
        || k.contains("host")
        || k.contains("location")
        || k.contains("contact")
        || k.contains("plant")
        || k == "ip"
        || k.starts_with("ip_")
        || k.ends_with("_ip")
        || k == "name"
        || k.ends_with("_name")
}

/// An identity field whose dotted numbers are a version, not an address.
fn is_version_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    ["version", "firmware", "revision", "order_code", "object_id"].iter().any(|w| k.contains(w))
}

impl Redactor {
    /// `enabled` false is `--no-redact`: every method gives back what it was given.
    pub fn new(enabled: bool) -> Self {
        Self { enabled, ..Default::default() }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn names_redacted(&self) -> bool {
        !self.aliases.is_empty()
    }

    fn add_literal(&mut self, text: &str, placeholder: &str, min_len: usize) {
        let text = text.trim();
        if !self.enabled || text.chars().count() < min_len || self.literals.iter().any(|(t, _)| t == text) {
            return;
        }
        self.literals.push((text.to_string(), placeholder.to_string()));
        self.literals.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.0.cmp(&b.0)));
    }

    /// The device's host: replaced in the device block and wherever a message repeats it.
    pub fn add_host(&mut self, host: &str) {
        self.add_literal(host, HOST, 2);
    }

    /// The config directory: a path can hold a user or a site name.
    pub fn add_config_dir(&mut self, dir: &str) {
        self.add_literal(dir, CONFIG_DIR, 2);
    }

    /// `--redact-names`: this name is written as `alias` from now on.
    pub fn add_name(&mut self, name: &str, alias: &str) {
        if !self.enabled || name.is_empty() || self.aliases.contains_key(name) {
            return;
        }
        self.aliases.insert(name.to_string(), alias.to_string());
        if name.chars().count() >= MIN_NAME_IN_TEXT && !name.bytes().all(|b| b.is_ascii_digit()) {
            self.names_in_text.push((name.to_string(), alias.to_string()));
            self.names_in_text.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.0.cmp(&b.0)));
        }
    }

    /// A channel, device or tag name the report itself writes: its alias under `--redact-names`.
    pub fn name(&self, name: &str) -> String {
        self.aliases.get(name).cloned().unwrap_or_else(|| name.to_string())
    }

    pub fn host(&self, host: &str) -> String {
        if self.enabled && !host.is_empty() {
            HOST.to_string()
        } else {
            host.to_string()
        }
    }

    /// A text from outside (a driver's error, a config error, a note): known hosts and secrets, then addresses,
    /// then names.
    pub fn foreign(&self, text: &str) -> String {
        if !self.enabled {
            return text.to_string();
        }
        let text = scrub_addresses(&replace_words(text, &self.literals));
        replace_words(&text, &self.names_in_text)
    }

    /// A text from outside that holds protocol numbers which look like addresses (a block description, a DNP3
    /// point): known hosts, secrets and names only.
    pub fn foreign_keep_numbers(&self, text: &str) -> String {
        if !self.enabled {
            return text.to_string();
        }
        replace_words(&replace_words(text, &self.literals), &self.names_in_text)
    }

    fn looks_private(&self, text: &str) -> bool {
        text.contains("://")
            || text.contains(['@', '/', '\\'])
            || replace_words(text, &self.literals) != text
            || scrub_addresses(text) != text
    }

    fn param_value(&mut self, key: &str, value: &Json) -> Json {
        match value {
            Json::String(s) if is_address_key(key) || self.looks_private(s) => {
                self.add_literal(s, REDACTED, MIN_SECRET_IN_TEXT);
                Json::from(REDACTED)
            }
            Json::Array(items) => Json::Array(items.iter().map(|v| self.param_value(key, v)).collect()),
            Json::Object(map) => Json::Object(self.params(map, &|_| None)),
            other => other.clone(),
        }
    }

    /// The device's `params` for the report. Replaced: the value of a key that is a credential or names an
    /// environment variable (`*_env`, password, token, community ...), whatever its type; a string under a key that
    /// holds an address (host, endpoint, uri, net_id, mac ...); any other string that looks like an address, a URL
    /// or a path. Numbers, booleans and plain words (`"Q"`, `"Basic256Sha256"`) stay: they are what a field check
    /// is about. Every replaced text, and the value of every environment variable a param names (`env` looks it
    /// up), is also replaced wherever a later message repeats it.
    pub fn params(&mut self, params: &Map<String, Json>, env: &dyn Fn(&str) -> Option<String>) -> Map<String, Json> {
        if !self.enabled {
            return params.clone();
        }
        let mut out = Map::new();
        for (key, value) in params {
            let shown = if value.is_null() {
                Json::Null
            } else if is_credential_key(key) {
                if let Json::String(s) = value {
                    self.add_literal(s, REDACTED, MIN_SECRET_IN_TEXT);
                    if let Some(secret) = env(s) {
                        self.add_literal(&secret, REDACTED, MIN_SECRET_IN_TEXT);
                    }
                }
                Json::from(REDACTED)
            } else {
                self.param_value(key, value)
            };
            out.insert(key.clone(), shown);
        }
        out
    }

    /// The device's identity for the report: make, model, firmware and protocol facts stay; serial numbers,
    /// addresses and the names, location and contact a site sets are replaced.
    pub fn identity(&self, identity: &Map<String, Json>) -> Map<String, Json> {
        if !self.enabled {
            return identity.clone();
        }
        let mut out = Map::new();
        for (key, value) in identity {
            let shown = if value.is_null() {
                Json::Null
            } else if is_private_identity_key(key) {
                Json::from(REDACTED)
            } else {
                self.identity_value(key, value)
            };
            out.insert(key.clone(), shown);
        }
        out
    }

    fn identity_value(&self, key: &str, value: &Json) -> Json {
        match value {
            Json::String(s) if is_version_key(key) => Json::from(self.foreign_keep_numbers(s)),
            Json::String(s) => Json::from(self.foreign(s)),
            Json::Array(items) => Json::Array(items.iter().map(|v| self.identity_value(key, v)).collect()),
            Json::Object(map) => Json::Object(self.identity(map)),
            other => other.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn table(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut t: Vec<(String, String)> = pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        t.sort_by_key(|b| std::cmp::Reverse(b.0.len()));
        t
    }

    #[test]
    fn whole_words_are_replaced_once_and_the_longest_wins() {
        let t = table(&[
            ("plc7", "[host]"),
            ("plc7.plant.example", "[host]"),
            ("Plant A/PLC1", "device-1"),
            ("Plant A", "channel-1"),
        ]);
        assert_eq!(replace_words("connect to plc7.plant.example:502 failed", &t), "connect to [host]:502 failed");
        assert_eq!(replace_words("plc7", &t), "[host]");
        assert_eq!(replace_words("(plc7) plc7, plc7", &t), "([host]) [host], [host]");
        assert_eq!(replace_words("plc70 xplc7 plc7_a my_plc7", &t), "plc70 xplc7 plc7_a my_plc7", "not inside a word");
        assert_eq!(replace_words("device Plant A/PLC1 of Plant A", &t), "device device-1 of channel-1");
        assert_eq!(replace_words("Plant Ab", &t), "Plant Ab");
        assert_eq!(replace_words("", &t), "");
        assert_eq!(replace_words("ünïcödé plc7 ✓", &t), "ünïcödé [host] ✓");
        // what was put in is not scanned again: an alias that contains another name stays whole
        let t = table(&[("tag", "tag-0002"), ("FLOW", "tag-0001")]);
        assert_eq!(replace_words("FLOW and tag", &t), "tag-0001 and tag-0002");
        // an entry that ends in punctuation needs no boundary after it
        let t = table(&[("/home/ada/site-x/", "[config-dir]")]);
        assert_eq!(replace_words("no project.json in /home/ada/site-x/cfg", &t), "no project.json in [config-dir]cfg");
        assert_eq!(replace_words("x", &[]), "x");
    }

    #[test]
    fn addresses_are_found_in_free_text() {
        for (text, want) in [
            ("connect to 10.20.30.40:502 failed", "connect to [ip]:502 failed"),
            ("10.20.30.40", "[ip]"),
            ("(192.0.2.7)", "([ip])"),
            ("host=192.0.2.7, port 502", "host=[ip], port 502"),
            ("no answer from 192.0.2.7.", "no answer from [ip]."),
            ("opc.tcp://198.51.100.3:4840/path", "opc.tcp://[ip]:4840/path"),
            ("ams 192.168.1.10.1.1 port 851", "ams [ip] port 851"),
            ("ams 192.168.1.10.1.1:851", "ams [ip]:851"),
            ("peer [fe80::1]:4840", "peer [[ip]]:4840"),
            ("2001:db8:0:0:0:0:0:1 down", "[ip] down"),
            ("2001:db8::1", "[ip]"),
            ("::1", "[ip]"),
            ("mac 00:1A:2b:3C:4d:5E.", "mac [mac]."),
            ("mac 00-1A-2B-3C-4D-5E seen", "mac [mac] seen"),
            ("two: 10.0.0.1 and 10.0.0.2", "two: [ip] and [ip]"),
        ] {
            assert_eq!(scrub_addresses(text), want, "{text}");
        }
        // not addresses
        for text in [
            "firmware v1.2.3.4",
            "V4.2.1",
            "version 3.1.4024.35.7",
            "1.2.3",
            "300.1.1.1",
            "1.2.3.4x",
            "at 12:34:56",
            "std::io::Error",
            "FC03 44..75 (32 regs)",
            "timeout after 3000 ms",
            "00:1A:2B:3C:4D",
            "00:1A:2B:3C:4D:5E:6F",
            "DB1,REAL8",
            "a:b",
            "ns=2;s=Line1.Temp",
            "1.3.6.1.2.1.1.5.0",
            "oid 1.3.6.1.2.1 (mib-2)",
            "",
            "ünïcödé ✓",
        ] {
            assert_eq!(scrub_addresses(text), text, "{text}");
        }
    }

    fn redactor() -> Redactor {
        let mut r = Redactor::new(true);
        r.add_host("plc7.plant.example");
        r.add_config_dir("/home/ada/site-x/cfg");
        r
    }

    #[test]
    fn a_foreign_text_loses_hosts_addresses_and_the_config_path() {
        let r = redactor();
        assert_eq!(r.host("plc7.plant.example"), "[host]");
        assert_eq!(r.host(""), "");
        assert_eq!(
            r.foreign("CommError: plc7.plant.example:502: connect failed: refused or unreachable (10.1.2.3)"),
            "CommError: [host]:502: connect failed: refused or unreachable ([ip])"
        );
        assert_eq!(
            r.foreign("config error: no project.json in /home/ada/site-x/cfg"),
            "config error: no project.json in [config-dir]"
        );
        // a DNP3 point or a block description keeps its numbers
        assert_eq!(r.foreign_keep_numbers("30.1.5.0 at plc7.plant.example"), "30.1.5.0 at [host]");
        assert_eq!(r.foreign("point 30.1.5.0"), "point [ip]", "which is why addresses do not come through foreign()");
        // a host that is an IP address is replaced as the host, wherever it is
        let mut r = Redactor::new(true);
        r.add_host("192.0.2.10");
        assert_eq!(r.foreign("192.0.2.10:502: timeout; gateway 192.0.2.1"), "[host]:502: timeout; gateway [ip]");
        // a serial line: the port's path
        let mut r = Redactor::new(true);
        r.add_host("/dev/ttyUSB0");
        assert_eq!(r.foreign("cannot open /dev/ttyUSB0: busy"), "cannot open [host]: busy");
    }

    #[test]
    fn no_redact_changes_nothing() {
        let mut r = Redactor::new(false);
        r.add_host("plc7");
        r.add_name("FLOW_1", "tag-0001");
        assert!(!r.enabled() && !r.names_redacted());
        assert_eq!(r.host("plc7"), "plc7");
        assert_eq!(r.name("FLOW_1"), "FLOW_1");
        assert_eq!(r.foreign("plc7 at 10.1.2.3, FLOW_1"), "plc7 at 10.1.2.3, FLOW_1");
        assert_eq!(r.foreign_keep_numbers("plc7"), "plc7");
        let params = json!({"password_env": "PLC_PW", "endpoint": "opc.tcp://plc7:4840"});
        assert_eq!(Json::Object(r.params(params.as_object().unwrap(), &|_| Some("hunter2!".into()))), params);
        let id = json!({"serial": "S-123", "name": "Boiler house"});
        assert_eq!(Json::Object(r.identity(id.as_object().unwrap())), id);
    }

    #[test]
    fn params_keep_protocol_facts_and_lose_credentials_addresses_and_paths() {
        let mut r = redactor();
        // in parts: one `json!` of this size is past the macro recursion limit
        let kept = json!({
            // protocol facts: kept
            "rack": 0, "slot": 1, "unit_id": 3, "zero_based": true, "first_word_low": false, "plc_type": "iQ-R",
            "security_policy": "Basic256Sha256", "message_mode": "SignAndEncrypt", "path": "1,0", "link_type": null,
            "auth_protocol": "sha", "priv_protocol": "aes", "security_level": "authPriv", "version": "2c",
            "common_addresses": [1, 2], "transport": "tcp", "baudrate": 19200, "parity": "E", "max_gap": 4,
            "browse_root": "1.3.6.1.2.1", "model": "CJ2", "master_address": 3, "gateway_count": 2,
            // nested values follow the same rules
            "memory": {"1": 5, "2": "abc"}, "bad_decode_tags": ["A", "B"],
        });
        let secrets = json!({
            // credentials and names of environment variables: replaced whatever they hold
            "password_env": "OPCUA_PASSWORD", "username_env": "OPCUA_USER", "community_env": "SNMP_COMMUNITY",
            "auth_password_env": "SNMP_AUTH", "private_key_password_env": "KEY_PW", "password": "hunter2!",
            "token": 12345, "user": "ada", "private_key": "pki/own/key.pem", "community": "s3cret-ro",
        });
        let places = json!({
            // where things are: replaced
            "endpoint": "opc.tcp://plc7.plant.example:4840/ua", "ams_net_id": "192.168.1.10.1.1",
            "source_net_id": "192.168.1.99.1.1", "mac": "0a141e28bac0", "bbmd": "192.0.2.9:47808",
            "application_uri": "urn:opentag:client", "certificate": "/etc/opentag/client.der",
            "server_certificate": "C:\\pki\\server.der", "time_zone": "Europe/Berlin", "contact": "ada@plant.example",
            "note": "see 10.9.8.7", "peer": "plc7.plant.example",
        });
        let mut params = Map::new();
        let mut expected = Map::new();
        for (part, replaced) in [(&kept, false), (&secrets, true), (&places, true)] {
            for (k, v) in part.as_object().unwrap() {
                params.insert(k.clone(), v.clone());
                expected.insert(k.clone(), if replaced { json!(REDACTED) } else { v.clone() });
            }
        }
        let env = |name: &str| (name == "OPCUA_PASSWORD").then(|| "correct horse".to_string());
        let out = Json::Object(r.params(&params, &env));
        assert_eq!(out, Json::Object(expected));
        // what was replaced in the params is replaced in every later message too: the name of the variable, its
        // value, a secret written in the params, the endpoint
        assert_eq!(
            r.foreign("login failed for OPCUA_USER with OPCUA_PASSWORD='correct horse' (hunter2!) at opc.tcp://plc7.plant.example:4840/ua"),
            "login failed for [redacted] with [redacted]='[redacted]' ([redacted]) at [redacted]"
        );
        assert_eq!(r.foreign("community s3cret-ro refused"), "community [redacted] refused");
        // a short secret is not searched for in other texts: it would match by accident
        assert_eq!(r.foreign("user ada"), "user ada");
        let text = serde_json::to_string(&out).unwrap();
        for leak in ["hunter2", "OPCUA", "SNMP_", "plant.example", "192.168", "correct horse", "Berlin", "s3cret"] {
            assert!(!text.contains(leak), "{leak} in {text}");
        }
    }

    #[test]
    fn identity_keeps_the_make_and_loses_what_names_one_device_or_site() {
        let r = redactor();
        let identity = json!({
            // S7, Logix, ADS, BACnet, SNMP, FINS, MELSEC, DNP3 fields as the drivers report them
            "module_type_name": "CPU 1214C", "order_code": "6ES7 214-1AG40-0XB0", "firmware": "V4.2.1.0",
            "serial_number": "S C-X4U123", "as_name": "Boiler house", "module_name": "PLC_1", "copyright": "Original Siemens Equipment",
            "rack": 0, "slot": 1, "pdu_negotiated": 240,
            "vendor": "Rockwell Automation", "product_name": "1756-L83E/B", "revision": "32.11", "serial": "00c0ffee",
            "program_name": "MainProgram", "product_code": 166,
            "model": "Linux 5.15 on 10.1.2.3", "ams_net_id": "192.168.1.10.1.1", "ams_port": 851,
            "object_name": "AHU-3 North", "device_instance": 1234, "vendor_id": 5,
            "name": "sw-core-01", "location": "Building 4", "contact": "ada@plant.example", "uptime_s": 1234.5,
            "object_id": "1.3.6.1.4", "version": "1.2.3.4", "cpu_type": "Q03UDE", "simulated": true, "empty": null,
            "note": "answered by plc7.plant.example", "links": {"serial": "x", "state": "ok at 10.0.0.5"}, "list": ["10.0.0.6", 1],
        });
        let out = Json::Object(r.identity(identity.as_object().unwrap()));
        assert_eq!(
            out,
            json!({
                "module_type_name": "CPU 1214C", "order_code": "6ES7 214-1AG40-0XB0", "firmware": "V4.2.1.0",
                "serial_number": "[redacted]", "as_name": "[redacted]", "module_name": "[redacted]", "copyright": "Original Siemens Equipment",
                "rack": 0, "slot": 1, "pdu_negotiated": 240,
                "vendor": "Rockwell Automation", "product_name": "1756-L83E/B", "revision": "32.11", "serial": "[redacted]",
                "program_name": "[redacted]", "product_code": 166,
                "model": "Linux 5.15 on [ip]", "ams_net_id": "[redacted]", "ams_port": 851,
                "object_name": "[redacted]", "device_instance": 1234, "vendor_id": 5,
                "name": "[redacted]", "location": "[redacted]", "contact": "[redacted]", "uptime_s": 1234.5,
                "object_id": "1.3.6.1.4", "version": "1.2.3.4", "cpu_type": "Q03UDE", "simulated": true, "empty": null,
                "note": "answered by [host]", "links": {"serial": "[redacted]", "state": "ok at [ip]"}, "list": ["[ip]", 1],
            })
        );
    }

    #[test]
    fn redact_names_gives_every_name_an_alias() {
        let mut r = redactor();
        r.add_name("Plant A/PLC1", "channel-1/device-1");
        r.add_name("Plant A", "channel-1");
        r.add_name("PLC1", "device-1");
        r.add_name("FLOW_1", "tag-0001");
        r.add_name("T", "tag-0002");
        r.add_name("42", "tag-0003");
        r.add_name("tag", "tag-0004");
        assert!(r.names_redacted());
        // the report's own fields: every name, whatever its length
        assert_eq!(r.name("Plant A/PLC1"), "channel-1/device-1");
        assert_eq!(r.name("T"), "tag-0002");
        assert_eq!(r.name("42"), "tag-0003");
        assert_eq!(r.name("unknown"), "unknown");
        // inside a driver's message: names of three characters or more that are not numbers
        assert_eq!(
            r.foreign("device Plant A/PLC1 is not in channel Plant A: FLOW_1 and tag, T, 42"),
            "device channel-1/device-1 is not in channel channel-1: tag-0001 and tag-0004, T, 42"
        );
        assert_eq!(r.foreign_keep_numbers("PLC1 block 40.1.2.3"), "device-1 block 40.1.2.3");
        // params are not searched for names: a tag called `tcp` must not turn `"transport": "tcp"` into an alias
        let out = r.params(json!({"transport": "tag", "bad_decode_tags": ["FLOW_1"]}).as_object().unwrap(), &|_| None);
        assert_eq!(Json::Object(out), json!({"transport": "tag", "bad_decode_tags": ["FLOW_1"]}));
    }

    #[test]
    fn keys_are_classified_by_what_the_drivers_use() {
        for k in [
            "password_env",
            "username_env",
            "community_env",
            "auth_password_env",
            "priv_password_env",
            "ENV",
            "Password",
            "api_token",
            "user",
            "private_key",
        ] {
            assert!(is_credential_key(k), "{k}");
        }
        for k in [
            "auth_protocol",
            "priv_protocol",
            "security_level",
            "key_extension",
            "use_bulk",
            "user_data",
            "environment",
            "certificate",
        ] {
            assert!(!is_credential_key(k), "{k}");
        }
        for k in ["endpoint", "ams_net_id", "source_net_id", "mac", "bbmd", "application_uri", "host", "ip"] {
            assert!(is_address_key(k), "{k}");
        }
        for k in ["Endpoint_URL", "server_certificate", "hostname", "gateway", "peer"] {
            assert!(is_address_key(k), "{k}");
        }
        for k in [
            "max_apdu",
            "zip",
            "master_address",
            "ams_port",
            "skip",
            "security_policy",
            "security_level",
            "machine",
            "curious",
        ] {
            assert!(!is_address_key(k), "{k}");
        }
        assert_eq!(dotted_octets("1.2.3.4"), Some(4));
        assert_eq!(dotted_octets("1.2.3.256"), None);
        assert_eq!(dotted_octets("1..3"), None);
        assert!(is_ipv6("fe80::1") && is_ipv6("::") && !is_ipv6("1:2:3") && !is_ipv6("1:::2") && !is_ipv6("12345::1"));
    }

    #[test]
    fn the_standby_connections_and_the_certificate_files_of_an_rtu_are_replaced() {
        let params = json!({"standby_connections": ["rtu-b", "rtu-c:2405"], "tls": true, "ca_file": "/etc/site-x/ca.pem",
                            "private_key": "rtu.key", "t1_s": 15});
        let shown = Redactor::new(true).params(params.as_object().unwrap(), &|_| None);
        assert_eq!((&shown["tls"], &shown["t1_s"]), (&json!(true), &json!(15)));
        let text = json!(shown).to_string();
        for private in ["rtu-b", "rtu-c", "site-x", "rtu.key"] {
            assert!(!text.contains(private), "{text}");
        }
    }
}
