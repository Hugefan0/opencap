//! Access to some stations only: which of them somebody reads, writes and edits (RFC 0005 section 13).
//!
//! A station is a channel of the project with its devices and tags; [`EVERYWHERE`] stands for all of them, also those that are made
//! later. Who has access this way has the role [`STATIONS`], which no one can make or give by its name.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use serde_json::{json, Map, Value as Json};

use super::roles::{Permission, Permissions};
use crate::sync::lock;

/// The name of the role of everybody whose access is given by station.
pub const STATIONS: &str = "stations";
/// In the place of a station: all of them.
pub const EVERYWHERE: &str = "*";
/// The longest name of a station.
const LONGEST: usize = 256;

/// What somebody may do at a station. Who may write or edit there reads there too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Right {
    /// See its devices, tags, values, alarms and history.
    Read,
    /// Write to its PLCs, where a tag has a grant for operators, and acknowledge its alarms.
    Write,
    /// Change its devices and tags, and ask its devices.
    Edit,
}

impl Right {
    pub const ALL: [Self; 3] = [Self::Read, Self::Write, Self::Edit];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Edit => "edit",
        }
    }

    pub fn of(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|right| right.as_str() == name)
    }

    /// Nothing here is about the node itself, its settings, its accounts or the grants of the tags.
    pub const fn permissions(self) -> Permissions {
        use Permission::{AcknowledgeAlarms, ApproveWrites, EditProject, ProbeDevices, Read, WritePlc};
        match self {
            Self::Read => Permissions::of(&[Read]),
            Self::Write => Permissions::of(&[Read, AcknowledgeAlarms, WritePlc, ApproveWrites]),
            Self::Edit => Permissions::of(&[Read, EditProject, ProbeDevices]),
        }
    }
}

fn permissions(rights: &BTreeSet<Right>) -> Permissions {
    rights.iter().fold(Permissions::NONE, |all, right| Permissions::of_both(all, right.permissions()))
}

/// The stations somebody has access to, each with what they may do there.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Stations(BTreeMap<String, BTreeSet<Right>>);

impl Stations {
    /// Each station with its rights; one that comes twice has all of them.
    pub fn new(given: impl IntoIterator<Item = (String, Right)>) -> Result<Self, String> {
        let mut stations: BTreeMap<String, BTreeSet<Right>> = BTreeMap::new();
        for (name, right) in given {
            if name.is_empty() || name.len() > LONGEST || name.contains('/') || name.chars().any(char::is_control) {
                return Err(format!(
                    "{name:?} is no name of a station: it is the name of a channel, or * for all of them"
                ));
            }
            stations.entry(name).or_default().extend([Right::Read, right]);
        }
        if stations.is_empty() {
            return Err("there has to be access to at least one station".into());
        }
        Ok(Self(stations))
    }

    /// `{"<station>": ["read", "write", "edit"]}`, as `users.json` and the API have it.
    pub fn from_json(document: &Json) -> Result<Self, String> {
        let stations = document.as_object().ok_or("the stations are an object, each with a list of rights")?;
        let mut given = Vec::new();
        for (name, rights) in stations {
            let rights = rights.as_array().filter(|rights| !rights.is_empty());
            for right in rights.ok_or_else(|| format!("the station {name:?} needs a list of rights"))? {
                let known = right.as_str().and_then(Right::of);
                given.push((name.clone(), known.ok_or("the rights are read, write and edit")?));
            }
        }
        Self::new(given)
    }

    pub fn to_json(&self) -> Json {
        let names = |rights: &BTreeSet<Right>| rights.iter().map(|right| right.as_str()).collect::<Vec<_>>();
        Json::Object(self.0.iter().map(|(name, rights)| (name.clone(), json!(names(rights)))).collect::<Map<_, _>>())
    }

    /// `{"<station>": ["<permission>", ...]}`.
    pub fn permissions_json(&self) -> Json {
        let of = |rights| json!(permissions(rights).names());
        Json::Object(self.0.iter().map(|(name, rights)| (name.clone(), of(rights))).collect::<Map<_, _>>())
    }

    /// What holds at every station, and so for the node.
    pub fn everywhere(&self) -> Permissions {
        self.0.get(EVERYWHERE).map_or(Permissions::NONE, permissions)
    }

    /// What holds at one of them at least.
    pub fn somewhere(&self) -> Permissions {
        self.0.values().fold(Permissions::NONE, |all, rights| Permissions::of_both(all, permissions(rights)))
    }

    pub fn at(&self, station: &str) -> Permissions {
        let here = self.0.get(station).map_or(Permissions::NONE, permissions);
        Permissions::of_both(here, self.everywhere())
    }

    /// Those of them where `one` is allowed, to be read.
    pub(super) fn with(&self, one: Permission) -> Self {
        let here = self.0.iter().filter(|(_, rights)| permissions(rights).has(one));
        Self(here.map(|(name, _)| (name.clone(), BTreeSet::from([Right::Read]))).collect())
    }

    /// May they see this device or tag, by its path?
    pub fn show(&self, path: &str) -> bool {
        self.at(station_of(path)).has(Permission::Read)
    }

    /// Is this station named, with whatever rights?
    pub fn has(&self, name: &str) -> bool {
        name != EVERYWHERE && self.0.contains_key(name)
    }

    /// The same rights at `new` in the place of `old`; `None` when `old` is not named.
    pub fn renamed(&self, old: &str, new: &str) -> Option<Self> {
        if !self.has(old) {
            return None;
        }
        let mut stations = self.0.clone();
        let rights = stations.remove(old)?;
        stations.entry(new.into()).or_default().extend(rights);
        Some(Self(stations))
    }

    /// The names, without [`EVERYWHERE`].
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str).filter(|name| *name != EVERYWHERE)
    }

    /// The one copy of these stations. A role is a small value that is copied everywhere, so it refers to them; there are as many
    /// copies as different sets that somebody has given since the start, and none is thrown away.
    pub(super) fn shared(self) -> &'static Self {
        static ALL: Mutex<BTreeSet<&'static Stations>> = Mutex::new(BTreeSet::new());
        let mut all = lock(&ALL);
        if let Some(known) = all.get(&self) {
            return known;
        }
        let new: &'static Self = Box::leak(Box::new(self));
        all.insert(new);
        new
    }
}

/// The station of a device `<channel>/<device>` or of a tag `<channel>/<device>/<tag>`.
pub fn station_of(path: &str) -> &str {
    path.split('/').next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Role;

    #[test]
    fn each_station_has_its_own_rights() {
        let given = json!({"North": ["read"], "South": ["write"], "Tower 3": ["edit", "read"]});
        let stations = Stations::from_json(&given).unwrap();
        // whoever writes or edits reads
        assert_eq!(
            stations.to_json(),
            json!({"North": ["read"], "South": ["read", "write"], "Tower 3": ["read", "edit"]})
        );
        assert_eq!(Stations::from_json(&stations.to_json()).unwrap(), stations);
        let role = Role::at(stations);
        assert_eq!((role.as_str(), role.may()), (STATIONS, Permissions::NONE));
        assert!(!role.is_admin() && !role.has(Permission::Read), "it does nothing for the whole node");
        for (station, may) in [
            ("North", vec!["read"]),
            ("South", vec!["read", "alarms.ack", "plc.write", "plc.approve"]),
            ("Tower 3", vec!["read", "project.edit", "devices.probe"]),
            ("north", vec![]),
            ("*", vec![]),
            ("", vec![]),
        ] {
            assert_eq!(role.may_at(station).names(), may, "{station}");
        }
    }

    #[test]
    fn all_stations_are_the_whole_node() {
        let stations = Stations::from_json(&json!({"*": ["read"], "South": ["write"]})).unwrap();
        let role = Role::at(stations);
        assert_eq!(role.may(), Role::Viewer.may());
        assert_eq!(role.may_at("anywhere").names(), ["read"]);
        assert!(role.has_at(Permission::WritePlc, "South") && !role.has_at(Permission::WritePlc, "North"));
        assert_eq!(role.somewhere(), Role::Operator.may());
    }

    #[test]
    fn a_role_with_other_stations_is_another_role() {
        let of = |document: Json| Role::at(Stations::from_json(&document).unwrap());
        assert_eq!(of(json!({"North": ["read"]})), of(json!({"North": ["read"]})));
        assert_ne!(of(json!({"North": ["read"]})), of(json!({"South": ["read"]})));
        assert_ne!(of(json!({"North": ["read"]})), of(json!({"North": ["write"]})));
        // another role goes on as before
        assert_eq!(Role::Operator.may_at("North"), Role::Operator.may());
        assert!(Role::Operator.stations().is_none());
    }

    #[test]
    fn what_is_no_access_is_refused() {
        for bad in [
            json!({}),
            json!([]),
            json!({"North": []}),
            json!({"North": "read"}),
            json!({"North": ["root"]}),
            json!({"North/PLC": ["read"]}),
            json!({"": ["read"]}),
            json!({"a\nb": ["read"]}),
        ] {
            assert!(Stations::from_json(&bad).is_err(), "{bad}");
        }
        assert!(Role::new(STATIONS, Permissions::NONE).is_err(), "nobody makes a role of that name");
        assert_eq!((station_of("North/PLC/a/b"), station_of("North")), ("North", "North"));
    }
}
