//! The paths to a device (DEV-18, D-767): `host` and `port`, and after them the alternates in `hosts`. Pure.

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use super::drivers::driver_info;
use super::models::Device;

/// Alternates a device can have.
pub const MAX_HOSTS: usize = 8;

/// The parameter of `iec104` with the other connections of a redundancy group.
const STANDBYS: &str = "standby_connections";

/// One alternate address of a device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostPort {
    pub host: String,
    pub port: i64,
}

impl std::fmt::Display for HostPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

impl Device {
    /// Every path in the order they are tried: the device's own address first.
    pub fn paths(&self) -> Vec<HostPort> {
        let own = HostPort { host: self.host.clone(), port: self.port };
        std::iter::once(own).chain(self.hosts.iter().cloned()).collect()
    }
}

/// What is wrong with the alternates of a device with this driver and address.
fn fault(driver: &str, params: &Json, host: &str, port: i64, hosts: &[HostPort]) -> Option<String> {
    if hosts.is_empty() {
        return None;
    }
    let transport = params["transport"].as_str();
    if !driver_info(driver).is_some_and(|d| d.needs_port(transport)) {
        let over = if transport == Some("serial") { " over a serial line" } else { "" };
        return Some(format!("hosts: {driver}{over} does not connect to host:port, so it cannot have another one"));
    }
    // the standbys are connections of the station at `host`: with another address in its place they would lead to two stations
    if params[STANDBYS].as_array().is_some_and(|s| !s.is_empty()) {
        return Some(format!(
            "hosts: not together with params.{STANDBYS}, which are more connections to the one station at host:port"
        ));
    }
    if hosts.len() > MAX_HOSTS {
        return Some(format!("hosts: at most {MAX_HOSTS} alternates (got {})", hosts.len()));
    }
    let mut seen = vec![(host.trim().to_lowercase(), port)];
    for (i, h) in hosts.iter().enumerate() {
        if h.host.trim().is_empty() || h.host.contains(char::is_whitespace) {
            return Some(format!("hosts[{i}]: host must be a name or an address"));
        }
        if !(1..=65_535).contains(&h.port) {
            return Some(format!("hosts[{i}]: the port must be from 1 to 65535 (got {})", h.port));
        }
        let path = (h.host.to_lowercase(), h.port);
        if seen.contains(&path) {
            return Some(format!("hosts[{i}]: {h} is there already"));
        }
        seen.push(path);
    }
    None
}

pub(super) fn check_device(dev: &Device) -> Result<(), String> {
    if dev.hosts.is_empty() {
        return Ok(());
    }
    let params = Json::Object(dev.params.clone());
    fault(&dev.driver, &params, &dev.host, dev.port, &dev.hosts).map_or(Ok(()), |why| Err(format!("{}: {why}", dev.id)))
}

/// The fault in the alternates that an edit makes. A value of the wrong JSON type is left to the model.
pub(super) fn edit_fault(new: &Json, old: Option<&Json>) -> Option<String> {
    let same = |key: &str| old.is_some_and(|o| o.get(key) == new.get(key));
    let same_param = |key: &str| old.is_some_and(|o| o["params"][key] == new["params"][key]);
    if ["transport", STANDBYS].into_iter().all(same_param) && ["hosts", "driver", "host", "port"].into_iter().all(same)
    {
        return None;
    }
    let hosts: Vec<HostPort> = Vec::deserialize(new.get("hosts")?).ok()?;
    fault(new["driver"].as_str()?, &new["params"], new["host"].as_str()?, new["port"].as_i64()?, &hosts)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn at(host: &str, port: i64) -> HostPort {
        HostPort { host: host.into(), port }
    }

    #[test]
    fn alternates_have_to_be_other_addresses_that_the_driver_can_connect_to() {
        let mut d = Device::new("S/D", "S", "D", "modbus_tcp", "plc-a", 502, vec![]);
        let mut faults = |driver: &str, hosts: Vec<HostPort>| {
            (d.driver, d.hosts) = (driver.into(), hosts);
            check_device(&d).err().unwrap_or_default()
        };
        assert_eq!(faults("opcua_client", vec![]), "", "a device without alternates is as it was");
        assert_eq!(faults("modbus_tcp", vec![at("plc-b", 502), at("plc-a", 503)]), "");
        assert_eq!(faults("modbus_tcp", vec![at("PLC-A", 502)]), "S/D: hosts[0]: PLC-A:502 is there already");
        assert!(faults("modbus_tcp", vec![at("plc-b", 502), at("plc-b", 502)]).contains("hosts[1]: plc-b:502 is there"));
        assert!(faults("modbus_tcp", vec![at("plc-b", 0)]).contains("from 1 to 65535"));
        assert!(faults("modbus_tcp", vec![at(" ", 502)]).contains("hosts[0]: host must be"));
        assert!(faults("modbus_tcp", (0..9).map(|i| at(&format!("p{i}"), 502)).collect()).contains("at most 8"));
        for driver in ["modbus_rtu", "opcua_client", "simulator"] {
            assert!(faults(driver, vec![at("plc-b", 502)]).contains("does not connect to host:port"), "{driver}");
        }
    }

    #[test]
    fn a_driver_with_a_choice_has_alternates_over_the_network_only() {
        let mut old = json!({"driver": "dnp3", "host": "a", "port": 20000, "hosts": [{"host": "b", "port": 20000}]});
        for (transport, why) in
            [("tcp", None), ("udp", None), ("serial", Some("dnp3 over a serial line does not connect"))]
        {
            let mut new = old.clone();
            new["params"] = json!({"transport": transport});
            let said = edit_fault(&new, Some(&old)).unwrap_or_default();
            assert_eq!(said.is_empty(), why.is_none(), "{transport}: {said}");
            assert!(said.contains(why.unwrap_or_default()), "{said}");
            let mut d = Device::new("S/D", "S", "D", "dnp3", "a", 20_000, vec![]);
            d.hosts = vec![at("b", 20_000)];
            d.params = new["params"].as_object().unwrap().clone();
            assert_eq!(check_device(&d).is_err(), why.is_some(), "{transport}");
            old["params"] = json!({"transport": "tcp"});
        }
    }

    /// Whichever of the two comes second is refused, in a file and in an edit.
    #[test]
    fn a_redundancy_group_and_alternates_do_not_both_claim_the_second_address() {
        let with = |hosts: Json, standbys: Json| json!({"driver": "iec104", "host": "a", "port": 2404, "hosts": hosts, "params": {"standby_connections": standbys}});
        let (none, b) = (json!([]), json!([{"host": "b", "port": 2404}]));
        let both = with(b.clone(), json!(["c"]));
        for before in [with(none.clone(), json!(["c"])), with(b.clone(), none.clone())] {
            assert_eq!(edit_fault(&before, None), None);
            assert!(edit_fault(&both, Some(&before)).unwrap().contains("not together with params.standby_connections"));
        }
        let mut d = Device::new("S/D", "S", "D", "iec104", "a", 2404, vec![]);
        d.hosts = vec![at("b", 2404)];
        assert_eq!(check_device(&d), Ok(()));
        d.params = both["params"].as_object().unwrap().clone();
        assert!(check_device(&d).unwrap_err().contains("not together"));
    }

    #[test]
    fn an_edit_that_leaves_the_addresses_alone_is_not_judged() {
        let old = json!({"driver": "modbus_tcp", "host": "a", "port": 502, "hosts": [{"host": "a", "port": 502}]});
        let mut new = old.clone();
        new["scan_ms"] = json!(500);
        assert_eq!(edit_fault(&new, Some(&old)), None);
        new["port"] = json!(503);
        assert_eq!(edit_fault(&new, Some(&old)), None, "now it is another address");
        assert!(edit_fault(&old, None).unwrap().contains("is there already"));
    }
}
