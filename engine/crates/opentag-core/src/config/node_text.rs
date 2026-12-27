//! `node.yaml` as text. The API changes one block of it, the lines of one top-level key: the rest of the file stays as it
//! is written, with its comments.
//!
//! Only the lines of the block are looked for by hand. That the edit did what it was to do, and nothing else, is seen by
//! reading the new text again: a file that is written in a way this cannot edit is refused and not damaged.

use std::ops::Range;
use std::path::Path;

use serde_json::{json, Map, Value as Json};

use super::loader::{yaml_from, NODE_FILE};

type Settings = Map<String, Json>;

pub(super) fn settings(text: &str) -> Result<Settings, String> {
    yaml_from(Path::new(NODE_FILE), text).map_err(|e| e.to_string())
}

/// What `text` has under the top-level `key`; empty when there is nothing.
pub(super) fn block(text: &str, key: &str) -> Result<Settings, String> {
    match settings(text)?.shift_remove(key) {
        None | Some(Json::Null) => Ok(Settings::new()),
        Some(Json::Object(block)) => Ok(block),
        Some(_) => Err(format!("{NODE_FILE}: {key} is not a mapping")),
    }
}

/// `text` with `block` under the top-level `key`: in the place of what is there, or at the end. An empty block takes the
/// key out.
pub(super) fn with_block(text: &str, key: &str, block: &Settings) -> Result<String, String> {
    let block = if block.is_empty() { Json::Null } else { Json::Object(block.clone()) };
    with_value(text, key, &block)
}

/// [`with_block`] for any value; `null` takes the key out.
pub(super) fn with_value(text: &str, key: &str, block: &Json) -> Result<String, String> {
    let mut wanted = settings(text)?;
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let lines = if block.is_null() {
        wanted.shift_remove(key);
        String::new()
    } else {
        wanted.insert(key.into(), block.clone());
        let lines = serde_yaml_ng::to_string(&json!({ key: block })).map_err(|e| format!("{key}: {e}"))?;
        lines.replace('\n', newline)
    };
    let new = match lines_of(text, key) {
        Some(old) => [&text[..old.start], &lines, &text[old.end..]].concat(),
        None if text.trim().is_empty() || lines.is_empty() => [text, &lines].concat(),
        None => [text.trim_end(), newline, newline, &lines].concat(),
    };
    if settings(&new).is_ok_and(|new| new == wanted) {
        Ok(new)
    } else {
        Err(format!(
            "{NODE_FILE}: {key} is not written as a block of its own there; change it in the text of the settings"
        ))
    }
}

/// Is there a comment in the lines of the top-level `key`? It is gone when the block is written again.
pub(super) fn has_comments_in(text: &str, key: &str) -> bool {
    lines_of(text, key).is_some_and(|lines| has_comments(&text[lines]))
}

/// Does YAML text have a comment (a `#` at the start of a word, outside quotes)?
pub(super) fn has_comments(yaml: &str) -> bool {
    yaml.lines().any(|line| {
        let (mut quote, mut prev) = (None::<char>, ' ');
        for c in line.chars() {
            match (quote, c) {
                (None, '\'' | '"') => quote = Some(c),
                (Some(q), c) if c == q => quote = None,
                (None, '#') if prev == ' ' || prev == '\t' => return true,
                _ => {}
            }
            prev = c;
        }
        false
    })
}

/// Where the lines of the top-level `key` are: its own and all that belong to its value. Empty lines and comments at the
/// margin count only when more of the value follows; behind it they belong to what comes next.
fn lines_of(text: &str, key: &str) -> Option<Range<usize>> {
    let mut found: Option<Range<usize>> = None;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let end = at + line.len();
        let line = line.trim_end();
        match &mut found {
            None if is_key(line, key) => found = Some(at..end),
            None => {}
            Some(_) if line.is_empty() || line.starts_with('#') => {}
            // an indented line, an item of a list, the end of a value in brackets
            Some(block) if line == "-" || line.starts_with("- ") || line.starts_with([' ', '\t', '}', ']']) => {
                block.end = end;
            }
            Some(_) => break,
        }
        at = end;
    }
    found
}

/// Is this the line of the top-level `key`?
fn is_key(line: &str, key: &str) -> bool {
    let rest = ["", "\"", "'"].iter().find_map(|quote| line.strip_prefix(&format!("{quote}{key}{quote}")));
    let value = rest.and_then(|rest| rest.trim_start().strip_prefix(':'));
    value.is_some_and(|value| value.is_empty() || value.starts_with([' ', '\t']))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(value: Json) -> Settings {
        value.as_object().unwrap().clone()
    }

    /// `text` with one connection in place of those it had.
    fn edited(text: &str) -> Result<String, String> {
        with_block(text, "connections", &map(json!({"erp": {"type": "file", "directory": "x"}})))
    }

    const NEW: &str = "connections:\n  erp:\n    type: file\n    directory: x\n";

    #[test]
    fn only_the_lines_of_the_block_change() {
        let around = |block: &str| {
            format!(
                "# my node\ninstance: t  # its name\nconnections_x: 1\n{block}\n# the api\napi:\n  # the port\n  port: 8080\n"
            )
        };
        for old in [
            "connections:\n  a: {type: file, directory: y}\n",
            "connections: {a: {type: file, directory: y}}   # all of them\n",
            "connections: {\n  a: {type: file, directory: y}\n}\n",
            "\"connections\" :\n\n# at the margin, and more of the block follows\n  a:\n    type: file\n    directory: y\n    # the last word\n",
            "connections:\n",
        ] {
            let text = around(old);
            assert_eq!(edited(&text).unwrap(), around(NEW), "{old}");
            let gone = with_block(&text, "connections", &Settings::new()).unwrap();
            assert_eq!(gone, around(""), "{old}");
        }
        let last = "instance: t\nconnections:\n  a: {type: file, directory: y}";
        assert_eq!(edited(last).unwrap(), format!("instance: t\n{NEW}"), "the last line of a file without an end");
    }

    #[test]
    fn a_file_without_the_block_gets_it_at_its_end() {
        assert_eq!(edited("instance: t\n").unwrap(), format!("instance: t\n\n{NEW}"));
        assert_eq!(edited("").unwrap(), NEW);
        assert_eq!(edited("instance: t\r\n").unwrap(), format!("instance: t\n\n{NEW}").replace('\n', "\r\n"));
        assert_eq!(with_block("instance: t\n", "connections", &Settings::new()).unwrap(), "instance: t\n");
        // a key of that name further in is another one
        assert_eq!(edited("a:\n  connections: 1\n").unwrap(), format!("a:\n  connections: 1\n\n{NEW}"));
    }

    #[test]
    fn a_file_that_cannot_be_edited_this_way_is_refused() {
        for text in [
            "{instance: t, connections: {a: {type: file, directory: y}}}\n",
            "connections:\n  a: &a {type: file, directory: y}\nother: *a\n",
            "instance: t\n...\n",
        ] {
            assert!(edited(text).unwrap_err().contains("change it in the text"), "{text}");
        }
        assert!(edited("instance: [\n").is_err(), "no YAML");
        assert!(block("connections: 3\n", "connections").unwrap_err().contains("not a mapping"));
        assert_eq!(block("instance: t\n", "connections").unwrap(), Settings::new());
    }

    #[test]
    fn a_comment_in_the_block_is_seen() {
        let has = |text: &str| has_comments_in(text, "connections");
        assert!(has("connections:\n  a: {type: file, directory: y} # why\n"));
        assert!(has("connections:\n# why\n  a: {type: file, directory: y}\n"));
        assert!(!has("# mine\nconnections:\n  a: {type: file, directory: \"y # no comment\"}\n# the next\napi:\n"));
        assert!(!has("# mine\ninstance: t\n"));
    }
}
