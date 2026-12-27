//! What somebody may do: a [`Role`] is a name for some [`Permission`]s. Three roles are built in and always the same; the others are
//! made by whoever manages the accounts, and are kept with them in `users.json` (RFC 0005 section 12).
//!
//! A role is a value with its permissions in it, not a name that is looked up somewhere: an account whose role may do something else
//! than before is another account, and what was open for it ends as after any other change.
//!
//! A role holds for the whole node, but for the one that [`Role::at`] makes: it holds at some [`Stations`].

use std::fmt;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::stations::{Stations, STATIONS};

/// One thing that somebody may do or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Permission {
    /// Everything the node shows but the accounts, the roles and the settings: values, alarms, history, the project, the audit log.
    /// Every role has it.
    Read,
    /// Acknowledge alarms.
    AcknowledgeAlarms,
    /// Ask for a value to be written to a PLC, where the grant of the tag lists the role, and confirm it.
    WritePlc,
    /// Approve a write that somebody else asked for, where it takes two people.
    ApproveWrites,
    /// Open and close maintenance windows, and cancel the waiting writes of others.
    Maintain,
    /// Channels, devices, tags, alarms, derived tags, streams and log groups, and the import of a project.
    EditProject,
    /// Say which tags of which devices may be written, by whom and in which limits.
    GrantWrites,
    /// Ask the network of the plant: test and browse a device, read it once, check it in the field, search for devices.
    ProbeDevices,
    /// Keep the node running: reload, outboxes, pausing a stream, totals, handing over to the other node of a pair.
    OperateNode,
    /// The settings of the node: its API, MQTT, connections, certificates and servers.
    NodeSettings,
    /// Accounts and roles, as far as they have no permission that whoever changes them lacks.
    ManageUsers,
    /// Turn PLC writes on for the node, with the password once more.
    SwitchWrites,
}

use Permission::*;

impl Permission {
    pub const ALL: [Self; 12] = [
        Read,
        AcknowledgeAlarms,
        WritePlc,
        ApproveWrites,
        Maintain,
        EditProject,
        GrantWrites,
        ProbeDevices,
        OperateNode,
        NodeSettings,
        ManageUsers,
        SwitchWrites,
    ];

    /// As the API, `users.json` and the command line write it.
    pub fn as_str(self) -> &'static str {
        match self {
            Read => "read",
            AcknowledgeAlarms => "alarms.ack",
            WritePlc => "plc.write",
            ApproveWrites => "plc.approve",
            Maintain => "plc.maintain",
            EditProject => "project.edit",
            GrantWrites => "writes.grant",
            ProbeDevices => "devices.probe",
            OperateNode => "node.operate",
            NodeSettings => "node.settings",
            ManageUsers => "users.manage",
            SwitchWrites => "writes.switch",
        }
    }

    /// What it lets somebody do, for the command line. The web UI has texts of its own.
    pub fn about(self) -> &'static str {
        match self {
            Read => "see values, alarms, history, the project and the audit log; every role has it",
            AcknowledgeAlarms => "acknowledge alarms",
            WritePlc => {
                "ask for a value to be written to a PLC, where the grant of the tag lists the role, and confirm it"
            }
            ApproveWrites => "approve such a request of somebody else, where the grant of the tag lists the role",
            Maintain => "open and close maintenance windows, and cancel the waiting writes of others",
            EditProject => {
                "change channels, devices, tags, alarms, streams, derived tags and log groups, and import a project"
            }
            GrantWrites => "say which tags of which devices may be written, by whom and in which limits",
            ProbeDevices => "test and browse devices, read them once, check them in the field and search for them",
            OperateNode => {
                "reload, pause and purge outboxes and streams, reset totals, hand over to the other node of a pair"
            }
            NodeSettings => "change the settings of the node, its connections, certificates and servers",
            ManageUsers => "make, change and delete accounts and roles that may do no more than oneself",
            SwitchWrites => "turn PLC writes on for the node",
        }
    }

    pub fn of(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == name)
    }
}

/// Some of the [`Permission`]s.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct Permissions(u16);

impl Permissions {
    pub const NONE: Self = Self(0);
    pub const ALL: Self = Self::of(&Permission::ALL);

    pub const fn of(list: &[Permission]) -> Self {
        let (mut bits, mut i) = (0, 0);
        while i < list.len() {
            bits |= 1 << list[i] as u8;
            i += 1;
        }
        Self(bits)
    }

    /// The set of these names, or the first one that is no permission.
    pub fn named<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<Self, String> {
        let known = |name: &'a str| Permission::of(name).ok_or_else(|| name.to_string());
        names.into_iter().map(known).collect::<Result<Vec<_>, _>>().map(|list| Self::of(&list))
    }

    pub const fn of_both(one: Self, other: Self) -> Self {
        Self(one.0 | other.0)
    }

    pub const fn has(self, one: Permission) -> bool {
        self.0 & (1 << one as u8) != 0
    }

    pub const fn with(self, one: Permission) -> Self {
        Self(self.0 | (1 << one as u8))
    }

    pub const fn has_all(self, others: Self) -> bool {
        self.0 & others.0 == others.0
    }

    pub const fn has_any(self, others: Self) -> bool {
        self.0 & others.0 != 0
    }

    /// What of this `others` does not have.
    pub const fn without(self, others: Self) -> Self {
        Self(self.0 & !others.0)
    }

    pub fn list(self) -> impl Iterator<Item = Permission> {
        Permission::ALL.into_iter().filter(move |one| self.has(*one))
    }

    pub fn names(self) -> Vec<&'static str> {
        self.list().map(Permission::as_str).collect()
    }
}

impl fmt::Debug for Permissions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.names()).finish()
    }
}

/// The longest name of a role.
const LONGEST: usize = 32;

/// A role: its name, what it may do, and where. Two are the same when all of it is.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Role {
    /// Filled up with zeros.
    name: [u8; LONGEST],
    /// For the whole node.
    may: Permissions,
    /// Where it may do more than that.
    stations: Option<&'static Stations>,
}

const fn built_in(text: &str, may: &[Permission]) -> Role {
    let (text, mut name, mut i) = (text.as_bytes(), [0; LONGEST], 0);
    while i < text.len() {
        name[i] = text[i];
        i += 1;
    }
    Role { name, may: Permissions::of(may), stations: None }
}

// written as the variants of the enumeration that this once was
#[allow(non_upper_case_globals)]
impl Role {
    /// Reads everything but the accounts.
    pub const Viewer: Self = built_in("viewer", &[Read]);
    /// Acknowledges alarms too, and may ask for the write of a value to a tag whose grant lists the role (RFC 0002).
    pub const Operator: Self = built_in("operator", &[Read, AcknowledgeAlarms, WritePlc, ApproveWrites]);
    /// Everything.
    pub const Admin: Self = built_in("admin", &Permission::ALL);
    const OPERATOR: &'static str = "operator";
    pub const BUILT_IN: [Self; 3] = [Self::Viewer, Self::Operator, Self::Admin];

    /// A role that somebody makes. Whatever it may do, it reads.
    pub fn new(name: &str, may: Permissions) -> Result<Self, String> {
        check_name(name)?;
        if Self::built_in(name).is_some() {
            return Err(format!("{name} is a role that is built in"));
        }
        if name == STATIONS {
            return Err(format!("{name} is the role of everybody whose access is given by station"));
        }
        Ok(Self { may: may.with(Read), ..built_in(name, &[]) })
    }

    /// Access to these stations, and to nothing else of the node.
    pub fn at(stations: Stations) -> Self {
        let may = stations.everywhere();
        Self { may, stations: Some(stations.shared()), ..built_in(STATIONS, &[]) }
    }

    /// Where it holds, when that is not the whole node.
    pub const fn stations(&self) -> Option<&'static Stations> {
        self.stations
    }

    /// The only stations it sees; `None` when it sees the whole node. What answers with something of the plant asks for it.
    pub fn sees_only(&self) -> Option<&'static Stations> {
        self.stations.filter(|_| !self.has(Read))
    }

    /// The stations where it may do `one`, as stations that can be read; `None` when it may do it everywhere.
    pub fn only_where(&self, one: Permission) -> Option<&'static Stations> {
        self.stations.filter(|_| !self.has(one)).map(|stations| stations.with(one).shared())
    }

    pub fn built_in(name: &str) -> Option<Self> {
        Self::BUILT_IN.into_iter().find(|role| role.as_str() == name)
    }

    pub fn is_built_in(&self) -> bool {
        Self::BUILT_IN.contains(self)
    }

    pub fn as_str(&self) -> &str {
        let end = self.name.iter().position(|b| *b == 0).unwrap_or(LONGEST);
        std::str::from_utf8(&self.name[..end]).expect("the name was checked")
    }

    /// What it may do for the whole node.
    pub const fn may(&self) -> Permissions {
        self.may
    }

    /// What it may do at this station.
    pub fn may_at(&self, station: &str) -> Permissions {
        self.stations.map_or(self.may, |stations| stations.at(station))
    }

    pub fn has_at(&self, one: Permission, station: &str) -> bool {
        self.may_at(station).has(one)
    }

    /// What it may do at one station at least.
    pub fn somewhere(&self) -> Permissions {
        self.stations.map_or(self.may, Stations::somewhere)
    }

    /// What somebody has to be able to do themselves to give this role: all that it allows anywhere. Who edits a station also puts it
    /// into force, which takes a reload.
    pub fn takes_to_give(&self) -> Permissions {
        let all = self.somewhere();
        if self.stations.is_some() && all.has(EditProject) {
            all.with(OperateNode)
        } else {
            all
        }
    }

    /// The name by which the grant of a tag knows it: whoever may write at a station writes there as an operator.
    pub fn in_grants(&self) -> &str {
        if self.stations.is_some() {
            Self::OPERATOR
        } else {
            self.as_str()
        }
    }

    pub const fn has(&self, one: Permission) -> bool {
        self.may.has(one)
    }

    /// It can do all that an admin can.
    pub const fn is_admin(&self) -> bool {
        self.may.has_all(Self::Admin.may)
    }
}

/// May a role have this name? The grants of the tags name roles, so a name is easy to write and has one way to write it.
pub fn check_name(name: &str) -> Result<(), String> {
    let is_right = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_';
    if name.is_empty() || name.len() > LONGEST || !name.starts_with(|c: char| c.is_ascii_lowercase()) {
        return Err(format!("the name of a role begins with a small letter and has at most {LONGEST} characters"));
    }
    if !name.chars().all(is_right) {
        return Err("the name of a role has only small letters a to z, digits, - and _".into());
    }
    Ok(())
}

impl Default for Role {
    fn default() -> Self {
        Self::Viewer
    }
}

impl fmt::Debug for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{:?}", self.as_str(), self.may)?;
        self.stations.map_or(Ok(()), |stations| write!(f, " at {}", stations.to_json()))
    }
}

impl Serialize for Role {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        to.serialize_str(self.as_str())
    }
}

/// Only one that is built in: what the others may do is not in the text.
impl<'de> Deserialize<'de> for Role {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let name = String::deserialize(from)?;
        Self::built_in(&name).ok_or_else(|| D::Error::unknown_variant(&name, &["viewer", "operator", "admin"]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_in_roles_hold_one_another_and_an_admin_may_do_everything() {
        let [viewer, operator, admin] = Role::BUILT_IN.map(|role| role.may());
        assert!(admin.has_all(operator) && operator.has_all(viewer) && !viewer.has_all(operator));
        assert_eq!(admin, Permissions::ALL);
        assert!(!operator.has(EditProject) && !operator.has(Maintain) && !operator.has(SwitchWrites));
    }

    #[test]
    fn a_role_is_its_name_and_its_permissions() {
        let may = |names: &[&str]| Permissions::named(names.iter().copied()).unwrap();
        let lead = Role::new("shift-lead", may(&["plc.write"])).unwrap();
        assert_eq!((lead.as_str(), lead.may().names()), ("shift-lead", vec!["read", "plc.write"]));
        assert_ne!(lead, Role::new("shift-lead", may(&["plc.write", "alarms.ack"])).unwrap());
        assert_eq!(Permissions::named(["read", "root"]), Err("root".into()));
        for bad in ["", "admin", "Lead", "1st", "a b", "-x", "ä", &"x".repeat(33)] {
            assert!(Role::new(bad, may(&[])).is_err(), "{bad:?}");
        }
        assert_eq!(Role::new(&"x".repeat(32), may(&[])).unwrap().as_str(), "x".repeat(32));
        assert!(Role::new("boss", Permissions::ALL).unwrap().is_admin() && !lead.is_admin());
    }

    #[test]
    fn every_permission_has_a_name_of_its_own() {
        for one in Permission::ALL {
            assert_eq!(Permission::of(one.as_str()), Some(one));
        }
        assert_eq!(Permissions::ALL.list().count(), 12);
    }
}
