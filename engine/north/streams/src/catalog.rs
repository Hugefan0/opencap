//! The tags a stream can see, the resolved selection of a stream, and the index `tag -> streams` (RFC 0006 §3).
//!
//! The catalog is built from the configuration (channels, devices, tags with their dtype and unit) plus the system
//! devices the engine registers; it does not read the tag store, so selection is a pure function of the config and
//! can be tested and previewed without a running node.

use std::collections::HashMap;

use opentag_core::config::streams::{QualityFilter, SelectSpec};
use opentag_core::config::{Channel, DType, Device};
use opentag_core::system_tags;

use crate::pattern::Pattern;

/// One tag as a stream sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogTag {
    pub channel: String,
    /// The device id `Channel/Device` (the key of the tag store).
    pub device_id: String,
    /// The device name inside the channel.
    pub device: String,
    /// The tag name (`Group.Tag` for a tag in a group).
    pub tag: String,
    /// `Channel/Device/Tag`.
    pub path: String,
    /// `bool`, `int16`, `uint16`, `int32`, `uint32`, `int64`, `uint64`, `float32`, `float64`, `string`.
    pub dtype: String,
    pub unit: Option<String>,
    /// A `_System.*` or `_Statistics.*` tag, or any tag of a device in a channel starting with `_`.
    pub system: bool,
    /// Where the tag store has it when that is not `device_id` and `tag`: a system tag is in a virtual device of its own.
    pub stored: Option<Box<Stored>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub device: String,
    pub tag: String,
}

impl CatalogTag {
    /// The device and the tag name in the tag store.
    pub fn slot(&self) -> (&str, &str) {
        self.stored.as_deref().map_or((&self.device_id, &self.tag), |s| (&s.device, &s.tag))
    }
}

/// All the tags of the node, in a fixed order (an index into the catalog is a tag id for the stream engine).
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    tags: Vec<CatalogTag>,
    by_path: HashMap<String, usize>,
    /// `slot device/slot tag` of the tags that are stored elsewhere.
    by_slot: HashMap<String, usize>,
}

fn dtype_name(d: DType) -> &'static str {
    d.as_str()
}

fn is_system_name(tag: &str) -> bool {
    tag.starts_with("_System.") || tag.starts_with("_Statistics.") || tag == "_System" || tag == "_Statistics"
}

impl Catalog {
    pub fn new() -> Self {
        Catalog::default()
    }

    /// The enabled tags of the enabled devices of `channels` (a disabled tag is not read, so it is not selectable).
    pub fn from_channels(channels: &[Channel]) -> Catalog {
        let mut c = Catalog::new();
        for ch in channels.iter().filter(|c| c.enabled) {
            for dev in ch.devices.iter().filter(|d| d.enabled) {
                c.add_device(ch, dev);
            }
        }
        c
    }

    fn add_device(&mut self, ch: &Channel, dev: &Device) {
        let device_id = format!("{}/{}", ch.name, dev.name);
        for t in dev.tags.iter().filter(|t| t.enabled) {
            self.add(CatalogTag {
                channel: ch.name.clone(),
                device_id: device_id.clone(),
                device: dev.name.clone(),
                tag: t.name.clone(),
                path: format!("{device_id}/{}", t.name),
                dtype: dtype_name(t.scale_dtype().unwrap_or(t.dtype)).to_string(),
                unit: t.scale.as_ref().and_then(|s| s.units.clone()).filter(|u| !u.is_empty()),
                system: ch.name.starts_with('_') || is_system_name(&t.name),
                stored: None,
            });
        }
    }

    /// Add the system tags of the devices of `channels`: they are not in the configuration, but follow from it. Only a
    /// selection that [wants](SelectSpec::wants_system) them needs them.
    pub fn with_system_tags(mut self, channels: &[Channel]) -> Catalog {
        for ch in channels.iter().filter(|c| c.enabled) {
            for dev in ch.devices.iter().filter(|d| d.enabled) {
                for t in system_tags::of_device(&ch.name, dev) {
                    self.add_system(&ch.name, &dev.name, t);
                }
            }
        }
        self
    }

    /// Add the tags of the north agents and the streams (`_System/_North/mqtt._Connected`). `tags`: the path of each as the
    /// system tags write it (`_System._North.mqtt._Connected`) and its dtype; what is of another folder is passed over.
    pub fn with_node_tags<'a>(mut self, tags: impl IntoIterator<Item = (&'a str, &'a str)>) -> Catalog {
        for (path, dtype) in tags {
            for folder in system_tags::NODE_FOLDERS {
                if let Some(t) = system_tags::of_node(folder, path, dtype) {
                    self.add_system("_System", folder, t);
                }
            }
        }
        self
    }

    fn add_system(&mut self, channel: &str, device: &str, t: system_tags::Listed) {
        let device_id = format!("{channel}/{device}");
        self.add(CatalogTag {
            channel: channel.into(),
            device: device.into(),
            path: format!("{device_id}/{}", t.name),
            device_id,
            tag: t.name,
            dtype: dtype_name(t.dtype).to_string(),
            unit: None,
            system: true,
            stored: Some(Box::new(Stored { device: t.slot, tag: t.slot_tag })),
        });
    }

    /// Add a tag that is not in the configuration (the `_System` / `_Statistics` tags of a device, the node's
    /// `_System/_North/...` tags). A path that is already there is ignored.
    pub fn add(&mut self, tag: CatalogTag) {
        if self.by_path.contains_key(&tag.path) {
            return;
        }
        self.by_path.insert(tag.path.clone(), self.tags.len());
        if let Some(s) = &tag.stored {
            self.by_slot.insert(format!("{}/{}", s.device, s.tag), self.tags.len());
        }
        self.tags.push(tag);
    }

    pub fn len(&self) -> usize {
        self.tags.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tags.is_empty()
    }

    pub fn get(&self, id: usize) -> Option<&CatalogTag> {
        self.tags.get(id)
    }

    pub fn find(&self, path: &str) -> Option<usize> {
        self.by_path.get(path).copied()
    }

    /// The tag that the tag store has as `tag` of `device`.
    pub fn find_stored(&self, device: &str, tag: &str) -> Option<usize> {
        let key = format!("{device}/{tag}");
        self.by_slot.get(&key).or_else(|| self.by_path.get(&key)).copied()
    }

    pub fn iter(&self) -> impl Iterator<Item = (usize, &CatalogTag)> {
        self.tags.iter().enumerate()
    }
}

/// A `select` compiled once at load.
#[derive(Debug, Clone)]
pub struct Selector {
    include: Vec<Pattern>,
    exclude: Vec<Pattern>,
    events: Vec<String>,
    system: bool,
    quality: QualityFilter,
}

impl Selector {
    pub fn new(spec: &SelectSpec) -> Result<Selector, String> {
        let mut include = Vec::new();
        let mut events = Vec::new();
        for (i, p) in spec.include.iter().enumerate() {
            let p = Pattern::new(p).map_err(|e| format!("select.include[{i}]: {e}"))?;
            match p.event_name() {
                Some(n) => events.push(n.to_string()),
                None => include.push(p),
            }
        }
        let exclude = spec
            .exclude
            .iter()
            .enumerate()
            .map(|(i, p)| Pattern::new(p).map_err(|e| format!("select.exclude[{i}]: {e}")))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Selector { include, exclude, events, system: spec.system, quality: spec.quality })
    }

    /// The events the stream selected (`event:<name>`).
    pub fn events(&self) -> &[String] {
        &self.events
    }

    pub fn quality(&self) -> QualityFilter {
        self.quality
    }

    /// The catalog ids of the selected tags, ascending. `system: true` adds the system tags of every device that
    /// has at least one selected tag; an exclude pattern removes tags whatever added them.
    pub fn resolve(&self, catalog: &Catalog) -> Vec<usize> {
        let mut chosen = vec![false; catalog.len()];
        let mut devices: std::collections::HashSet<&str> = Default::default();
        for (id, t) in catalog.iter() {
            if self.include.iter().any(|p| p.matches_tag(&t.device_id, &t.tag, t.system)) {
                chosen[id] = true;
                if !t.system {
                    devices.insert(t.device_id.as_str());
                }
            }
        }
        if self.system {
            for (id, t) in catalog.iter() {
                if t.system && devices.contains(t.device_id.as_str()) {
                    chosen[id] = true;
                }
            }
        }
        catalog
            .iter()
            .filter(|(id, t)| {
                chosen[*id] && !self.exclude.iter().any(|p| p.matches_tag(&t.device_id, &t.tag, t.system))
            })
            .map(|(id, _)| id)
            .collect()
    }
}

/// `tag -> streams`: one lookup per change, not a test of every stream (RFC 0006 §3).
#[derive(Debug, Default)]
pub struct SelectionIndex {
    streams: Vec<String>,
    by_tag: HashMap<usize, Vec<usize>>,
}

impl SelectionIndex {
    pub fn new() -> Self {
        SelectionIndex::default()
    }

    /// Register a stream with its resolved selection; returns its position in the index.
    pub fn add(&mut self, stream_id: &str, selection: &[usize]) -> usize {
        let pos = self.streams.len();
        self.streams.push(stream_id.to_string());
        for &t in selection {
            self.by_tag.entry(t).or_default().push(pos);
        }
        pos
    }

    /// The positions of the streams that selected `tag`.
    pub fn streams_of(&self, tag: usize) -> &[usize] {
        self.by_tag.get(&tag).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn stream_id(&self, pos: usize) -> Option<&str> {
        self.streams.get(pos).map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentag_core::config::streams::SelectSpec;

    fn catalog() -> Catalog {
        let mut c = Catalog::new();
        let mut add = |ch: &str, dev: &str, tag: &str, system: bool| {
            let device_id = format!("{ch}/{dev}");
            c.add(CatalogTag {
                channel: ch.into(),
                device_id: device_id.clone(),
                device: dev.into(),
                tag: tag.into(),
                path: format!("{device_id}/{tag}"),
                dtype: "float32".into(),
                unit: None,
                system,
                stored: None,
            });
        };
        for t in ["FLOW_1", "FLOW_2", "Pumps.P1", "Pumps.P2", "_Debug1"] {
            add("Plant A", "PLC1", t, false);
        }
        add("Plant A", "PLC1", "_System.Status", true);
        add("Plant A", "PLC1", "_Statistics.Errors", true);
        add("Plant A", "PLC2", "FLOW_1", false);
        add("Plant A", "PLC2", "_System.Status", true);
        add("Plant B", "PLC1", "FLOW_1", false);
        add("_System", "_North", "Mqtt.Connected", true);
        c
    }

    fn select(include: &[&str], exclude: &[&str], system: bool) -> Vec<String> {
        let spec = SelectSpec {
            include: include.iter().map(|s| s.to_string()).collect(),
            exclude: exclude.iter().map(|s| s.to_string()).collect(),
            system,
            quality: QualityFilter::Any,
        };
        let c = catalog();
        Selector::new(&spec).unwrap().resolve(&c).into_iter().map(|i| c.get(i).unwrap().path.clone()).collect()
    }

    #[test]
    fn include_and_exclude() {
        let got = select(&["Plant A/**"], &["**/_Debug*"], false);
        assert_eq!(
            got,
            [
                "Plant A/PLC1/FLOW_1",
                "Plant A/PLC1/FLOW_2",
                "Plant A/PLC1/Pumps.P1",
                "Plant A/PLC1/Pumps.P2",
                "Plant A/PLC2/FLOW_1"
            ]
        );
        assert_eq!(
            select(&["Plant B/PLC1/FLOW_*", "Plant A/PLC2/*"], &[], false),
            ["Plant A/PLC2/FLOW_1", "Plant B/PLC1/FLOW_1"]
        );
        assert_eq!(
            select(&["group:Plant A/PLC1/Pumps"], &[], false),
            ["Plant A/PLC1/Pumps.P1", "Plant A/PLC1/Pumps.P2"]
        );
        assert_eq!(
            select(&["device:Plant A/PLC2"], &[], false),
            ["Plant A/PLC2/FLOW_1"],
            "system tags need the flag or their name"
        );
        assert!(select(&["Nothing/**"], &[], false).is_empty());
    }

    #[test]
    fn system_tags_by_flag_or_by_name() {
        // a wildcard never picks up system tags by itself
        assert!(!select(&["Plant A/**"], &[], false)
            .iter()
            .any(|p| p.contains("_System") || p.contains("_Statistics")));
        // the flag adds the system tags of the devices that have a selected tag, only those
        let with = select(&["Plant A/PLC1/FLOW_1"], &[], true);
        assert_eq!(with, ["Plant A/PLC1/FLOW_1", "Plant A/PLC1/_System.Status", "Plant A/PLC1/_Statistics.Errors"]);
        // by name
        assert_eq!(
            select(&["Plant A/*/_System.Status"], &[], false),
            ["Plant A/PLC1/_System.Status", "Plant A/PLC2/_System.Status"]
        );
        // the node's own tags
        assert_eq!(select(&["_System/_North/**"], &[], false), ["_System/_North/Mqtt.Connected"]);
        // exclude beats the flag
        assert_eq!(select(&["Plant A/PLC1/FLOW_1"], &["**/_Statistics.*"], true).len(), 2);
    }

    #[test]
    fn the_system_tags_of_a_project_are_found_by_path_and_by_their_place_in_the_store() {
        let tag = |name: &str| opentag_core::config::Tag::new(name, "a", DType::Float32);
        let device = |name: &str, driver: &str| {
            Device::new(&format!("Plant A/{name}"), "Plant A", name, driver, "192.0.2.1", 502, vec![tag("FLOW")])
        };
        let mut off = device("Off", "simulator");
        off.enabled = false;
        let derived = device("Calc", opentag_core::config::derived::DRIVER);
        let channels = [Channel::new("Plant A", vec![device("PLC1", "modbus_tcp"), off, derived])];
        let plain = Catalog::from_channels(&channels);
        assert_eq!(plain.len(), 2);
        let node = [
            ("_System._North.mqtt._Connected", "bool"),
            ("_System._Streams.s1._State", "string"),
            ("_System._DateTime", "string"),
        ];
        let c = plain.with_system_tags(&channels).with_node_tags(node);

        let error = c.find("Plant A/PLC1/_System._Error").expect("by its path");
        assert_eq!(c.find_stored("Plant A.PLC1._System", "_Error"), Some(error));
        let t = c.get(error).unwrap();
        assert_eq!((t.slot(), t.dtype.as_str(), t.system), (("Plant A.PLC1._System", "_Error"), "bool", true));
        assert_eq!(c.get(c.find("Plant A/PLC1/_System._LastGood").unwrap()).unwrap().dtype, "date");
        assert_eq!(c.find_stored("Plant A/PLC1", "FLOW"), c.find("Plant A/PLC1/FLOW"));
        assert!(!c.iter().any(|(_, t)| t.path.contains("/Off/") || t.path.starts_with("Plant A/Calc/_")));
        assert!(c.find("Plant A/Calc/FLOW").is_some());
        for (path, folder) in [
            ("_System/_North/mqtt._Connected", "_System._North.mqtt"),
            ("_System/_Streams/s1._State", "_System._Streams.s1"),
        ] {
            assert_eq!(c.get(c.find(path).unwrap()).unwrap().slot().0, folder);
        }

        let taken = |include: &str, system: bool| {
            let spec = SelectSpec { include: vec![include.into()], system, ..Default::default() };
            assert_eq!(spec.wants_system(), system || include.contains("/_"), "{include}");
            Selector::new(&spec).unwrap().resolve(&c).len()
        };
        assert_eq!(taken("Plant A/**", false), 2);
        assert!(taken("Plant A/**", true) > 30);
        assert_eq!(taken("Plant A/*/_System._Error", false), 1);
        assert_eq!(taken("_System/_Streams/**", false), 1);
    }

    #[test]
    fn events_are_collected_apart() {
        let spec = SelectSpec {
            include: vec!["event:device_status_changed".into(), "Plant B/**".into()],
            ..Default::default()
        };
        let s = Selector::new(&spec).unwrap();
        assert_eq!(s.events(), ["device_status_changed"]);
        assert_eq!(s.resolve(&catalog()).len(), 1);
    }

    #[test]
    fn an_empty_selection_is_fine_a_bad_pattern_is_not() {
        let c = catalog();
        assert!(Selector::new(&SelectSpec::default()).unwrap().resolve(&c).is_empty());
        let spec = SelectSpec { include: vec!["a//b".into()], ..Default::default() };
        assert!(Selector::new(&spec).unwrap_err().contains("select.include[0]"));
    }

    #[test]
    fn the_index_finds_the_streams_of_a_tag() {
        let c = catalog();
        let mut idx = SelectionIndex::new();
        let a =
            Selector::new(&SelectSpec { include: vec!["Plant A/PLC1/FLOW_*".into()], ..Default::default() }).unwrap();
        let b = Selector::new(&SelectSpec { include: vec!["**/FLOW_1".into()], ..Default::default() }).unwrap();
        let (pa, pb) = (idx.add("a", &a.resolve(&c)), idx.add("b", &b.resolve(&c)));
        let t = c.find("Plant A/PLC1/FLOW_1").unwrap();
        assert_eq!(idx.streams_of(t), [pa, pb]);
        assert_eq!(idx.streams_of(c.find("Plant A/PLC1/FLOW_2").unwrap()), [pa]);
        assert!(idx.streams_of(c.find("Plant A/PLC1/Pumps.P1").unwrap()).is_empty());
        assert_eq!(idx.stream_id(pb), Some("b"));
    }
}
