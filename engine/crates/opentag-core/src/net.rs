//! Connecting a driver to a device (D-781): the host name is resolved at every call, no address is kept, and with
//! `params.bind_address` the socket is bound to that local address first. It never falls back to another address.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use serde_json::{Map, Value as Json};
use tokio::net::{TcpSocket, TcpStream, UdpSocket};

/// The device parameter.
pub const BIND_ADDRESS: &str = "bind_address";

/// The local address the device's traffic leaves from: `None` when the parameter is absent, `null` or empty.
pub fn bind_address(params: &Map<String, Json>) -> Result<Option<IpAddr>, String> {
    let text = match params.get(BIND_ADDRESS) {
        None | Some(Json::Null) => return Ok(None),
        Some(Json::String(s)) if s.trim().is_empty() => return Ok(None),
        Some(Json::String(s)) => s.trim(),
        Some(_) => return Err("params.bind_address: must be an IPv4 or IPv6 address as text".into()),
    };
    let ip: IpAddr =
        text.parse().map_err(|_| format!("params.bind_address: '{text}' is not an IPv4 or IPv6 address"))?;
    if ip.is_unspecified() || ip.is_multicast() || ip == IpAddr::V4(Ipv4Addr::BROADCAST) {
        return Err(format!("params.bind_address: '{text}' is not the address of one network interface"));
    }
    Ok(Some(ip))
}

/// For a driver that cannot bind its socket: a set `bind_address` is refused, so that it is never silently ignored.
pub fn refuse_bind_address(params: &Map<String, Json>, driver: &str, why: &str) -> Result<(), String> {
    match params.get(BIND_ADDRESS) {
        None | Some(Json::Null) => Ok(()),
        Some(Json::String(s)) if s.trim().is_empty() => Ok(()),
        Some(_) => Err(format!("params.bind_address: the {driver} driver cannot use it: {why}")),
    }
}

fn family(ip: IpAddr) -> &'static str {
    if ip.is_ipv4() {
        "IPv4"
    } else {
        "IPv6"
    }
}

/// Why a socket cannot leave from `bind` to reach `host`, as far as it can be said without the network: the address is not
/// one of this computer's, or `host` is an address of the other family. `None` = nothing speaks against it.
pub fn bind_problem(bind: IpAddr, host: &str) -> Option<String> {
    // the operating system says which addresses are its own: only those can be bound. Nothing is sent.
    if let Err(e) = std::net::UdpSocket::bind((bind, 0)) {
        return Some(format!("cannot bind to the local address {bind}: it is not an address of this computer ({e})"));
    }
    match host.trim().parse::<IpAddr>() {
        Ok(target) if target.is_ipv4() != bind.is_ipv4() => Some(format!(
            "cannot bind to the local address {bind}: it is {} and the host {target} is {}; they must be of the same family",
            family(bind),
            family(target)
        )),
        _ => None,
    }
}

/// The addresses of `host` now, only those of the family of `bind` when it is set.
pub async fn resolve(host: &str, port: u16, bind: Option<IpAddr>) -> io::Result<Vec<SocketAddr>> {
    let found = lookup(host, port).await?;
    let fits: Vec<SocketAddr> =
        found.iter().copied().filter(|a| bind.is_none_or(|b| a.is_ipv4() == b.is_ipv4())).collect();
    match bind {
        _ if !fits.is_empty() => Ok(fits),
        Some(b) if !found.is_empty() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{host} has no {} address, and bind_address {b} is {}", family(b), family(b)),
        )),
        _ => Err(io::Error::new(io::ErrorKind::NotFound, format!("no address for {host}"))),
    }
}

async fn lookup(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    #[cfg(feature = "test-hooks")]
    if let Some(found) = hooks::of(host) {
        return Ok(found);
    }
    Ok(tokio::net::lookup_host((host, port)).await?.collect())
}

fn cannot_bind(bind: IpAddr, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("cannot bind to the local address {bind}: {e}"))
}

/// A TCP connection to `host:port`, trying the addresses of `host` in turn, and the address it reached. The caller bounds
/// the time.
pub async fn connect_tcp(host: &str, port: u16, bind: Option<IpAddr>) -> io::Result<(TcpStream, SocketAddr)> {
    let mut last = None;
    for target in resolve(host, port, bind).await? {
        let socket = if target.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
        if let Some(local) = bind {
            socket.bind(SocketAddr::new(local, 0)).map_err(|e| cannot_bind(local, e))?;
        }
        match socket.connect(target).await {
            Ok(stream) => return Ok((stream, target)),
            Err(e) => last = Some(e),
        }
    }
    Err(last.expect("resolve() gives at least one address"))
}

/// A UDP socket on `local_port` (0: any) from which `target` can be reached, not connected.
pub async fn bind_udp(target: SocketAddr, bind: Option<IpAddr>, local_port: u16) -> io::Result<UdpSocket> {
    let local = bind.unwrap_or_else(|| match target {
        SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    });
    UdpSocket::bind((local, local_port)).await.map_err(|e| match bind {
        Some(b) => cannot_bind(b, e),
        None => e,
    })
}

/// A UDP socket connected to the first address of `host:port` (nothing is sent), and that address.
pub async fn connect_udp(
    host: &str,
    port: u16,
    bind: Option<IpAddr>,
    local_port: u16,
) -> io::Result<(UdpSocket, SocketAddr)> {
    let target = resolve(host, port, bind).await?[0];
    let socket = bind_udp(target, bind, local_port).await?;
    socket.connect(target).await?;
    Ok((socket, target))
}

/// For tests (feature `test-hooks`): a name that resolves to what the test says, as if the DNS record had moved.
#[cfg(feature = "test-hooks")]
pub mod hooks {
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::{LazyLock, Mutex};

    use crate::sync::lock;

    static NAMES: LazyLock<Mutex<HashMap<String, Vec<SocketAddr>>>> = LazyLock::new(Default::default);

    /// From now on `host` resolves to `addresses`, whatever port is asked for (the port is theirs). Use a name of your
    /// own, under `.invalid`: the table is the process's.
    pub fn resolve_to(host: &str, addresses: &[SocketAddr]) {
        lock(&NAMES).insert(host.to_string(), addresses.to_vec());
    }

    pub(super) fn of(host: &str) -> Option<Vec<SocketAddr>> {
        lock(&NAMES).get(host).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn of(v: Json) -> Result<Option<IpAddr>, String> {
        bind_address(json!({"bind_address": v}).as_object().unwrap())
    }

    #[test]
    fn a_bind_address_is_a_literal_address_of_one_interface() {
        assert_eq!(bind_address(&Map::new()), Ok(None));
        assert_eq!(of(json!(null)), Ok(None));
        assert_eq!(of(json!("")), Ok(None));
        assert_eq!(of(json!(" 192.0.2.7 ")), Ok(Some("192.0.2.7".parse().unwrap())));
        assert_eq!(of(json!("2001:db8::7")), Ok(Some("2001:db8::7".parse().unwrap())));
        for bad in [json!("eth0"), json!("plant.example"), json!(7), json!("0.0.0.0"), json!("::"), json!("224.0.0.1")]
        {
            assert!(of(bad.clone()).unwrap_err().starts_with("params.bind_address:"), "{bad}");
        }
    }

    #[test]
    fn an_address_of_another_computer_or_another_family_is_a_problem() {
        let here = "127.0.0.1".parse().unwrap();
        assert_eq!(bind_problem(here, "192.0.2.1"), None);
        assert_eq!(bind_problem(here, "plc.example"), None);
        assert!(bind_problem(here, "2001:db8::1").unwrap().contains("same family"));
        let elsewhere = "192.0.2.77".parse().unwrap();
        assert!(bind_problem(elsewhere, "192.0.2.1").unwrap().contains("not an address of this computer"));
    }

    #[tokio::test]
    async fn a_host_of_another_family_than_the_bind_address_is_an_error() {
        let e = connect_tcp("127.0.0.1", 9, Some("::1".parse().unwrap())).await.unwrap_err();
        assert!(e.to_string().contains("has no IPv6 address"), "{e}");
    }
}
