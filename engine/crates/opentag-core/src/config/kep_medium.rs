//! The physical medium of a KEPServerEX serial channel (#108, D-779): a COM port, a modem, Ethernet encapsulation (a
//! terminal server) or nothing. Only encapsulation over TCP/IP becomes a transport; everything else that is not a COM port
//! stays `unmapped` and is reported, so nothing is dropped without a word.
//!
//! The codes and the property names are those of public clients of the KEPServerEX Configuration API
//! (atc-net/atc-kepware: none 0, COM port 1, modem 2, encapsulation 3; protocol UDP 0, TCP/IP 1); one real export has
//! code 1 on COM channels. No real export of an encapsulated channel was seen.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value as Json};

use super::models::Channel;
use crate::pyfmt::{py_repr_json, py_repr_str, py_str};

type Obj = Map<String, Json>;

const MEDIUM: &str = "SERIAL_COMMUNICATIONS_PHYSICAL_MEDIUM";
/// What KEPServerEX connects to when the port was never changed.
const DEFAULT_PORT: i64 = 2101;
/// The key in a device's `source` that says what the export said, when it was not a COM port.
pub(super) const SOURCE_KEY: &str = "kep_medium";

#[derive(Debug, Clone, PartialEq)]
enum Medium {
    /// Also when the export does not say.
    Com,
    Nothing,
    Modem,
    Encapsulation,
    Unknown(Json),
}

fn medium(ch: &Obj) -> Medium {
    let Some(value) = by_suffix(ch, &[MEDIUM]) else { return Medium::Com };
    match number(value) {
        Some(0) => Medium::Nothing,
        Some(1) => Medium::Com,
        Some(2) => Medium::Modem,
        Some(3) => Medium::Encapsulation,
        _ => Medium::Unknown(value.clone()),
    }
}

fn by_suffix<'a>(o: &'a Obj, suffixes: &[&str]) -> Option<&'a Json> {
    let found = |k: &str| suffixes.iter().any(|s| k.to_ascii_uppercase().ends_with(s));
    o.iter().find(|(k, v)| found(k) && !v.is_null()).map(|(_, v)| v)
}

fn number(v: &Json) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

/// A property of the terminal server: the device's wins over the channel's.
fn terminal<'a>(ch: &'a Obj, dev: &'a Obj, name: &str, set: impl Fn(&Json) -> bool) -> Option<&'a Json> {
    let suffixes = [format!("ETHERNET_COMMUNICATIONS_{name}"), format!("ENCAPSULATION_{name}")];
    let suffixes: Vec<&str> = suffixes.iter().map(String::as_str).collect();
    [dev, ch].into_iter().filter_map(|o| by_suffix(o, &suffixes)).find(|v| set(v))
}

/// How the devices of a serial channel are reached, when it is not a plain COM port.
pub(super) struct Link {
    /// `params.transport`: `tcp` or `unmapped`.
    pub transport: &'static str,
    /// Host and port of the terminal server, for `tcp`.
    pub terminal: Option<(String, i64)>,
    /// What goes into the device's `source` under [`SOURCE_KEY`].
    pub medium: &'static str,
}

impl Link {
    fn unmapped(medium: &'static str) -> Self {
        Self { transport: "unmapped", terminal: None, medium }
    }
}

/// `None`: a COM port, to be handled by the driver's own mapping. What is said about it goes to `problems`.
pub(super) fn link(ch: &Obj, dev: &Obj, dev_id: &str, problems: &mut Vec<String>) -> Option<Link> {
    Some(match medium(ch) {
        Medium::Com => return None,
        Medium::Nothing => {
            problems.push(format!(
                "{dev_id}: the KEPServer channel has no physical medium; the device is skipped until you set its transport, host and port"
            ));
            Link::unmapped("none")
        }
        Medium::Modem => {
            problems.push(format!(
                "{dev_id}: the KEPServer channel is on a modem, which opentag does not dial: imported disabled; the line settings are kept. To reach it through a serial-over-TCP gateway, set transport tcp with host and port and enable the device"
            ));
            Link::unmapped("modem")
        }
        Medium::Unknown(code) => {
            problems.push(format!(
                "{dev_id}: unknown physical medium {}; the device is skipped until you set its transport, host and port",
                py_repr_json(&code)
            ));
            Link::unmapped("unknown")
        }
        Medium::Encapsulation => encapsulation(ch, dev, dev_id, problems),
    })
}

fn encapsulation(ch: &Obj, dev: &Obj, dev_id: &str, problems: &mut Vec<String>) -> Link {
    let text = |v: &Json| py_str(v).trim().to_string();
    let host = terminal(ch, dev, "IP", |v| !matches!(text(v).as_str(), "" | "0.0.0.0" | "255.255.255.255")).map(text);
    let protocol = terminal(ch, dev, "PROTOCOL", |_| true);
    // TCP/IP is KEPServerEX's default, so a channel that does not say uses it
    if let Some(p) = protocol.filter(|p| number(p) != Some(1)) {
        let medium = if number(p) == Some(0) { "udp" } else { "unknown" };
        let what = if medium == "udp" { "UDP".to_string() } else { format!("the protocol {}", py_repr_json(p)) };
        problems.push(format!(
            "{dev_id}: the terminal server{} is reached over {what}, which opentag does not speak; the device stays skipped until a TCP transport is set (transport tcp, host, port)",
            host.as_deref().map_or_else(String::new, |h| format!(" {h}"))
        ));
        return Link::unmapped(medium);
    }
    let Some(host) = host else {
        problems.push(format!(
            "{dev_id}: Ethernet encapsulation without the address of the terminal server in the export; set the device's host, port and transport tcp"
        ));
        return Link::unmapped("unknown");
    };
    let port = terminal(ch, dev, "PORT", |_| true).and_then(number).filter(|p| (1..=65_535).contains(p));
    if port.is_none() {
        problems.push(format!(
            "{dev_id}: no usable port of the terminal server {} in the export: {DEFAULT_PORT}, KEPServerEX's default, is used; check it",
            py_repr_str(&host)
        ));
    }
    Link { transport: "tcp", terminal: Some((host, port.unwrap_or(DEFAULT_PORT))), medium: "tcp" }
}

/// A line for a channel on a modem or an unknown medium, whatever its driver: also one whose devices are left out.
pub(super) fn channel_note(ch: &Obj, name: &str, kep_driver: &str) -> Option<String> {
    let what = match medium(ch) {
        Medium::Com | Medium::Nothing | Medium::Encapsulation => return None,
        Medium::Modem => "a modem".to_string(),
        Medium::Unknown(code) => format!("the unknown physical medium {}", py_repr_json(&code)),
    };
    Some(format!("channel {} ({kep_driver}) is on {what}", py_repr_str(name)))
}

/// `serial_media` of the import summary: the devices by what the export says their line is, COM ports left out.
pub(super) fn summary(channels: &[Channel]) -> Option<Json> {
    let mut by: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for dev in channels.iter().flat_map(|c| &c.devices) {
        if let Some(medium) = dev.source.get(SOURCE_KEY).and_then(Json::as_str) {
            by.entry(medium.to_string()).or_default().push(&dev.id);
        }
    }
    (!by.is_empty()).then(|| json!(by))
}
