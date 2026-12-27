//! What is different between two versions of the configuration, one place at a time: `channels[Line 1].devices[Line 1/PLC].tags[Speed].address`.
//! The entries of a list go by their names, so one that was added at the front is one difference and not many.

use std::collections::HashMap;

use serde_json::{json, Value as Json};

/// More than this is told as a number: nobody reads it, and a new plant of 200,000 tags would be all of it.
pub const MOST: usize = 500;

#[derive(Debug, Default)]
pub struct Differences {
    /// `{path, old, new}` each, `null` for what is not there.
    pub list: Vec<Json>,
    /// How many more there are.
    pub more: usize,
}

impl Differences {
    pub fn between(before: &Json, after: &Json) -> Self {
        let mut found = Self::default();
        found.look(String::new(), before, after);
        found
    }

    fn add(&mut self, path: String, old: &Json, new: &Json) {
        if self.list.len() < MOST {
            self.list.push(json!({"path": path, "old": old, "new": new}));
        } else {
            self.more += 1;
        }
    }

    fn look(&mut self, path: String, before: &Json, after: &Json) {
        if before == after {
            return;
        }
        match (before, after) {
            (Json::Object(old), Json::Object(new)) => {
                let below = |key: &str| if path.is_empty() { key.to_string() } else { format!("{path}.{key}") };
                for (key, old) in old {
                    self.look(below(key), old, new.get(key).unwrap_or(&Json::Null));
                }
                for (key, new) in new.iter().filter(|(key, _)| !old.contains_key(*key)) {
                    self.look(below(key), &Json::Null, new);
                }
            }
            (Json::Array(old), Json::Array(new)) => match (by_name(old), by_name(new)) {
                (Some(old_names), Some(new_names)) => {
                    let mut same = true;
                    for (name, old) in names(old) {
                        same &= new_names.contains_key(name);
                        self.look(format!("{path}[{name}]"), old, new_names.get(name).unwrap_or(&&Json::Null));
                    }
                    for (name, new) in names(new).filter(|(name, _)| !old_names.contains_key(name)) {
                        same = false;
                        self.look(format!("{path}[{name}]"), &Json::Null, new);
                    }
                    let order = |list| names(list).map(|(name, _)| name).collect::<Vec<_>>();
                    if same && order(old) != order(new) {
                        self.add(path, &json!(order(old)), &json!(order(new)));
                    }
                }
                _ => self.add(path, before, after),
            },
            _ => self.add(path, before, after),
        }
    }
}

fn name_of(entry: &Json) -> Option<&str> {
    ["id", "name"].iter().find_map(|key| entry.get(key)?.as_str())
}

fn names(list: &[Json]) -> impl Iterator<Item = (&str, &Json)> {
    list.iter().filter_map(|entry| Some((name_of(entry)?, entry)))
}

/// The entries by their names; `None` when one has none, or two have the same.
fn by_name(list: &[Json]) -> Option<HashMap<&str, &Json>> {
    let found: HashMap<&str, &Json> = names(list).collect();
    (found.len() == list.len()).then_some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(before: Json, after: Json) -> Vec<String> {
        Differences::between(&before, &after).list.iter().map(|d| d["path"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn a_difference_has_the_place_it_is_at() {
        let project = |speed: &str, more: Json| {
            let mut tags = vec![json!({"name": "Speed", "address": speed})];
            tags.extend(more.as_array().cloned().unwrap_or_default());
            json!({"channels": [{"name": "L", "devices": [{"id": "L/P", "tags": tags}]}]})
        };
        let place = "channels[L].devices[L/P].tags";
        assert_eq!(paths(project("1", json!([])), project("2", json!([]))), [format!("{place}[Speed].address")]);
        let more = project("1", json!([{"name": "New", "address": "3"}]));
        assert_eq!(paths(project("1", json!([])), more.clone()), [format!("{place}[New]")]);
        assert_eq!(paths(more, project("1", json!([]))), [format!("{place}[New]")]);
        assert!(paths(project("1", json!([])), project("1", json!([]))).is_empty());
        assert_eq!(paths(json!({"a": [1, 2]}), json!({"a": [2, 1]})), ["a"]);
        assert_eq!(paths(json!({"a": [{"id": "x"}, {"id": "y"}]}), json!({"a": [{"id": "y"}, {"id": "x"}]})), ["a"]);
    }

    #[test]
    fn a_long_list_is_cut_and_says_so() {
        let many = |n: usize| json!((0..n).map(|i| json!({"id": i.to_string()})).collect::<Vec<_>>());
        let found = Differences::between(&json!({"l": []}), &json!({"l": many(MOST + 7)}));
        assert_eq!((found.list.len(), found.more), (MOST, 7));
    }
}
