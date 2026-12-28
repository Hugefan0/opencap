//! What `check` advises (PRJ-15, D-776): the devices to take out of a channel that has more to do than time, and the endpoints
//! that several channels poll. It changes nothing.

use std::collections::{BTreeMap, HashMap};

use opentag_core::config::drivers::{driver_info, Connections, DriverInfo, Link};
use opentag_core::config::{Channel, Device};
use opentag_core::estimate::{estimate_devices, estimate_groups};
use opentag_core::pyfmt::{py_percent0, py_str, py_truthy};
use opentag_core::registry::Registry;
use serde_json::{json, Value};

/// How many names a line of text spells out. The JSON has them all.
const NAMES_SHOWN: usize = 5;

/// Devices that go to a channel of their own together: one device, or all of a serial line, which carries one request at a time.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Unit {
    devices: Vec<String>,
    load: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Hint {
    /// A channel with an estimated load over 100 %.
    OwnChannel {
        channel: String,
        load: f64,
        /// Each to a channel of its own.
        moves: Vec<Unit>,
        /// The load of the channel after the moves.
        load_after: f64,
        /// Over 100 % on their own: only a slower scan or fewer tags help.
        too_slow: Vec<Unit>,
    },
    /// A serialization group with an estimated load over 100 %.
    SharedMedium { group: String, channels: Vec<String>, load: f64 },
    /// More than one channel polls it, or more devices than it takes connections.
    SharedEndpoint {
        endpoint: String,
        channels: Vec<String>,
        devices: Vec<String>,
        /// `None`: the protocol has no connections (UDP).
        connections: Option<usize>,
        /// How many connections it takes, and what it is.
        limit: Option<(usize, &'static str)>,
        /// One serial line: the channels share the connection and wait for each other.
        one_line: bool,
    },
}

/// `all` is every channel of the project, `site` the one the check is limited to; `registry` has the plans of the checked ones.
pub(super) fn hints(all: &[Channel], site: Option<&str>, registry: &Registry, rtt_ms: f64) -> Vec<Hint> {
    let checked = |name: &str| site.is_none_or(|s| s == name);
    let mut out: Vec<Hint> =
        all.iter().filter(|c| c.enabled && checked(&c.name)).filter_map(|c| own_channel(c, registry, rtt_ms)).collect();
    out.extend(shared_mediums(all, registry, rtt_ms).into_iter().filter(|h| match h {
        Hint::SharedMedium { channels, .. } => channels.iter().any(|c| checked(c)),
        _ => true,
    }));
    out.extend(shared_endpoints(all).into_iter().filter(|h| match h {
        Hint::SharedEndpoint { channels, .. } => channels.iter().any(|c| checked(c)),
        _ => true,
    }));
    out
}

/// The channels of a serialization group send one request at a time over all of them (D-768): what one of them gives away, another
/// has to do. So there is no advice to move a device, and the group is judged as a whole.
fn shared_mediums(all: &[Channel], registry: &Registry, rtt_ms: f64) -> Vec<Hint> {
    estimate_groups(all, registry, rtt_ms)
        .into_iter()
        .filter(|(_, (_, sum))| sum.load > 1.0)
        .map(|(group, (channels, sum))| Hint::SharedMedium { group, channels, load: sum.load })
        .collect()
}

fn own_channel(channel: &Channel, registry: &Registry, rtt_ms: f64) -> Option<Hint> {
    if channel.serialization_group.is_some() {
        return None;
    }
    // with the pauses of the channel, which a channel of its own keeps
    let load_of = |units: &[Vec<&Device>]| estimate_devices(channel, &units.concat(), registry, rtt_ms).load;
    let mut units: Vec<Vec<&Device>> = Vec::new();
    let mut lines: HashMap<String, usize> = HashMap::new();
    for d in channel.devices.iter().filter(|d| d.enabled) {
        let place = driver_info(&d.driver).and_then(|i| endpoint(d, &d.host, d.port, i));
        let line = place.filter(|p| p.link == Way::Line).map(|p| p.at);
        if let Some(at) = line.as_ref().and_then(|l| lines.get(l)) {
            units[*at].push(d);
            continue;
        }
        if let Some(l) = line {
            lines.insert(l, units.len());
        }
        units.push(vec![d]);
    }
    let load = load_of(&units);
    if load <= 1.0 {
        return None;
    }
    let unit = |devices: &Vec<&Device>| Unit {
        devices: devices.iter().map(|d| d.id.clone()).collect(),
        load: load_of(std::slice::from_ref(devices)),
    };
    let too_slow: Vec<Unit> = units.iter().map(unit).filter(|u| u.load > 1.0).collect();
    // the largest first: that takes the fewest moves. The last one stays, a channel of its own is what it has then
    units.sort_by(|a, b| unit(b).load.total_cmp(&unit(a).load));
    let last = units.len() - 1;
    let mut moves = Vec::new();
    let mut load_after = load;
    for (i, devices) in units.iter().enumerate().take(last) {
        if load_after <= 1.0 {
            break;
        }
        moves.push(unit(devices));
        // summed again and not subtracted: rounding must not leave it a hair over 100 %
        load_after = load_of(&units[i + 1..]);
    }
    Some(Hint::OwnChannel { channel: channel.name.clone(), load, moves, load_after, too_slow })
}

/// How the devices at one endpoint are reached.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Way {
    /// A connection for each device.
    Connections,
    /// UDP: there are none.
    Datagrams,
    /// One line, or one connection to the gateway in front of it: one device at a time.
    Line,
}

/// Where a driver goes, written the same for all who go there.
struct Place {
    at: String,
    link: Way,
}

/// Where `d` goes over the path `host:port`, its own or one of its `hosts`. `None`: nowhere, or not said yet.
fn endpoint(d: &Device, host: &str, port: i64, info: &DriverInfo) -> Option<Place> {
    let text = |name: &str| d.params.get(name).filter(|v| py_truthy(v)).map(|v| py_str(v).trim().to_string());
    let host = host.trim();
    let at = |scheme: &str| (!host.is_empty()).then(|| format!("{scheme}{}:{}", host.to_lowercase(), port));
    let of_the_driver = if info.over_udp(&d.params) { Way::Datagrams } else { Way::Connections };
    let (at, link) = match &info.link {
        Link::Simulated => return None,
        Link::Network => (at(""), of_the_driver),
        Link::NamedEndpoint => match text("endpoint") {
            // the path is a part of the same server
            Some(url) => {
                let rest = url.split_once("://").map_or(url.as_str(), |(_, r)| r);
                let server = rest.split('/').next().unwrap_or(rest).to_lowercase();
                let port = info.default_port.unwrap_or_default();
                (Some(if server.contains(':') { server } else { format!("{server}:{port}") }), of_the_driver)
            }
            None => (at(""), of_the_driver),
        },
        Link::Serial(line) => {
            match text("transport").unwrap_or_else(|| line.unset_transport.into()).to_lowercase().as_str() {
                "serial" => ((!host.is_empty()).then(|| format!("serial {host}")), Way::Line),
                "udp" => (at("udp "), Way::Datagrams),
                // to the device itself, each with a connection of its own
                "tcp" if line.needs_port_on_network => (at(""), of_the_driver),
                "tcp" => (at("tcp "), Way::Line),
                _ => return None,
            }
        }
    };
    at.map(|at| Place { at, link })
}

#[derive(Default)]
struct Users<'a> {
    channels: Vec<&'a str>,
    devices: Vec<&'a Device>,
    ways: Vec<Way>,
}

fn shared_endpoints(all: &[Channel]) -> Vec<Hint> {
    // the driver is no part of the key: two protocols on one host and port are one endpoint
    let mut by_endpoint: BTreeMap<String, Users> = BTreeMap::new();
    for c in all.iter().filter(|c| c.enabled) {
        for d in c.devices.iter().filter(|d| d.enabled) {
            let Some(info) = driver_info(&d.driver) else { continue };
            // the alternates, too (D-767): it is at one of them at a time, and may be at any
            for path in d.paths() {
                let Some(place) = endpoint(d, &path.host, path.port, info) else { continue };
                let users = by_endpoint.entry(place.at).or_default();
                if users.channels.last() != Some(&c.name.as_str()) {
                    users.channels.push(&c.name);
                }
                users.devices.push(d);
                users.ways.push(place.link);
            }
        }
    }
    by_endpoint
        .into_iter()
        .filter_map(|(endpoint, users)| {
            let infos = || users.devices.iter().filter_map(|d| Some((*d, driver_info(&d.driver)?)));
            let one_line = users.ways.contains(&Way::Line);
            let connected = users.ways.iter().filter(|w| **w == Way::Connections).count();
            let connections = if one_line { 1 } else { connected };
            let limit = infos().filter_map(|(d, i)| limit(d, i)).min();
            let over = limit.is_some_and(|(most, _)| connections > most);
            (users.channels.len() > 1 || over).then(|| Hint::SharedEndpoint {
                endpoint,
                channels: users.channels.iter().map(|c| c.to_string()).collect(),
                devices: users.devices.iter().map(|d| d.id.clone()).collect(),
                connections: (connections > 0).then_some(connections),
                limit,
                one_line,
            })
        })
        .collect()
}

fn limit(d: &Device, info: &DriverInfo) -> Option<(usize, &'static str)> {
    match info.connections {
        Connections::OnePerDevice => None,
        Connections::AtMost { most, when, what } => {
            when.is_none_or(|p| d.params.get(p).is_some_and(py_truthy)).then_some((usize::from(most), what))
        }
    }
}

fn names<S: AsRef<str>>(all: &[S]) -> String {
    let shown: Vec<&str> = all.iter().take(NAMES_SHOWN).map(AsRef::as_ref).collect();
    let more = all.len() - shown.len();
    format!("{}{}", shown.join(", "), if more > 0 { format!(" and {more} more") } else { String::new() })
}

fn unit_names(units: &[Unit]) -> String {
    names(&units.iter().map(|u| names(&u.devices)).collect::<Vec<_>>())
}

impl Hint {
    pub(super) fn text(&self) -> String {
        match self {
            Hint::OwnChannel { channel, load, moves, load_after, too_slow } => {
                let mut parts = vec![format!("channel {channel} has an estimated load of {}", py_percent0(*load))];
                if !moves.is_empty() {
                    parts.push(format!(
                        "{} to a channel of {} own, which leaves {}",
                        if moves.len() == 1 {
                            format!("move {}", unit_names(moves))
                        } else {
                            format!("move each of {}", unit_names(moves))
                        },
                        if moves.len() == 1 && moves[0].devices.len() > 1 { "their" } else { "its" },
                        py_percent0(*load_after)
                    ));
                }
                if !too_slow.is_empty() {
                    parts.push(format!(
                        "over 100% alone, so a channel of its own is not enough: {} (scan slower or read less)",
                        unit_names(too_slow)
                    ));
                }
                parts.join("; ")
            }
            Hint::SharedMedium { group, channels, load } => format!(
                "serialization group {group} ({}) has an estimated load of {}; its channels take turns on one medium, so moving devices \
                 does not help (scan slower or read less)",
                names(channels),
                py_percent0(*load)
            ),
            Hint::SharedEndpoint { endpoint, channels, devices, connections, limit, one_line } => {
                let who = if channels.len() > 1 {
                    format!("{} channels ({}) poll", channels.len(), names(channels))
                } else {
                    format!("channel {} polls", names(channels))
                };
                let mut text = format!("{who} {endpoint}: {} device(s)", devices.len());
                if *one_line {
                    text += " on one line, so the channels wait for each other";
                } else if let Some(n) = connections {
                    text += &format!(", up to {n} connection(s)");
                }
                if let Some((most, what)) = limit {
                    text += &format!("; {what} takes {most}");
                }
                text
            }
        }
    }

    pub(super) fn to_json(&self) -> Value {
        let share = |v: f64| (v * 10_000.0).round() / 10_000.0;
        let units = |all: &[Unit]| -> Vec<Value> {
            all.iter().map(|u| json!({"devices": u.devices, "load": share(u.load)})).collect()
        };
        match self {
            Hint::OwnChannel { channel, load, moves, load_after, too_slow } => json!({
                "kind": "own_channel", "channel": channel, "load": share(*load), "move": units(moves),
                "load_after": share(*load_after), "too_slow": units(too_slow), "text": self.text(),
            }),
            Hint::SharedMedium { group, channels, load } => json!({
                "kind": "shared_medium", "group": group, "channels": channels, "load": share(*load), "text": self.text(),
            }),
            Hint::SharedEndpoint { endpoint, channels, devices, connections, limit, one_line } => json!({
                "kind": "shared_endpoint", "endpoint": endpoint, "channels": channels, "devices": devices,
                "connections": connections, "limit": limit.map(|(n, _)| n), "limit_of": limit.map(|(_, w)| w),
                "over_limit": limit.is_some_and(|(most, _)| connections.is_some_and(|n| n > most)),
                "one_line": one_line, "text": self.text(),
            }),
        }
    }
}

#[cfg(test)]
mod tests;
