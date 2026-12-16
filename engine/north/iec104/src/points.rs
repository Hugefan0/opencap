//! The point map: which tag sits at which common address and information object address, as which type.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use opencap_core::config::iec104_server::{Iec104MapEntry, Iec104Type};
use opencap_core::config::Device;

/// One mapped tag, resolved against the project: `device` is the tag store's device id.
#[derive(Debug, Clone, PartialEq)]
pub struct Point {
    pub ca: u16,
    pub ioa: u32,
    pub kind: Iec104Type,
    pub device: String,
    pub tag: String,
    /// Interrogation group 1 to 16 (counter group 1 to 4 for a counter).
    pub group: Option<u8>,
    pub deadband: f64,
}

/// Where the tag `<channel>.<device>.<tag>` is: the device whose `<channel>.<name>.` is a prefix of it, and a tag that
/// device has. The longest device name wins (a channel may hold `A` and `A.B`).
pub fn resolve_tag<'d>(devices: &'d [Device], path: &str) -> Option<(&'d Device, String)> {
    let mut best: Option<(&Device, String)> = None;
    for d in devices {
        let base = format!("{}.{}.", d.channel, d.name);
        if let Some(rest) = path.strip_prefix(&base) {
            if d.tags.iter().any(|t| t.name == rest) && best.as_ref().is_none_or(|(b, _)| b.name.len() < d.name.len()) {
                best = Some((d, rest.to_string()));
            }
        }
    }
    best
}

/// The points of the map in the order of their common address and object address (the order of an interrogation).
#[derive(Debug, Clone, Default)]
pub struct Points {
    points: Vec<Point>,
    by_address: BTreeMap<(u16, u32), usize>,
    /// device -> tag -> the points that send it (a tag may be mapped more than once).
    by_tag: HashMap<String, HashMap<String, Vec<usize>>>,
    cas: BTreeSet<u16>,
}

impl Points {
    /// Entries whose tag the project has; the rest come back as the paths that were skipped, so that the caller can say
    /// which were.
    pub fn build(entries: &[Iec104MapEntry], default_ca: u16, devices: &[Device]) -> (Points, Vec<String>) {
        let mut resolved = Vec::new();
        let mut skipped = Vec::new();
        for e in entries {
            let Some((dev, tag)) = resolve_tag(devices, &e.tag) else {
                skipped.push(e.tag.clone());
                continue;
            };
            resolved.push(Point {
                ca: e.ca.map_or(default_ca, |c| c as u16),
                ioa: e.ioa as u32,
                kind: e.kind,
                device: dev.id.clone(),
                tag,
                group: e.group.map(|g| g as u8),
                deadband: e.deadband,
            });
        }
        resolved.sort_by_key(|p| (p.ca, p.ioa));
        let mut p = Points::default();
        for (i, point) in resolved.iter().enumerate() {
            p.by_address.insert((point.ca, point.ioa), i);
            p.by_tag.entry(point.device.clone()).or_default().entry(point.tag.clone()).or_default().push(i);
            p.cas.insert(point.ca);
        }
        p.points = resolved;
        (p, skipped)
    }

    pub fn len(&self) -> usize {
        self.points.len()
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    pub fn get(&self, i: usize) -> Option<&Point> {
        self.points.get(i)
    }

    pub fn iter(&self) -> impl Iterator<Item = (usize, &Point)> {
        self.points.iter().enumerate()
    }

    /// The common addresses that have a point.
    pub fn common_addresses(&self) -> &BTreeSet<u16> {
        &self.cas
    }

    pub fn find(&self, ca: u16, ioa: u32) -> Option<usize> {
        self.by_address.get(&(ca, ioa)).copied()
    }

    /// The points that send `device`'s `tag`.
    pub fn of_tag(&self, device: &str, tag: &str) -> &[usize] {
        self.by_tag.get(device).and_then(|t| t.get(tag)).map_or(&[], Vec::as_slice)
    }

    /// Indices (ascending, so in the order of an interrogation) of the points `keep` accepts.
    pub fn select(&self, keep: impl Fn(&Point) -> bool) -> Vec<usize> {
        self.points.iter().enumerate().filter(|(_, p)| keep(p)).map(|(i, _)| i).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opencap_core::config::{DType, Tag};

    fn devices() -> Vec<Device> {
        let tags = |names: &[&str]| names.iter().map(|n| Tag::new(n, "40001", DType::Float32)).collect();
        vec![
            Device::new("SITE/PLC", "SITE", "PLC", "modbus_tcp", "192.0.2.1", 502, tags(&["Level", "Run"])),
            Device::new("SITE/PLC.B", "SITE", "PLC.B", "modbus_tcp", "192.0.2.2", 502, tags(&["Level"])),
        ]
    }

    fn entry(tag: &str, ca: Option<i64>, ioa: i64, kind: Iec104Type) -> Iec104MapEntry {
        Iec104MapEntry { tag: tag.into(), ca, ioa, kind, group: None, deadband: 0.0 }
    }

    #[test]
    fn points_are_ordered_by_common_address_and_object() {
        let (p, skipped) = Points::build(
            &[
                entry("SITE.PLC.Level", Some(2), 5, Iec104Type::Float),
                entry("SITE.PLC.Run", None, 9, Iec104Type::SinglePoint),
                entry("SITE.PLC.Level", None, 3, Iec104Type::Scaled),
            ],
            1,
            &devices(),
        );
        assert!(skipped.is_empty());
        let order: Vec<(u16, u32)> = p.iter().map(|(_, p)| (p.ca, p.ioa)).collect();
        assert_eq!(order, [(1, 3), (1, 9), (2, 5)]);
        assert_eq!(p.common_addresses().iter().copied().collect::<Vec<_>>(), [1, 2]);
        assert_eq!(p.find(1, 9), Some(1));
        assert_eq!(p.find(1, 5), None);
        // one tag, two points
        assert_eq!(p.of_tag("SITE/PLC", "Level"), [0, 2]);
        assert_eq!(p.of_tag("SITE/PLC", "Nope"), [] as [usize; 0]);
        assert_eq!(p.select(|p| p.kind == Iec104Type::Float), [2]);
    }

    #[test]
    fn a_tag_that_is_gone_is_skipped_not_fatal() {
        let (p, skipped) = Points::build(
            &[entry("SITE.PLC.Gone", None, 1, Iec104Type::Float), entry("SITE.PLC.Level", None, 2, Iec104Type::Float)],
            1,
            &devices(),
        );
        assert_eq!(skipped, ["SITE.PLC.Gone"]);
        assert_eq!(p.len(), 1);
    }

    #[test]
    fn the_longest_device_name_wins() {
        let d = devices();
        let (dev, tag) = resolve_tag(&d, "SITE.PLC.B.Level").unwrap();
        assert_eq!((dev.id.as_str(), tag.as_str()), ("SITE/PLC.B", "Level"));
        let (dev, tag) = resolve_tag(&d, "SITE.PLC.Level").unwrap();
        assert_eq!((dev.id.as_str(), tag.as_str()), ("SITE/PLC", "Level"));
        assert!(resolve_tag(&d, "SITE.PLC.B.Run").is_none());
    }
}
