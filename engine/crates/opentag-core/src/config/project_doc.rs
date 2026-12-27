//! `project.json` as a JSON document: what a change through the API reads, finds its way in, and writes back. The other
//! side, the typed project the engine runs, is [`loader`](super::loader).

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::path::Path;

use serde_json::{json, Value as Json};

use super::store;
use super::writes::WriteFailure;

/// The project in `dir` as a document (always an object).
pub(super) fn read(dir: &Path) -> Result<Json, WriteFailure> {
    store::project(dir).map_err(WriteFailure::from)
}

/// 409: an edit has nothing to change where there is no project.
pub(super) fn no_project() -> WriteFailure {
    WriteFailure::new(409, "there is no project here: `opentag-engine init --config <dir>` creates one")
}

/// The text of a project: indented by 2, one line per tag (a plant has tens of thousands, and a diff of the file should
/// show the tag that changed).
pub fn text(mut doc: Json) -> String {
    let mut lines: Vec<String> = Vec::new();
    // a random marker: a string of the document that only looks like one is kept as it is (below), and one that is equal to
    // a marker cannot be guessed
    let nonce = format!("@@{:x}", RandomState::new().hash_one(0x5bd1_e995_u64));
    for ch in doc.get_mut("channels").and_then(Json::as_array_mut).into_iter().flatten() {
        for dev in ch.get_mut("devices").and_then(Json::as_array_mut).into_iter().flatten() {
            for tag in dev.get_mut("tags").and_then(Json::as_array_mut).into_iter().flatten() {
                lines.push(tag.to_string());
                *tag = Json::String(format!("{nonce}:{}@@", lines.len() - 1));
            }
        }
    }
    let pretty = serde_json::to_string_pretty(&doc).unwrap_or_default();
    // One pass over the text, putting each tag line where its placeholder stands. (A `replacen` per tag copied the
    // whole text once per tag: 22,000 tags of a plant made every write take 14 to 28 s.)
    let marker = format!("\"{nonce}:");
    let mut text = String::with_capacity(pretty.len() + lines.iter().map(String::len).sum::<usize>() + 1);
    let mut rest = pretty.as_str();
    while let Some(pos) = rest.find(&marker) {
        let after = &rest[pos + marker.len()..];
        let line = after
            .find("@@\"")
            .and_then(|end| after[..end].parse::<usize>().ok().map(|i| (i, end)))
            .and_then(|(i, end)| lines.get(i).map(|l| (l, end)));
        match line {
            Some((l, end)) => {
                text.push_str(&rest[..pos]);
                text.push_str(l);
                rest = &after[end + 3..];
            }
            None => {
                // not one of ours (a string of the document that happens to start like the marker): keep it
                text.push_str(&rest[..pos + marker.len()]);
                rest = after;
            }
        }
    }
    text.push_str(rest);
    text.push('\n');
    text
}

/// The channels of the project, an empty list where it has none.
pub(super) fn channels_mut(doc: &mut Json) -> &mut Vec<Json> {
    list_mut(doc, "channels")
}

/// The list `key` of an object (the devices of a channel, the tags of a device), made where there is none.
pub(super) fn list_mut<'a>(of: &'a mut Json, key: &str) -> &'a mut Vec<Json> {
    if !of[key].is_array() {
        of[key] = json!([]);
    }
    of[key].as_array_mut().expect("made a list above")
}

/// Where the device `id` is: the index of its channel, and its own in there.
pub(super) fn locate(doc: &Json, id: &str) -> Result<(usize, usize), WriteFailure> {
    doc["channels"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .find_map(|(ci, c)| c["devices"].as_array()?.iter().position(|d| d["id"] == json!(id)).map(|di| (ci, di)))
        .ok_or_else(|| WriteFailure::new(404, format!("unknown device {id:?}")))
}

/// The device `id`, to change it.
pub(super) fn device_mut<'a>(doc: &'a mut Json, id: &str) -> Result<&'a mut Json, WriteFailure> {
    let (ci, di) = locate(doc, id)?;
    Ok(&mut doc["channels"][ci]["devices"][di])
}

/// The text `key` of every entry of the list `list` (the names of a device's tags, the paths of its groups).
pub(super) fn names(of: &Json, list: &str, key: &str) -> Vec<String> {
    of[list].as_array().into_iter().flatten().filter_map(|t| t[key].as_str().map(str::to_string)).collect()
}

/// RFC 7386: objects merge, `null` removes a key, anything else replaces. The keys that stay keep their order.
pub fn merge_patch(target: &mut Json, patch: &Json) {
    let Some(patch) = patch.as_object() else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = json!({});
    }
    let target = target.as_object_mut().expect("made an object above");
    for (key, value) in patch {
        if value.is_null() {
            target.shift_remove(key);
        } else {
            merge_patch(target.entry(key.clone()).or_insert(Json::Null), value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text as it was written before the single pass: one `replacen` per tag.
    fn text_by_replacing(mut doc: Json) -> String {
        let mut lines: Vec<String> = Vec::new();
        for ch in doc["channels"].as_array_mut().unwrap() {
            for dev in ch["devices"].as_array_mut().unwrap() {
                for tag in dev["tags"].as_array_mut().unwrap() {
                    lines.push(tag.to_string());
                    *tag = json!(format!("@@ref:{}@@", lines.len() - 1));
                }
            }
        }
        let mut text = serde_json::to_string_pretty(&doc).unwrap();
        for (i, line) in lines.iter().enumerate() {
            text = text.replacen(&format!("\"@@ref:{i}@@\""), line, 1);
        }
        text + "\n"
    }

    fn plant(channels: usize, devices: usize, tags: usize) -> Json {
        let tag = |t| json!({"name": format!("T{t}"), "address": format!("{}", 400001 + t), "dtype": "uint16"});
        let device = |d| {
            json!({"name": format!("D{d}"), "driver": "modbus_tcp", "host": "192.0.2.1", "port": 502,
                   "tags": (0..tags).map(tag).collect::<Vec<_>>()})
        };
        let channel = |c| json!({"name": format!("C{c}"), "devices": (0..devices).map(device).collect::<Vec<_>>()});
        json!({"version": 2, "channels": (0..channels).map(channel).collect::<Vec<_>>(), "excluded": []})
    }

    #[test]
    fn a_project_has_one_line_per_tag_and_its_text_is_made_in_one_pass() {
        let mut small = plant(2, 3, 4);
        small["channels"][0]["devices"][1]["tags"] = json!([]);
        assert_eq!(text(small.clone()), text_by_replacing(small));
        // a string of the document that starts like a marker survives
        let mut odd = plant(1, 1, 2);
        odd["note"] = json!("\"@@ x");
        assert!(text(odd).contains("\"@@ x"));
        // 30,000 tags: this took tens of seconds with one `replacen` per tag
        let big = plant(30, 10, 100);
        let t = std::time::Instant::now();
        let written = text(big.clone());
        assert!(t.elapsed() < std::time::Duration::from_secs(5), "took {:?}", t.elapsed());
        assert_eq!(written.matches("\"dtype\":\"uint16\"").count(), 30_000);
        assert_eq!(serde_json::from_str::<Json>(&written).unwrap(), big);
    }

    #[test]
    fn a_merge_patch_follows_rfc_7386() {
        let mut t = json!({"a": 1, "b": {"c": 2, "d": 3}, "e": [1]});
        merge_patch(&mut t, &json!({"a": null, "b": {"c": 9}, "e": [2, 3], "f": "x", "g": {"h": null}}));
        assert_eq!(t, json!({"b": {"c": 9, "d": 3}, "e": [2, 3], "f": "x", "g": {}}));
        merge_patch(&mut t, &json!([1]));
        assert_eq!(t, json!([1]), "a patch that is not an object replaces the whole");
        // a key that goes leaves the others in their order: the diff of a saved project shows the change and nothing else
        let mut t = json!({"a": 1, "b": 2, "c": 3, "d": 4});
        merge_patch(&mut t, &json!({"b": null}));
        assert_eq!(t.to_string(), r#"{"a":1,"c":3,"d":4}"#);
    }
}
