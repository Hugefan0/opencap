//! The tags whose logged values can be read back (`GET /api/v1/history/tags`, docs/spec/history-api.md section 8), with
//! the log groups that have them. What each group takes is worked out once for a state of the files
//! ([`ConfigReader::history_tags`](super::reader::ConfigReader::history_tags)); a request only searches and turns its page
//! into JSON. Of a tag 16 bytes are kept beside the project, which is shared.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{json, Map, Value as Json};

use super::arrays::tag_dims;
use super::derived::virtual_channels;
use super::groups::is_under;
use super::logger::{CondMode, LogTrigger};
use super::logger_edit::HistorySource;
use super::streams::Selection;
use super::{Channel, Device, ProjectV2, Stations, Tag};

/// The tags of a page: by default.
const PAGE: usize = 1_000;

/// What is asked of the list.
#[derive(Debug, Clone, Default)]
pub struct HistoryTagQuery {
    /// Part of a path or a description, whatever the case.
    pub q: Option<String>,
    /// The whole path of one tag.
    pub tag: Option<String>,
    /// The tags that no group writes as well.
    pub all: bool,
    /// Only the tags of these stations; `None`: all there are.
    pub only: Option<&'static Stations>,
    pub limit: Option<usize>,
    pub offset: usize,
}

impl HistoryTagQuery {
    fn wants(&self, needle: Option<&str>, path: &str, tag: &Tag) -> bool {
        let has = |text: &str| needle.is_none_or(|needle| text.to_lowercase().contains(needle));
        self.only.is_none_or(|only| only.show(path))
            && self.tag.as_deref().is_none_or(|wanted| wanted == path)
            && (has(path) || tag.description.as_deref().is_some_and(has))
    }
}

/// Where a tag is in the project, and which of the lists of groups it has.
#[derive(Debug, Clone, Copy)]
struct Place {
    channel: u32,
    device: u32,
    tag: u32,
    list: u32,
}

#[derive(Debug)]
pub struct HistoryTags {
    pub revision: String,
    project: Option<Arc<ProjectV2>>,
    /// The derived tags, in the channels they appear in: these come after the channels of the project.
    derived: Vec<Channel>,
    /// The groups that can be read back, as they are shown.
    groups: Vec<Json>,
    /// The ids of the groups of a tag, each different list once; the first one is empty.
    lists: Vec<Vec<String>>,
    tags: Vec<Place>,
}

impl HistoryTags {
    /// `sources`: every log group with its destination; those that cannot be read back are left out.
    pub fn new(revision: String, project: Option<Arc<ProjectV2>>, sources: &[HistorySource]) -> Self {
        let sources: Vec<&HistorySource> = sources.iter().filter(|source| source.can_be_read()).collect();
        let selections: Vec<_> = sources.iter().map(|source| Selection::new(&source.group.select)).collect();
        let derived = project.as_deref().map_or_else(Vec::new, |p| virtual_channels(&p.derived));
        let mut lists = vec![Vec::new()];
        let mut known = HashMap::from([(Vec::new(), 0)]);
        let mut tags = Vec::new();
        let channels = project.iter().flat_map(|p| p.channels.iter()).chain(&derived);
        for (c, channel) in channels.enumerate() {
            for (d, device) in channel.devices.iter().enumerate() {
                let here = selections.iter().map(|selection| selection.in_device(&device.id)).enumerate();
                let here: Vec<_> = here.filter(|(_, select)| !select.is_empty()).collect();
                for (t, tag) in device.tags.iter().enumerate() {
                    let having = here.iter().filter(|(_, select)| select.takes(&tag.name)).map(|(at, _)| *at);
                    let having: Vec<usize> = having.collect();
                    let list = match known.get(&having) {
                        Some(list) => *list,
                        None => {
                            lists.push(having.iter().map(|at| sources[*at].group.id.clone()).collect());
                            known.insert(having, lists.len() - 1);
                            lists.len() - 1
                        }
                    };
                    let [channel, device, tag, list] = [c, d, t, list].map(|at| u32::try_from(at).unwrap_or(u32::MAX));
                    tags.push(Place { channel, device, tag, list });
                }
            }
        }
        let groups = sources.iter().map(|source| shown(source)).collect();
        Self { revision, project, derived, groups, lists, tags }
    }

    fn at(&self, place: Place) -> Option<(&Channel, &Device, &Tag)> {
        let channels = self.project.as_deref().map_or(&[][..], |p| p.channels.as_slice());
        let at = place.channel as usize;
        let channel = channels.get(at).or_else(|| self.derived.get(at - channels.len()))?;
        let device = channel.devices.get(place.device as usize)?;
        Some((channel, device, device.tags.get(place.tag as usize)?))
    }

    /// `{tags, total, limit, offset, groups, revision}`, in the order of the project.
    pub fn page(&self, query: &HistoryTagQuery) -> Json {
        let limit = query.limit.unwrap_or(PAGE);
        let needle = query.q.as_deref().filter(|q| !q.is_empty()).map(str::to_lowercase);
        let (mut total, mut tags) = (0, Vec::new());
        for place in self.tags.iter().filter(|place| query.all || place.list != 0) {
            let Some((channel, device, tag)) = self.at(*place) else { continue };
            let path = format!("{}/{}", device.id, tag.name);
            if !query.wants(needle.as_deref(), &path, tag) {
                continue;
            }
            if total >= query.offset && tags.len() < limit {
                let groups = &self.lists[place.list as usize];
                tags.push(tag_shown(path, device, tag, channel.enabled && is_read(device, tag), groups));
            }
            total += 1;
        }
        json!({"tags": tags, "total": total, "limit": limit, "offset": query.offset, "groups": self.groups_of(query.only),
               "revision": self.revision})
    }

    /// The groups that have a tag `only` shows: the name of another one can say what there is elsewhere.
    fn groups_of(&self, only: Option<&Stations>) -> Vec<&Json> {
        let Some(only) = only else { return self.groups.iter().collect() };
        let seen =
            self.tags.iter().filter(|place| self.at(**place).is_some_and(|(_, device, _)| only.show(&device.id)));
        let lists: HashSet<u32> = seen.map(|place| place.list).collect();
        let ids: HashSet<&str> =
            lists.iter().flat_map(|list| &self.lists[*list as usize]).map(String::as_str).collect();
        self.groups.iter().filter(|group| group["id"].as_str().is_some_and(|id| ids.contains(id))).collect()
    }
}

/// Whether the tag, its device and the groups above it are switched on.
pub(super) fn is_read(device: &Device, tag: &Tag) -> bool {
    device.enabled
        && tag.enabled
        && !device.groups.iter().any(|group| !group.enabled && is_under(&tag.name, &group.path))
}

fn tag_shown(path: String, device: &Device, tag: &Tag, enabled: bool, groups: &[String]) -> Json {
    let mut shown = Map::from_iter([("tag".to_string(), json!(path)), ("dtype".to_string(), json!(tag.dtype))]);
    shown.insert("enabled".into(), json!(enabled));
    let texts = [
        ("description", tag.description.as_deref()),
        ("unit", tag.scale.as_deref().and_then(|scale| scale.units.as_deref())),
    ];
    for (name, text) in texts {
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            shown.insert(name.into(), json!(text));
        }
    }
    if let Ok(Some(dims)) = tag_dims(&device.driver, tag) {
        shown.insert("array".into(), json!(dims));
    }
    shown.insert("groups".into(), json!(groups));
    Json::Object(shown)
}

/// A group as one who draws its rows has to know it: when it writes a row says what it means that there is none.
fn shown(source: &HistorySource) -> Json {
    let group = &source.group;
    let (writes, every_ms, heartbeat_ms, deadband) = match &group.trigger {
        LogTrigger::Interval { every_ms } => ("interval", Some(*every_ms), None, None),
        LogTrigger::OnChange { deadband, heartbeat_ms } => ("on_change", None, *heartbeat_ms, Some(*deadband)),
        LogTrigger::Condition { mode: CondMode::Rising, .. } => ("condition", None, None, None),
        LogTrigger::Condition { mode: CondMode::WhileTrue, every_ms, .. } => {
            ("condition", Some(every_ms.unwrap_or(1000)), None, None)
        }
    };
    json!({"id": group.id, "name": group.name, "enabled": group.enabled, "retain_days": group.retain_days,
           "writes": writes, "every_ms": every_ms, "heartbeat_ms": heartbeat_ms, "deadband": deadband,
           "run_window": group.run.is_some(), "quality": group.select.quality})
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn source(group: Json, kind: &'static str) -> HistorySource {
        HistorySource { group: serde_json::from_value(group).unwrap(), kind, path: Some("h.sqlite".into()) }
    }

    fn group(id: &str, include: &[&str]) -> Json {
        json!({"id": id, "select": {"include": include}, "trigger": {"kind": "interval", "every_ms": 5000},
               "destination": "lite", "table": "plant"})
    }

    fn project(devices: usize, tags: usize) -> Arc<ProjectV2> {
        let device = |n: usize| {
            let tag = |t: usize| json!({"name": format!("Unit{}.T{t}", t % 7), "address": "1", "dtype": "float32"});
            json!({"id": format!("Plant A/PLC{n}"), "channel": "Plant A", "name": format!("PLC{n}"),
                   "driver": "simulator", "host": "192.0.2.1", "port": 1, "tags": (0..tags).map(tag).collect::<Vec<_>>()})
        };
        let devices: Vec<Json> = (0..devices).map(device).collect();
        let project = json!({"version": 2, "channels": [{"name": "Plant A", "devices": devices}],
            "derived": [{"id": "sum", "path": "Totals/Plant/Sum", "dtype": "float64", "description": "Both lines",
                         "inputs": {"a": "Plant A/PLC0/Unit0.T0"}, "expression": "a"}]});
        Arc::new(serde_json::from_value(project).unwrap())
    }

    fn paths(page: &Json) -> Vec<&str> {
        page["tags"].as_array().unwrap().iter().map(|tag| tag["tag"].as_str().unwrap()).collect()
    }

    #[test]
    fn a_tag_has_the_groups_that_write_it_where_they_can_be_read() {
        let sources = [
            source(group("a", &["device:Plant A/PLC0"]), "sqlite"),
            source(group("b", &["group:Plant A/PLC0/Unit0", "Totals/**"]), "sqlite"),
            source(group("far", &["**"]), "postgres"),
        ];
        let list = HistoryTags::new("r1".into(), Some(project(2, 3)), &sources);
        let page = list.page(&HistoryTagQuery::default());
        assert_eq!(
            page["tags"][0],
            json!({"tag": "Plant A/PLC0/Unit0.T0", "dtype": "float32", "enabled": true, "groups": ["a", "b"]})
        );
        assert_eq!(page["tags"][1]["groups"], json!(["a"]));
        assert_eq!(
            page["tags"][3],
            json!({"tag": "Totals/Plant/Sum", "dtype": "float64", "enabled": true, "description": "Both lines", "groups": ["b"]})
        );
        assert_eq!((page["total"].as_u64(), page["groups"].as_array().unwrap().len()), (Some(4), 2));
        // the others as well, and one of them alone
        let all = list.page(&HistoryTagQuery { all: true, ..Default::default() });
        assert_eq!((all["total"].as_u64(), &all["tags"][3]["groups"]), (Some(7), &json!([])));
        let one = HistoryTagQuery { all: true, tag: Some("Plant A/PLC1/Unit1.T1".into()), ..Default::default() };
        assert_eq!(paths(&list.page(&one)), ["Plant A/PLC1/Unit1.T1"]);
    }

    #[test]
    fn a_tag_is_read_when_everything_above_it_is_switched_on() {
        let read = |change: &dyn Fn(&mut ProjectV2)| {
            let mut project = project(1, 2);
            change(Arc::make_mut(&mut project));
            let list = HistoryTags::new("r1".into(), Some(project), &[]);
            let page = list.page(&HistoryTagQuery { all: true, ..Default::default() });
            let tags = page["tags"].as_array().unwrap().iter().map(|tag| tag["enabled"].as_bool().unwrap());
            tags.collect::<Vec<bool>>()
        };
        // Unit0.T0, Unit1.T1 and the derived tag
        assert_eq!(read(&|_| ()), [true, true, true]);
        assert_eq!(read(&|p| p.channels[0].devices[0].tags[1].enabled = false), [true, false, true]);
        assert_eq!(read(&|p| p.channels[0].devices[0].enabled = false), [false, false, true]);
        assert_eq!(read(&|p| p.channels[0].enabled = false), [false, false, true]);
        let off = serde_json::from_value(json!({"path": "Unit0", "enabled": false}));
        let off: crate::config::TagGroup = off.unwrap();
        assert_eq!(read(&|p| p.channels[0].devices[0].groups = vec![off.clone()]), [false, true, true]);
    }

    #[test]
    fn a_project_of_a_hundred_thousand_tags_is_listed_and_searched_at_once() {
        let project = project(1000, 100);
        let one_by_one: Vec<String> = (0..1000).map(|n| format!("Plant A/PLC{n}/Unit1.T1")).collect();
        let one_by_one: Vec<&str> = one_by_one.iter().map(String::as_str).collect();
        let sources: Vec<HistorySource> = (0..20)
            .map(|n| if n % 2 == 0 { group("all", &["Plant A/**"]) } else { group("some", &one_by_one) })
            .map(|group| source(group, "sqlite"))
            .collect();
        let began = Instant::now();
        let list = HistoryTags::new("r1".into(), Some(project), &sources);
        let page =
            list.page(&HistoryTagQuery { q: Some("plc999/unit1.".into()), limit: Some(10), ..Default::default() });
        // two seconds in a build for tests; a list that looks at every pattern for every tag takes minutes
        assert!(began.elapsed() < Duration::from_secs(20), "{:?}", began.elapsed());
        assert_eq!((page["total"].as_u64(), page["tags"].as_array().unwrap().len()), (Some(15), 10));
    }
}
