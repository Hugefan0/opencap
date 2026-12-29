//! `project.json` as a JSON document: what a change through the API reads, finds its way in, and writes back. The other
//! side, the typed project the engine runs, is [`loader`](super::loader).

use std::borrow::Cow;
use std::fmt::{self, Write};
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
pub fn text(doc: Json) -> String {
    let mut text = String::new();
    write(&mut text, &doc, &Whole).expect("a String takes everything");
    text
}

/// Where the channels and the devices of a document are while it is written.
pub(super) trait Parts {
    type Error: From<fmt::Error>;
    /// What stands in the list `channels` or `devices` of the document as `value`.
    fn part<'a>(&self, value: &'a Json) -> Result<Cow<'a, Json>, Self::Error>;
}

/// The document has all of it.
struct Whole;

impl Parts for Whole {
    type Error = fmt::Error;
    fn part<'a>(&self, value: &'a Json) -> Result<Cow<'a, Json>, fmt::Error> {
        Ok(Cow::Borrowed(value))
    }
}

/// [`text`] into `out`, with only one device at a time in memory where `parts` has to look them up.
pub(super) fn write<P: Parts>(out: &mut impl Write, doc: &Json, parts: &P) -> Result<(), P::Error> {
    fields::<_, P::Error>(out, doc, 0, "channels", |out, channel| {
        let channel = parts.part(channel)?;
        fields::<_, P::Error>(out, &channel, 2, "devices", |out, device| {
            let device = parts.part(device)?;
            fields(out, &device, 4, "tags", |out, tag| Ok(write!(out, "{tag}")?))
        })
    })?;
    Ok(out.write_char('\n')?)
}

/// `value` indented as `serde_json` does it, except that `item` writes what is in the list `special` of it.
fn fields<W: Write, E: From<fmt::Error>>(
    out: &mut W,
    value: &Json,
    depth: usize,
    special: &str,
    mut item: impl FnMut(&mut W, &Json) -> Result<(), E>,
) -> Result<(), E> {
    let Json::Object(object) = value else { return Ok(pretty(out, value, depth)?) };
    block(out, ['{', '}'], depth, object, |out, (key, value)| {
        write!(out, "{}: ", Quoted(key))?;
        match value {
            Json::Array(list) if key == special => block(out, ['[', ']'], depth + 1, list, &mut item),
            value => Ok(pretty(out, value, depth + 1)?),
        }
    })
}

fn pretty(out: &mut impl Write, value: &Json, depth: usize) -> fmt::Result {
    match value {
        Json::Object(object) => block(out, ['{', '}'], depth, object, |out, (key, value)| {
            write!(out, "{}: ", Quoted(key))?;
            pretty(out, value, depth + 1)
        }),
        Json::Array(list) => block(out, ['[', ']'], depth, list, |out, value| pretty(out, value, depth + 1)),
        value => write!(out, "{value}"),
    }
}

/// The entries of an object or a list, each on lines of its own; `[]` when there are none.
fn block<W: Write, T, E: From<fmt::Error>>(
    out: &mut W,
    [open, close]: [char; 2],
    depth: usize,
    entries: impl IntoIterator<Item = T>,
    mut entry: impl FnMut(&mut W, T) -> Result<(), E>,
) -> Result<(), E> {
    out.write_char(open)?;
    let mut any = false;
    for one in entries {
        out.write_str(if any { ",\n" } else { "\n" })?;
        write!(out, "{:1$}", "", 2 * (depth + 1))?;
        entry(out, one)?;
        any = true;
    }
    if any {
        write!(out, "\n{:1$}", "", 2 * depth)?;
    }
    Ok(out.write_char(close)?)
}

struct Quoted<'a>(&'a str);

impl fmt::Display for Quoted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&serde_json::to_string(self.0).map_err(|_| fmt::Error)?)
    }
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
    fn a_project_has_one_line_per_tag_and_its_text_is_that_of_serde_otherwise() {
        let mut small = plant(2, 3, 4);
        small["channels"][0]["devices"][1]["tags"] = json!([]);
        assert_eq!(text(small.clone()), text_by_replacing(small));
        // what is not as it should be is written all the same
        let mut odd = plant(1, 2, 2);
        odd["note \"q\""] = json!({"a": [], "b": {}, "c": [1.5, null, "é\n", [true, [{}]]]});
        odd["channels"][0]["devices"][0]["groups"] = json!([{"path": "A", "tags": [1, 2]}]);
        odd["channels"][0]["devices"][1]["tags"] = json!([]);
        odd["channels"][0]["devices"][1]["params"] = json!({"devices": [1], "tags": [{"x": 1}]});
        assert_eq!(text(odd.clone()), text_by_replacing(odd));
        for odd in [
            json!([]),
            json!({}),
            json!({"channels": 1}),
            json!({"channels": [1, {"devices": {"a": 1}}, {"devices": [2]}]}),
        ] {
            assert_eq!(text(odd.clone()), serde_json::to_string_pretty(&odd).unwrap() + "\n");
        }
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
