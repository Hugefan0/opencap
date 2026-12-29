//! Which tags a stream looks at: patterns over tag paths `Channel/Device/Tag` (RFC 0006 §3).

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::config::groups::ancestors;

/// Events a stream may trigger on or select (`event:<name>`).
pub const STREAM_EVENTS: &[&str] = &["device_status_changed"];
const MAX_PATTERNS: usize = 1000;
const MAX_PATTERN_LEN: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityFilter {
    /// Bad samples are delivered with their quality; the shape decides.
    #[default]
    Any,
    Good,
    NotBad,
}

/// What a stream looks at: patterns over tag paths `Channel/Device/Tag` (RFC 0006 §3).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectSpec {
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// Add the `_System` / `_Statistics` tags of the selected devices.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub system: bool,
    #[serde(default)]
    pub quality: QualityFilter,
}

impl SelectSpec {
    /// `at` ends in `.select`.
    pub(super) fn check(&self, at: &str) -> Result<(), String> {
        if self.include.len() > MAX_PATTERNS || self.exclude.len() > MAX_PATTERNS {
            return Err(format!("{at}: at most {MAX_PATTERNS} patterns per list"));
        }
        for (i, p) in self.include.iter().enumerate() {
            check_pattern(p).map_err(|e| format!("{at}.include[{i}]: {e}"))?;
        }
        for (i, p) in self.exclude.iter().enumerate() {
            check_pattern(p).map_err(|e| format!("{at}.exclude[{i}]: {e}"))?;
            if p.starts_with("event:") {
                return Err(format!("{at}.exclude[{i}]: events are selected, not excluded"));
            }
        }
        Ok(())
    }

    /// Can a system tag be among the tags? Only with the flag or a pattern that writes the `_` of its name.
    pub fn wants_system(&self) -> bool {
        self.system || self.include.iter().any(|p| p.split(['/', ':']).any(|level| level.starts_with('_')))
    }

    /// Is the tag with the path `Channel/Device/Tag` taken? For many tags ask a [`Selection`].
    pub fn takes(&self, path: &str) -> bool {
        split_tag(path).is_some_and(|(device, tag)| Selection::new(self).in_device(device).takes(tag))
    }
}

/// `Channel/Device/Tag` as the id of the device and the name of the tag.
fn split_tag(path: &str) -> Option<(&str, &str)> {
    let (end, _) = path.match_indices('/').nth(1)?;
    Some((&path[..end], &path[end + 1..]))
}

/// A [`SelectSpec`] for a look at many tags, device by device: a pattern is looked at once for each device and then only
/// its last level for each tag. The rules are those of the streams and the data logger for a tag of the configuration.
#[derive(Debug)]
pub struct Selection<'a> {
    include: Patterns<'a>,
    exclude: Patterns<'a>,
}

/// A [`Selection`] at one device.
#[derive(Debug)]
pub struct OfDevice<'a> {
    include: Names<'a>,
    exclude: Names<'a>,
}

impl<'a> Selection<'a> {
    pub fn new(spec: &'a SelectSpec) -> Self {
        Self { include: Patterns::new(&spec.include), exclude: Patterns::new(&spec.exclude) }
    }

    pub fn in_device(&self, id: &str) -> OfDevice<'_> {
        OfDevice { include: self.include.at(id), exclude: self.exclude.at(id) }
    }
}

impl OfDevice<'_> {
    /// None of the tags of the device is taken, whatever they are called.
    pub fn is_empty(&self) -> bool {
        self.include.is_empty()
    }

    pub fn takes(&self, tag: &str) -> bool {
        self.include.has(tag) && !self.exclude.has(tag)
    }
}

#[derive(Debug, Default)]
struct Patterns<'a> {
    /// The tags named in full, by their device.
    named: HashMap<&'a str, HashSet<&'a str>>,
    other: Vec<(Over, Vec<&'a str>)>,
}

/// What a pattern is about, with the patterns of the levels.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Over {
    Tags,
    Groups,
    Devices,
}

impl<'a> Patterns<'a> {
    fn new(list: &'a [String]) -> Self {
        let mut patterns = Self::default();
        for pattern in list.iter().filter(|pattern| !pattern.starts_with("event:")) {
            let (over, path) = match (pattern.strip_prefix("group:"), pattern.strip_prefix("device:")) {
                (Some(path), _) => (Over::Groups, path),
                (_, Some(path)) => (Over::Devices, path),
                _ => (Over::Tags, pattern.as_str()),
            };
            match split_tag(path).filter(|_| over == Over::Tags && !path.contains(['*', '?'])) {
                Some((device, tag)) => {
                    patterns.named.entry(device).or_default().insert(tag);
                }
                None => patterns.other.push((over, path.split('/').collect())),
            }
        }
        patterns
    }

    fn at(&self, id: &str) -> Names<'_> {
        let mut names = Names { named: self.named.get(id), ..Names::default() };
        let device: Vec<&str> = id.split('/').collect();
        for (over, levels) in &self.other {
            // a wildcard passes over what a `_` in front marks as the system's; a pattern that says the `_` does not
            if id.starts_with('_') && !levels.iter().any(|level| level.starts_with('_')) {
                continue;
            }
            match over {
                Over::Tags => last_levels(levels, &device, &mut names.tags),
                Over::Groups => last_levels(levels, &device, &mut names.groups),
                Over::Devices if levels_match(levels, &device) => names.tags.push("*"),
                Over::Devices => {}
            }
        }
        names
    }
}

/// The patterns of a list that reach one device, as patterns of the names of its tags and of its groups.
#[derive(Debug, Default)]
struct Names<'a> {
    named: Option<&'a HashSet<&'a str>>,
    tags: Vec<&'a str>,
    groups: Vec<&'a str>,
}

impl Names<'_> {
    fn is_empty(&self) -> bool {
        self.named.is_none() && self.tags.is_empty() && self.groups.is_empty()
    }

    fn has(&self, tag: &str) -> bool {
        self.named.is_some_and(|named| named.contains(tag))
            || self.tags.iter().any(|pattern| level_matches(pattern, tag))
            || (!self.groups.is_empty()
                && ancestors(tag).any(|group| self.groups.iter().any(|pattern| level_matches(pattern, group))))
    }
}

/// What is left of a path pattern for the one level below `above`, as patterns of that level.
fn last_levels<'a>(pattern: &[&'a str], above: &[&str], out: &mut Vec<&'a str>) {
    match (pattern.split_first(), above.split_first()) {
        (_, None) => {
            let mut levels = pattern.iter().filter(|level| **level != "**");
            match (levels.next(), levels.next()) {
                (Some(level), None) => out.push(level),
                (None, _) if !pattern.is_empty() => out.push("*"),
                _ => {}
            }
        }
        (None, Some(_)) => {}
        (Some((&"**", rest)), Some((_, below))) => {
            last_levels(rest, above, out);
            last_levels(pattern, below, out);
        }
        (Some((level, rest)), Some((name, below))) => {
            if level_matches(level, name) {
                last_levels(rest, below, out);
            }
        }
    }
}

/// One select pattern: a path pattern with an optional `group:` / `device:` / `event:` prefix.
pub(crate) fn check_pattern(p: &str) -> Result<(), String> {
    if p.trim().is_empty() {
        return Err("is empty".into());
    }
    if p.len() > MAX_PATTERN_LEN {
        return Err(format!("is longer than {MAX_PATTERN_LEN} characters"));
    }
    if p.chars().any(|c| c.is_control()) {
        return Err("contains a control character".into());
    }
    if let Some(name) = p.strip_prefix("event:") {
        return if STREAM_EVENTS.contains(&name) {
            Ok(())
        } else {
            Err(format!("names an unknown event {name:?} (known: {})", STREAM_EVENTS.join(", ")))
        };
    }
    let path = p.strip_prefix("group:").or_else(|| p.strip_prefix("device:")).unwrap_or(p);
    if path.is_empty() {
        return Err("has a prefix but no path".into());
    }
    for level in path.split('/') {
        if level.is_empty() {
            return Err("has an empty level (a leading, trailing or doubled '/')".into());
        }
        if level.contains("**") && level != "**" {
            return Err("uses '**' inside a level: '**' must be a whole level".into());
        }
    }
    Ok(())
}

/// One level of a pattern against one level of a path: `*` is any run of characters, `?` one character, the rest literal
/// (case-sensitive, as names are; RFC 0006, section 3).
fn level_matches(pattern: &str, level: &str) -> bool {
    if pattern == "*" || !pattern.contains(['*', '?']) {
        return pattern == "*" || pattern == level;
    }
    let (p, l): (Vec<char>, Vec<char>) = (pattern.chars().collect(), level.chars().collect());
    // classic two-cursor wildcard match with one backtrack point
    let (mut pi, mut li, mut star, mut mark) = (0, 0, None, 0);
    while li < l.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == l[li]) && p[pi] != '*' {
            pi += 1;
            li += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = li;
            pi += 1;
        } else if let Some(sp) = star {
            pi = sp + 1;
            mark += 1;
            li = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// Does the path pattern select `path`? Levels are separated by `/`: `*` and `?` match inside one level, a level that is
/// `**` matches any number of levels (also none). The `group:`, `device:` and `event:` prefixes are not handled here.
pub fn path_pattern_matches(pattern: &str, path: &str) -> bool {
    let (p, s): (Vec<&str>, Vec<&str>) = (pattern.split('/').collect(), path.split('/').collect());
    levels_match(&p, &s)
}

fn levels_match(p: &[&str], s: &[&str]) -> bool {
    match (p.first(), s.first()) {
        (None, None) => true,
        (None, Some(_)) => false,
        (Some(&"**"), _) => levels_match(&p[1..], s) || (!s.is_empty() && levels_match(p, &s[1..])),
        (Some(_), None) => false,
        (Some(l), Some(x)) => level_matches(l, x) && levels_match(&p[1..], &s[1..]),
    }
}

/// Could some path below `prefix` (a channel or a device) be selected by the pattern? For a device that has no tag yet.
pub fn path_pattern_reaches(pattern: &str, prefix: &str) -> bool {
    fn go(p: &[&str], s: &[&str]) -> bool {
        match (p.first(), s.first()) {
            (_, None) => !p.is_empty(),
            (None, Some(_)) => false,
            (Some(&"**"), Some(_)) => go(&p[1..], s) || go(p, &s[1..]),
            (Some(l), Some(x)) => level_matches(l, x) && go(&p[1..], &s[1..]),
        }
    }
    let (p, s): (Vec<&str>, Vec<&str>) = (pattern.split('/').collect(), prefix.split('/').collect());
    go(&p, &s)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::samples::{problem, with};
    use super::*;

    #[test]
    fn path_patterns_follow_the_rfc() {
        let m = path_pattern_matches;
        assert!(m("Plant A/**", "Plant A/PLC1/T1") && m("Plant A/**", "Plant A/PLC1/G.T1"));
        assert!(m("Plant B/PLC1/FLOW_*", "Plant B/PLC1/FLOW_IN") && !m("Plant B/PLC1/FLOW_*", "Plant B/PLC1/OTHER"));
        assert!(!m("Plant A/*", "Plant A/PLC1/T1"), "* stays inside one level");
        assert!(m("Plant A/*/T?", "Plant A/PLC1/T1") && !m("Plant A/*/T?", "Plant A/PLC1/T12"));
        assert!(
            m("**/_Debug*", "Plant A/PLC1/_Debug7")
                && m("**/T1", "A/B/T1")
                && m("a/**/z", "a/z")
                && m("a/**/z", "a/b/c/z")
        );
        assert!(!m("plant a/**", "Plant A/PLC1/T1"), "case-sensitive");
        assert!(m("A/B/*x*y", "A/B/zzxqqy") && !m("A/B/*x*y", "A/B/zzyqqx") && m("A/B/a*", "A/B/a"));
        assert!(m("A/B/c.*", "A/B/c.t") && !m("A/B/c.*", "A/B/ct"), "a dot is a dot");
    }

    #[test]
    fn a_pattern_reaches_a_device_with_no_tag_yet() {
        let r = path_pattern_reaches;
        assert!(
            r("Plant A/**", "Plant A/PLC1") && r("Plant A/PLC1/*", "Plant A/PLC1") && r("*/PLC1/T", "Plant A/PLC1")
        );
        assert!(!r("Plant B/**", "Plant A/PLC1") && !r("Plant A/PLC2/*", "Plant A/PLC1"));
        assert!(!r("Plant A/PLC1", "Plant A/PLC1"), "a pattern that ends at the device names no tag below it");
    }

    #[test]
    fn a_device_is_asked_once_for_all_its_tags() {
        let select = |include: &[&str], exclude: &[&str]| {
            let list = |l: &[&str]| l.iter().map(ToString::to_string).collect();
            SelectSpec { include: list(include), exclude: list(exclude), ..Default::default() }
        };
        for all in ["Plant A/**", "**", "*/*/*", "device:Plant A/*", "Plant A/PLC1/*", "**/PLC1/**"] {
            assert!(select(&[all], &[]).takes("Plant A/PLC1/Pump.Speed"), "{all}");
        }
        for none in ["Plant A/*", "Plant B/**", "Plant A/PLC1", "device:Plant A/PLC2", "event:device_status_changed"] {
            assert!(Selection::new(&select(&[none], &[])).in_device("Plant A/PLC1").is_empty(), "{none}");
        }
        let some = select(&["Plant A/PLC1/Level", "**/Flow_?", "group:Plant A/PLC1/Pump"], &["**/Pump.Motor.*"]);
        let some = Selection::new(&some);
        let some = some.in_device("Plant A/PLC1");
        assert!(some.takes("Level") && some.takes("Flow_1") && some.takes("Pump.Speed"));
        assert!(
            !some.takes("Level2") && !some.takes("Flow_12") && !some.takes("Pump") && !some.takes("Pump.Motor.Amps")
        );
        // a wildcard passes over a channel of the system
        assert!(
            !select(&["**"], &[]).takes("_System/_North/Up") && select(&["_System/**"], &[]).takes("_System/_North/Up")
        );
        assert!(!select(&["**"], &[]).takes("Plant A/PLC1"), "a device is no tag");
    }

    #[test]
    fn patterns() {
        for ok in [
            "Plant A/**",
            "Plant A/PLC1/FLOW_*",
            "group:Plant A/PLC1/Pumps",
            "device:Plant A/PLC1",
            "a/?b/c",
            "event:device_status_changed",
        ] {
            check_pattern(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for (bad, why) in [
            ("", "empty"),
            ("a//b", "empty level"),
            ("/a", "empty level"),
            ("a/", "empty level"),
            ("a/b**", "whole level"),
            ("group:", "no path"),
            ("event:nope", "unknown event"),
            ("a\nb", "control"),
        ] {
            let e = check_pattern(bad).expect_err(bad);
            assert!(e.contains(why), "{bad}: {e}");
        }
        assert!(problem(with(&["select", "exclude"], json!(["event:device_status_changed"]))).contains("not excluded"));
    }
}
