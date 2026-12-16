//! The point map: which tag sits at which index of which point type, in which class and variation.

use std::collections::HashMap;

use opencap_core::config::dnp3_server::{Dnp3MapEntry, Dnp3PointType};
use opencap_core::config::{DType, Device};

/// One mapped tag, resolved against the project.
#[derive(Debug, Clone, PartialEq)]
pub struct Point {
    pub kind: Dnp3PointType,
    pub index: u16,
    /// 0: no events; 1 to 3: the event class.
    pub class: u8,
    /// The static variation the point is read in unless the master asks for another.
    pub variation: u8,
    /// The event variation (0 for a point without events).
    pub event_variation: u8,
    pub deadband: f64,
    pub scale: f64,
    /// The tag store's device id and the tag name.
    pub device: String,
    pub tag: String,
}

impl Point {
    /// The group of the static objects of the point.
    pub fn group(&self) -> u8 {
        static_group(self.kind)
    }

    /// The group of its event objects (0 for a point that has none).
    pub fn event_group(&self) -> u8 {
        match self.kind {
            Dnp3PointType::BinaryInput => 2,
            Dnp3PointType::Counter => 22,
            Dnp3PointType::AnalogInput => 32,
            Dnp3PointType::FrozenCounter => 0,
        }
    }
}

pub fn static_group(kind: Dnp3PointType) -> u8 {
    match kind {
        Dnp3PointType::BinaryInput => 1,
        Dnp3PointType::Counter => 20,
        Dnp3PointType::FrozenCounter => 21,
        Dnp3PointType::AnalogInput => 30,
    }
}

/// The point type of a static group (1, 20, 21, 30) or event group (2, 22, 32).
pub fn kind_of_group(group: u8) -> Option<Dnp3PointType> {
    match group {
        1 | 2 => Some(Dnp3PointType::BinaryInput),
        20 | 22 => Some(Dnp3PointType::Counter),
        21 => Some(Dnp3PointType::FrozenCounter),
        30 | 32 => Some(Dnp3PointType::AnalogInput),
        _ => None,
    }
}

/// Where the tag `<channel>.<device>.<tag>` is: the device whose `<channel>.<name>.` is a prefix of it, and a tag that
/// device has. The longest device name wins (a channel may hold `A` and `A.B`). The same rule as the OPC UA address
/// space and the Modbus server.
pub fn resolve_tag<'d>(devices: &'d [Device], path: &str) -> Option<(&'d Device, &'d opencap_core::config::Tag)> {
    let mut best: Option<(&Device, &opencap_core::config::Tag)> = None;
    for d in devices {
        let base = format!("{}.{}.", d.channel, d.name);
        if let Some(rest) = path.strip_prefix(&base) {
            if let Some(tag) = d.tags.iter().find(|t| t.name == rest) {
                if best.is_none_or(|(b, _)| b.name.len() < d.name.len()) {
                    best = Some((d, tag));
                }
            }
        }
    }
    best
}

/// The default static and event variation of a point: analog values that are floats go as floats (g30v5, g32v7), the
/// rest as 32-bit integers; events carry their time.
fn defaults(kind: Dnp3PointType, dtype: DType) -> (u8, u8) {
    match kind {
        Dnp3PointType::BinaryInput => (2, 2),
        Dnp3PointType::Counter => (1, 5),
        Dnp3PointType::FrozenCounter => (1, 0),
        Dnp3PointType::AnalogInput if matches!(dtype, DType::Float32 | DType::Float64) => (5, 7),
        Dnp3PointType::AnalogInput => (1, 3),
    }
}

/// Every point, ordered by static group (1, 20, 21, 30: the order of an integrity poll) and index.
#[derive(Debug, Clone, Default)]
pub struct PointMap {
    points: Vec<Point>,
    /// `(device, tag)` to the positions in `points`.
    by_tag: HashMap<(String, String), Vec<usize>>,
}

impl PointMap {
    /// Entries whose tag the project has; the rest come back as `(index, path)` so the caller can say which were skipped.
    pub fn build(entries: &[Dnp3MapEntry], devices: &[Device]) -> (PointMap, Vec<(usize, String)>) {
        let mut points = Vec::new();
        let mut skipped = Vec::new();
        for (i, e) in entries.iter().enumerate() {
            let Some((dev, tag)) = resolve_tag(devices, &e.tag) else {
                skipped.push((i, e.tag.clone()));
                continue;
            };
            let (static_default, event_default) = defaults(e.kind, tag.dtype);
            let class = e.class_or_default();
            points.push(Point {
                kind: e.kind,
                index: e.index as u16,
                class,
                variation: e.variation.map_or(static_default, |v| v as u8),
                event_variation: if class == 0 { 0 } else { e.event_variation.map_or(event_default, |v| v as u8) },
                deadband: e.deadband,
                scale: e.scale,
                device: dev.id.clone(),
                tag: tag.name.clone(),
            });
        }
        points.sort_by_key(|p| (p.group(), p.index));
        let mut by_tag: HashMap<(String, String), Vec<usize>> = HashMap::new();
        for (i, p) in points.iter().enumerate() {
            by_tag.entry((p.device.clone(), p.tag.clone())).or_default().push(i);
        }
        (PointMap { points, by_tag }, skipped)
    }

    pub fn points(&self) -> &[Point] {
        &self.points
    }

    pub fn len(&self) -> usize {
        self.points.len()
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    /// The positions (in [`PointMap::points`]) of the points fed by a tag.
    pub fn of_tag(&self, device: &str, tag: &str) -> &[usize] {
        self.by_tag.get(&(device.to_string(), tag.to_string())).map_or(&[], Vec::as_slice)
    }

    /// The positions of the points of one type, in index order.
    pub fn of_kind(&self, kind: Dnp3PointType) -> std::ops::Range<usize> {
        let group = static_group(kind);
        let start = self.points.partition_point(|p| p.group() < group);
        let end = self.points.partition_point(|p| p.group() <= group);
        start..end
    }

    /// The positions of the points of `kind` whose index is in `first..=last`.
    pub fn in_range(&self, kind: Dnp3PointType, first: u32, last: u32) -> std::ops::Range<usize> {
        let k = self.of_kind(kind);
        let slice = &self.points[k.clone()];
        let from = slice.partition_point(|p| u32::from(p.index) < first);
        let to = slice.partition_point(|p| u32::from(p.index) <= last);
        k.start + from..k.start + to
    }

    /// The position of one point.
    pub fn find(&self, kind: Dnp3PointType, index: u32) -> Option<usize> {
        let r = self.in_range(kind, index, index);
        (!r.is_empty()).then_some(r.start)
    }
}
