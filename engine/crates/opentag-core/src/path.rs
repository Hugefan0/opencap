//! Which of a device's paths (`Device::hosts`, DEV-18, D-767) its worker uses, and what has to be known again after a change
//! of it. Pure: the worker makes the connections, one at a time.

use std::sync::Arc;

use crate::config::{Device, HostPort};

/// The path in use of a device with alternates, for its status.
#[derive(Debug, Clone, PartialEq)]
pub struct PathStatus {
    /// `host:port`.
    pub active: String,
    /// Changes of the path since the worker began.
    pub switches: u64,
}

/// A device without alternates has one path and never changes it.
pub(crate) struct Paths {
    all: Vec<HostPort>,
    active: usize,
    switches: u64,
    /// A connect over the active path has succeeded since it became the active one.
    pub(crate) worked: bool,
    /// Paths that have had no attempt since the device was last read: each gets one without the pause after a failure, or a
    /// device with an alternate would be left alone while the alternate works.
    untried: usize,
    /// The active path is one of those.
    pub(crate) fresh: bool,
    /// The path of the last connection, whose values are in the tag store.
    read_over: usize,
    /// The device's answer to an identity request on this connection was the pinned identity.
    #[cfg(feature = "writes")]
    identified: bool,
}

impl Paths {
    pub fn new(device: &Device) -> Self {
        Self {
            all: device.paths(),
            untried: device.hosts.len(),
            fresh: false,
            active: 0,
            switches: 0,
            worked: false,
            read_over: 0,
            #[cfg(feature = "writes")]
            identified: false,
        }
    }

    pub fn has_alternates(&self) -> bool {
        self.all.len() > 1
    }

    pub fn active(&self) -> &HostPort {
        &self.all[self.active]
    }

    /// The device as its driver has to see it: with the address of the active path.
    pub fn device(&self, device: &Arc<Device>) -> Arc<Device> {
        if self.active == 0 {
            return device.clone();
        }
        let mut other = Device::clone(device);
        (other.host, other.port) = (self.active().host.clone(), self.active().port);
        Arc::new(other)
    }

    /// The next path, after the last one the first again: `(from, to)`.
    pub fn next(&mut self) -> Option<(String, String)> {
        if !self.has_alternates() {
            return None;
        }
        let from = self.active().to_string();
        self.active = (self.active + 1) % self.all.len();
        self.switches += 1;
        self.worked = false;
        self.connecting();
        self.fresh = self.untried > 0;
        self.untried = self.untried.saturating_sub(1);
        Some((from, self.active().to_string()))
    }

    /// A connect begins: who answers then is not known.
    pub fn connecting(&mut self) {
        self.fresh = false;
        #[cfg(feature = "writes")]
        {
            self.identified = false;
        }
    }

    /// A connect succeeded. `true`: over another path than the last one, so what was read until now is of the other one.
    pub fn connected(&mut self) -> bool {
        self.worked = true;
        std::mem::replace(&mut self.read_over, self.active) != self.active
    }

    /// The device was read.
    pub fn read(&mut self) {
        self.untried = self.all.len() - 1;
    }

    #[cfg(feature = "writes")]
    pub fn switches(&self) -> u64 {
        self.switches
    }

    pub fn status(&self) -> Option<PathStatus> {
        self.has_alternates().then(|| PathStatus { active: self.active().to_string(), switches: self.switches })
    }
}

#[cfg(feature = "writes")]
mod identity {
    use serde_json::{Map, Value as Json};

    use super::Paths;
    use crate::config::grants::pin_fault;
    use crate::config::Device;

    impl Paths {
        /// The device answered an identity request on this connection.
        pub fn answered(&mut self, device: &Device, seen: &Map<String, Json>) {
            let pin = device.writes.as_ref().and_then(|w| w.identity.as_ref());
            self.identified = matches!(pin, Some(Json::Object(pin)) if pin_fault(pin, seen).is_none());
        }

        /// Why no write may go out over the path in use. Two paths can lead to two PLCs, so the pinned identity has to have been
        /// read on this very connection; a device without one is written over its own address only.
        pub fn write_fault(&self, device: &Device) -> Option<String> {
            if !self.has_alternates() || self.identified {
                return None;
            }
            match device.writes.as_ref().and_then(|w| w.identity.as_ref()) {
                Some(Json::Object(_)) => Some(format!(
                    "the device was connected again (now over {}), and its identity has not been checked since",
                    self.active()
                )),
                _ if self.active == 0 => None,
                _ => Some(format!(
                    "the device is reached over {}, and without a pinned identity nothing says that it is the same one",
                    self.active()
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(hosts: &[&str]) -> Paths {
        let mut d = Device::new("S/D", "S", "D", "modbus_tcp", "a", 502, vec![]);
        d.hosts = hosts.iter().map(|h| HostPort { host: h.to_string(), port: 502 }).collect();
        Paths::new(&d)
    }

    #[test]
    fn the_paths_are_taken_in_turn_and_after_the_last_the_first() {
        let mut p = paths(&["b", "c"]);
        let to: Vec<String> = (0..4).map(|_| p.next().unwrap().1).collect();
        assert_eq!(to, ["b:502", "c:502", "a:502", "b:502"]);
        assert_eq!(p.status(), Some(PathStatus { active: "b:502".into(), switches: 4 }));
    }

    #[test]
    fn every_other_path_gets_one_attempt_without_a_pause_until_the_device_is_read_again() {
        let mut p = paths(&["b", "c"]);
        let mut fresh = || {
            p.next();
            std::mem::replace(&mut p.fresh, false)
        };
        assert_eq!([fresh(), fresh(), fresh(), fresh()], [true, true, false, false]);
        p.read();
        p.next();
        assert!(p.fresh);
        p.connecting();
        assert!(!p.fresh);
    }

    #[test]
    fn a_device_with_one_address_has_no_next_and_no_status() {
        let mut p = paths(&[]);
        assert_eq!((p.next(), p.status(), p.switches), (None, None, 0));
        assert!(!p.connected());
    }

    #[test]
    fn values_are_of_another_path_only_after_a_connect_over_another_one() {
        let mut p = paths(&["b"]);
        assert!(!p.connected());
        p.next();
        p.next();
        assert!(!p.connected(), "back at the first without having been anywhere else");
        p.next();
        assert!(p.connected());
        assert!(!p.connected());
    }
}
