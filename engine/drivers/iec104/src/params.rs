//! Typed view of `Device.params` for iec104 (docs/driver_params.md). Unknown keys are ignored; `null` means the
//! default. The timers and windows have the standard names and values of IEC 60870-5-104 (k, w, t0 to t3).

use opentag_core::net;
use opentag_core::time::Zone;

use std::time::Duration;

use serde_json::Value as Json;

use opentag_core::config::Device;
use opentag_core::params::Params;
use opentag_core::pyfmt::py_repr_json;
use opentag_tls::{Files, ServerName};

use crate::conn::{Endpoint, Tls};

/// Connections besides the device's own. The standard has no limit; a station has two or three.
const MAX_STANDBYS: usize = 7;

#[derive(Debug, Clone, PartialEq)]
pub struct Iec104Params {
    /// `bind_address` (D-781).
    pub bind: Option<std::net::IpAddr>,
    /// The stations (common addresses) that are interrogated; the common addresses the tags name are added.
    pub common_addresses: Vec<u16>,
    pub originator: u8,
    pub k: u16,
    pub w: u16,
    /// Connection establishment (TCP connect).
    pub t0: Duration,
    /// Acknowledgement of a sent I frame, STARTDT or TESTFR.
    pub t1: Duration,
    /// Acknowledge received I frames with an S frame after this long without one of our own.
    pub t2: Duration,
    /// Idle time before the test frame.
    pub t3: Duration,
    /// Seconds between general interrogations; 0 = only at connect and after an end of initialisation.
    pub gi_interval_s: u32,
    /// Seconds between counter interrogations; 0 = only at connect. They are sent only when a tag reads a counter.
    pub counter_interval_s: u32,
    /// An interrogation must be confirmed and terminated within this time.
    pub gi_timeout: Duration,
    /// The zone the station's CP24/CP56 times are in.
    pub time_zone: Zone,
    /// Use the station's time tags as `source_ts` (false: the arrival time).
    pub use_device_time: bool,
    /// More ways to the same station, `(host, port)`: with the device's own address they are a redundancy group (D-772).
    pub standby_connections: Vec<(String, u16)>,
    /// The pause before a standby that failed is tried again.
    pub standby_retry: Duration,
    /// `None`: without TLS.
    pub tls: Option<Tls>,
}

/// Seconds, whole or fractional. The standard allows 1..=255 (t3 up to 172800); a fraction down to 0.05 is for tests.
fn seconds(p: &Params, key: &str, max: f64, default: f64) -> Result<Duration, String> {
    let s = match p.get(key) {
        None => default,
        Some(v) => v.as_f64().ok_or_else(|| p.bad(key, "expected a number of seconds"))?,
    };
    if !(0.05..=max).contains(&s) {
        return Err(p.bad(key, format!("must be 0.05..{max} seconds")));
    }
    Ok(Duration::from_secs_f64(s))
}

fn common_addresses(p: &Params) -> Result<Vec<u16>, String> {
    let list = match p.get("common_addresses") {
        None => return Ok(vec![1]),
        Some(Json::Array(list)) => list,
        Some(_) => return Err(p.bad("common_addresses", "expected a list of numbers")),
    };
    let address = |v: &Json| {
        let n = v.as_u64().and_then(|n| u16::try_from(n).ok()).filter(|n| (1..=65_534).contains(n));
        n.ok_or_else(|| {
            format!("iec104 param common_addresses: {} is not a common address (1..65534)", py_repr_json(v))
        })
    };
    let mut out = list.iter().map(address).collect::<Result<Vec<_>, _>>()?;
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

/// `host`, `host:port` or `[ipv6]:port`.
fn address(text: &str, default_port: u16) -> Option<(String, u16)> {
    let (host, port) = match text.strip_prefix('[') {
        Some(rest) => {
            let (host, rest) = rest.split_once(']')?;
            (host, if rest.is_empty() { None } else { Some(rest.strip_prefix(':')?) })
        }
        None if text.matches(':').count() == 1 => text.split_once(':').map(|(host, port)| (host, Some(port)))?,
        None => (text, None),
    };
    let port = port.map_or(Some(default_port), |p| p.parse().ok()).filter(|p| *p > 0)?;
    let is_host = !host.is_empty() && !host.contains(|c: char| c.is_whitespace() || "/[]".contains(c));
    is_host.then(|| (host.to_string(), port))
}

fn standby_connections(p: &Params, device: &Device) -> Result<Vec<(String, u16)>, String> {
    const KEY: &str = "standby_connections";
    let list = match p.get(KEY) {
        None => return Ok(Vec::new()),
        Some(Json::Array(list)) => list,
        Some(_) => return Err(p.bad(KEY, "expected a list such as [\"192.0.2.12:2404\"]")),
    };
    if list.len() > MAX_STANDBYS {
        return Err(p.bad(KEY, format!("at most {MAX_STANDBYS} connections besides the device's own")));
    }
    let own_port = u16::try_from(device.port).unwrap_or(0);
    let mut all = vec![(device.host.to_lowercase(), own_port)];
    for v in list {
        let bad = |why: &str| format!("iec104 param {KEY}: {} {why}", py_repr_json(v));
        let (host, port) =
            v.as_str().and_then(|s| address(s.trim(), own_port)).ok_or_else(|| bad("is not a host or host:port"))?;
        let at = (host.to_lowercase(), port);
        if all.contains(&at) {
            return Err(bad("is there already"));
        }
        all.push(at);
    }
    Ok(all.split_off(1))
}

fn tls(p: &Params) -> Result<Option<Tls>, String> {
    if !p.flag("tls", false)? {
        return Ok(None);
    }
    let text = |key: &str| match p.get(key) {
        None => Ok(None),
        Some(Json::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Json::String(s)) => Ok(Some(s.trim().to_string())),
        Some(_) => Err(p.bad(key, "expected a text")),
    };
    let file = |key: &str| text(key)?.ok_or_else(|| format!("iec104: tls needs {key}, the path of a file"));
    let files =
        Files { ca_file: file("ca_file")?, certificate: file("certificate")?, private_key: file("private_key")? };
    let server_name = text("tls_server_name")?;
    if server_name.as_ref().is_some_and(|name| ServerName::try_from(name.clone()).is_err()) {
        return Err(p.bad("tls_server_name", "not a host name or an address"));
    }
    Ok(Some(Tls { files, server_name }))
}

impl Iec104Params {
    /// Every connection of the device in the order in which they are tried: its own address first.
    pub fn endpoints(&self, device: &Device) -> Vec<Endpoint> {
        let own = (device.host.clone(), u16::try_from(device.port).unwrap_or(0));
        let all = std::iter::once(own).chain(self.standby_connections.iter().cloned());
        all.map(|(host, port)| Endpoint { host, port, bind: self.bind, tls: self.tls.clone() }).collect()
    }

    pub fn from_device(device: &Device) -> Result<Self, String> {
        let p = Params::new("iec104", &device.params);
        let common_addresses = common_addresses(&p)?;
        let k = p.int("k", 1..=32_767)?.unwrap_or(12);
        let w = p.int("w", 1..=32_767)?.unwrap_or(8);
        if w > k {
            return Err(format!("iec104: w={w} is larger than k={k}: the station would never be acknowledged in time"));
        }
        let t1 = seconds(&p, "t1_s", 255.0, 15.0)?;
        let t2 = seconds(&p, "t2_s", 255.0, 10.0)?;
        if t2 >= t1 {
            return Err(format!("iec104: t2_s={} must be smaller than t1_s={}", t2.as_secs_f64(), t1.as_secs_f64()));
        }
        let time_zone = p.get("time_zone").map(|v| {
            v.as_str()
                .and_then(|s| s.parse::<Zone>().ok())
                .ok_or_else(|| p.bad("time_zone", "not an IANA zone name such as UTC or Europe/Berlin"))
        });
        Ok(Self {
            bind: net::bind_address(&device.params).map_err(|e| format!("iec104: {e}"))?,
            common_addresses,
            originator: p.int("originator_address", 0..=u8::MAX)?.unwrap_or(0),
            k,
            w,
            t0: seconds(&p, "t0_s", 255.0, 30.0)?,
            t1,
            t2,
            t3: seconds(&p, "t3_s", 172_800.0, 20.0)?,
            gi_interval_s: p.int("gi_interval_s", 0..=2_592_000)?.unwrap_or(3600),
            counter_interval_s: p.int("counter_interval_s", 0..=2_592_000)?.unwrap_or(0),
            gi_timeout: seconds(&p, "gi_timeout_s", 3600.0, 30.0)?,
            time_zone: time_zone.transpose()?.unwrap_or(Zone::UTC),
            use_device_time: p.flag("use_device_time", true)?,
            standby_connections: standby_connections(&p, device)?,
            standby_retry: seconds(&p, "standby_retry_s", 3600.0, 10.0)?,
            tls: tls(&p)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn device(params: Json) -> Device {
        let mut d = Device::new("A/B", "A", "B", "iec104", "127.0.0.1", 2404, vec![]);
        d.params = params.as_object().cloned().unwrap_or_default();
        d
    }

    #[test]
    fn defaults_are_the_standard_ones() {
        let p = Iec104Params::from_device(&device(json!({}))).unwrap();
        assert_eq!((p.k, p.w), (12, 8));
        assert_eq!((p.t0.as_secs(), p.t1.as_secs(), p.t2.as_secs(), p.t3.as_secs()), (30, 15, 10, 20));
        assert_eq!(p.common_addresses, [1]);
        assert!(p.use_device_time);
    }

    #[test]
    fn bad_values_are_refused_with_their_name() {
        for (params, needle) in [
            (json!({"k": 0}), "k=0"),
            (json!({"k": 4, "w": 5}), "w=5 is larger than k=4"),
            (json!({"t1_s": 5, "t2_s": 5}), "t2_s"),
            (json!({"t3_s": "x"}), "t3_s"),
            (json!({"common_addresses": [0]}), "common_addresses"),
            (json!({"common_addresses": 3}), "list"),
            (json!({"time_zone": "Mars/Base"}), "time_zone"),
            (json!({"use_device_time": "yes"}), "use_device_time"),
            (json!({"originator_address": 256}), "originator_address"),
            (json!({"standby_connections": "192.0.2.12"}), "expected a list"),
            (json!({"standby_connections": ["192.0.2.12:0"]}), "'192.0.2.12:0' is not a host"),
            (json!({"standby_connections": ["a b"]}), "'a b' is not a host"),
            (json!({"standby_connections": ["127.0.0.1"]}), "'127.0.0.1' is there already"),
            (json!({"standby_connections": ["192.0.2.12", "192.0.2.12:2404"]}), "'192.0.2.12:2404' is there already"),
            (json!({"standby_connections": ["1", "2", "3", "4", "5", "6", "7", "8"]}), "at most 7"),
            (json!({"standby_retry_s": 0}), "standby_retry_s"),
            (json!({"tls": "yes"}), "tls"),
            (json!({"tls": true, "certificate": "a.pem", "private_key": "a.key"}), "tls needs ca_file"),
            (json!({"tls": true, "ca_file": "ca.pem", "private_key": "a.key"}), "tls needs certificate"),
            (
                json!({"tls": true, "ca_file": "ca.pem", "certificate": "a.pem", "private_key": ""}),
                "tls needs private_key",
            ),
        ] {
            let e = Iec104Params::from_device(&device(params.clone())).unwrap_err();
            assert!(e.contains(needle), "{params}: {e}");
        }
    }

    #[test]
    fn a_redundancy_group_is_the_address_of_the_device_and_the_standbys() {
        let d =
            device(json!({"standby_connections": ["192.0.2.12", "rtu-b:2405", "[2001:db8::1]:2406", "2001:db8::2"]}));
        let all = Iec104Params::from_device(&d).unwrap().endpoints(&d);
        let all: Vec<String> = all.iter().map(Endpoint::to_string).collect();
        assert_eq!(
            all,
            ["127.0.0.1:2404", "192.0.2.12:2404", "rtu-b:2405", "[2001:db8::1]:2406", "[2001:db8::2]:2404"]
        );
    }

    #[test]
    fn tls_is_off_unless_asked_for_and_wants_all_three_files() {
        let mut params = json!({"ca_file": "ca.pem", "certificate": "a.pem", "private_key": "a.key"});
        assert_eq!(Iec104Params::from_device(&device(params.clone())).unwrap().tls, None);
        params["tls"] = json!(true);
        params["tls_server_name"] = json!("rtu-1");
        let tls = Iec104Params::from_device(&device(params)).unwrap().tls.unwrap();
        assert_eq!((tls.files.private_key.as_str(), tls.server_name.as_deref()), ("a.key", Some("rtu-1")));
    }

    #[test]
    fn zones_lists_and_fractions() {
        let p = Iec104Params::from_device(&device(
            json!({"time_zone": "Europe/Berlin", "common_addresses": [5, 2, 5], "t1_s": 0.5, "t2_s": 0.1}),
        ))
        .unwrap();
        assert_eq!(p.time_zone, "Europe/Berlin".parse().unwrap());
        assert_eq!(p.common_addresses, [2, 5]);
        assert_eq!(p.t1, Duration::from_millis(500));
    }
}
