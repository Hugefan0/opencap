//! The lines that go to the event log (INFO and above), read from the sources. `schema/events.json` has an entry for each of them,
//! and `crates/opentag-core/tests/event_catalogue.rs` compares the two.
//!
//! [`logged`] sees `info!`, `warn!` and `error!`, with or without `tracing::` before them, and a `macro_rules!` of the same file
//! that makes one of them. Every other way to write a line is no way around the catalogue: it is an [`Found::unreadable`].

use std::path::{Path, PathBuf};

use crate::guard::{self, Packages, Source};

/// A place that writes a line.
#[derive(Debug, Clone, PartialEq)]
pub struct Site {
    /// `drivers/s7/src/lib.rs:232`
    pub at: String,
    pub level: &'static str,
    pub name: Name,
    /// Without a field `event`, which is the [`Name`].
    pub fields: Vec<Field>,
}

/// The name on the line: the message, or what a field `event` says, which goes before it (`opentag-engine/src/logging.rs`).
#[derive(Debug, Clone, PartialEq)]
pub enum Name {
    Known(String),
    /// The field `event` has a value that only the running program knows; the message is the one given here.
    Dynamic(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub name: String,
    /// What it is when the source says it in a string.
    pub literal: Option<String>,
}

#[derive(Debug, Default)]
pub struct Found {
    pub sites: Vec<Site>,
    /// Lines of the log that this module cannot read, each with its place and the reason.
    pub unreadable: Vec<String>,
}

/// The sources of every crate a release is made of. Their names begin at the workspace: `north/alarms/src/lib.rs`.
pub fn release_sources() -> Vec<Source> {
    let test_tools = ["opentag-testkit", "opentag-conformance", "opentag-ab-server"];
    let packages = Packages::read();
    let mut all = Vec::new();
    for (name, dir) in packages.crates() {
        if !test_tools.contains(&name) {
            let folder = below_the_workspace(&dir);
            all.extend(
                guard::sources(&dir).into_iter().map(|f| Source { name: format!("{folder}/src/{}", f.name), ..f }),
            );
        }
    }
    all
}

/// Every string in the code of the tests of all crates, with its file.
pub fn strings_of_tests() -> Vec<(String, String)> {
    let mut found = Vec::new();
    for (_, dir) in Packages::read().crates() {
        let folder = below_the_workspace(&dir);
        let compiled = guard::sources(&dir);
        for path in guard::all_rust_files(&dir.join("src")) {
            let name = guard::name_below(&dir.join("src"), &path);
            let (code, strings) = guard::numbered(&guard::read(&path));
            // a file that is not in a release is all test
            let release = match compiled.iter().any(|f| f.name == name) {
                true => guard::without_tests(&code),
                false => String::new(),
            };
            let released = numbers(&release);
            let of_tests = strings.into_iter().enumerate().filter(|(n, _)| !released.contains(n));
            found.extend(of_tests.map(|(_, s)| (format!("{folder}/src/{name}"), s)));
        }
        if dir.join("tests").is_dir() {
            for path in guard::all_rust_files(&dir.join("tests")) {
                let name = format!("{folder}/tests/{}", guard::name_below(&dir.join("tests"), &path));
                found.extend(guard::numbered(&guard::read(&path)).1.into_iter().map(|s| (name.clone(), s)));
            }
        }
    }
    found
}

fn below_the_workspace(dir: &Path) -> String {
    let parts: Vec<_> = dir.components().rev().take(2).map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    parts.into_iter().rev().collect::<Vec<_>>().join("/")
}

/// The numbers [`guard::numbered`] put into the strings of `code`.
fn numbers(code: &str) -> Vec<usize> {
    code.split('"').skip(1).step_by(2).filter_map(|n| n.parse().ok()).collect()
}

/// The strings of `file` that are in a release, in their order.
pub fn strings_of(file: &Source) -> Vec<String> {
    let (code, strings) = guard::numbered(&file.text);
    numbers(&guard::without_tests(&code)).into_iter().map(|n| strings[n].clone()).collect()
}

const LEVELS: [&str; 3] = ["info", "warn", "error"];

/// The lines `files` write to the event log.
pub fn logged(files: &[Source]) -> Found {
    let mut found = Found::default();
    for file in files {
        let (code, strings) = guard::numbered(&file.text);
        let mut reader = File { name: &file.name, strings: &strings, found: &mut found };
        reader.read(&guard::without_tests(&code));
    }
    found
}

struct File<'a> {
    name: &'a str,
    strings: &'a [String],
    found: &'a mut Found,
}

impl File<'_> {
    fn read(&mut self, code: &str) {
        for (n, line) in code.lines().enumerate() {
            let renamed = line.contains("tracing::")
                && line.replace(" as _", "").contains(" as ")
                && line.trim_start().contains("use ");
            for (odd, word) in [
                (renamed, "a name of `tracing` under another name"),
                (line.contains("Event::dispatch("), "`Event::dispatch`"),
                (line.contains("#[instrument") || line.contains("tracing::instrument"), "`#[instrument]`"),
            ] {
                if odd {
                    self.unreadable(n + 1, word);
                }
            }
        }
        let code = self.macros(code);
        self.sites(&code, None);
    }

    fn unreadable(&mut self, line: usize, why: &str) {
        self.found.unreadable.push(format!("{}:{line}: {why}", self.name));
    }

    /// Reads the macros of the file that write a line, where they are called, and gives back the code without them.
    fn macros(&mut self, code: &str) -> String {
        let mut code = code.to_string();
        while let Some(start) = code.find("macro_rules!") {
            let line = line_of(&code, start);
            let open = start + code[start..].find(['{', '(', '[']).expect("a macro has a body");
            let end = open + guard::closing(&code[open..]);
            let name = code[start + "macro_rules!".len()..open].trim().to_string();
            let body = code[open + 1..end - 1].to_string();
            code.replace_range(start..end, &"\n".repeat(body.matches('\n').count()));
            let writes = calls(&body).iter().any(|c| c.name.starts_with('$') || is_log(c.name));
            if !writes {
                continue;
            }
            let Some((parameters, made)) = the_only_rule(&body) else {
                self.unreadable(line, &format!("`{name}!` writes to the log and has more than one simple rule"));
                continue;
            };
            let uses: Vec<(usize, String)> = calls(&code)
                .iter()
                .filter(|c| c.name == name)
                .map(|c| (line_of(&code, c.at), c.arguments.to_string()))
                .collect();
            if uses.is_empty() {
                self.unreadable(line, &format!("`{name}!` writes to the log, and this file does not call it"));
            }
            for (at, arguments) in uses {
                let arguments = split(&arguments);
                if arguments.len() != parameters.len() {
                    self.unreadable(at, &format!("`{name}!` is called with other arguments than it has"));
                    continue;
                }
                let mut line = made.clone();
                for (parameter, argument) in parameters.iter().zip(arguments) {
                    line = line.replace(parameter, argument);
                }
                self.sites(&line, Some(at));
            }
        }
        code
    }

    /// The lines `code` writes; all of them at the line `at` when it was made by a macro.
    fn sites(&mut self, code: &str, at: Option<usize>) {
        for call in calls(code) {
            let line = at.unwrap_or_else(|| line_of(code, call.at));
            if let Some(level) = LEVELS.iter().find(|l| **l == call.name) {
                match self.site(level, call.arguments, line) {
                    Ok(site) => self.found.sites.push(site),
                    Err(why) => self.unreadable(line, &why),
                }
            } else if is_log(call.name) || call.name.starts_with('$') {
                self.unreadable(line, &format!("`{}!`: use `info!`, `warn!` or `error!`", call.name));
            }
        }
    }

    fn site(&self, level: &str, arguments: &str, line: usize) -> Result<Site, String> {
        let (mut fields, mut message) = (Vec::new(), None);
        for argument in split(arguments) {
            if let Some(text) = self.literal(argument) {
                message = Some(text);
                break; // what follows is put into the message
            }
            let (name, value) = match argument.split_once('=') {
                Some((name, value)) => (name.trim(), value.trim()),
                None => (argument.trim_start_matches(['%', '?']), argument),
            };
            if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
                return Err(format!("`{argument}` is not a field this guard can read"));
            }
            fields.push(Field { name: name.into(), literal: self.literal(value) });
        }
        let event = fields.iter().position(|f| f.name == "event").map(|n| fields.remove(n));
        let name = match (event, message) {
            (Some(Field { literal: Some(name), .. }), _) | (None, Some(name)) => Name::Known(name),
            (Some(_), message) => Name::Dynamic(message.unwrap_or_default()),
            (None, None) => return Err("a line without a name".into()),
        };
        let level = match level {
            "warn" => "warning",
            "error" => "error",
            _ => "info",
        };
        Ok(Site { at: format!("{}:{line}", self.name), level, name, fields })
    }

    /// What the string says that `code` is and nothing else.
    fn literal(&self, code: &str) -> Option<String> {
        let number = code.trim_start_matches('r').strip_prefix('"')?.strip_suffix('"')?;
        self.strings.get(number.parse::<usize>().ok()?).cloned()
    }
}

/// A macro that writes to the log and is not at one of the levels by its name.
fn is_log(name: &str) -> bool {
    LEVELS.contains(&name) || matches!(name, "event" | "log")
}

struct Call<'a> {
    name: &'a str,
    /// Where its name begins.
    at: usize,
    arguments: &'a str,
}

/// The macros `code` calls, those in the arguments of another one, too. `$level!` keeps its `$`.
fn calls(code: &str) -> Vec<Call<'_>> {
    let mut found = Vec::new();
    for (bang, _) in code.match_indices('!') {
        let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
        let at = bang - code[..bang].chars().rev().take_while(|c| word(*c)).map(char::len_utf8).sum::<usize>();
        let after = &code[bang + 1..];
        let open = after.len() - after.trim_start().len();
        if at < bang && after[open..].starts_with(['(', '[', '{']) {
            let end = open + guard::closing(&after[open..]);
            found.push(Call { name: &code[at..bang], at, arguments: &after[open + 1..end - 1] });
        }
    }
    found
}

/// The parameters of a macro (`$level`) and what it makes, when it has one rule and nothing in it is repeated.
fn the_only_rule(body: &str) -> Option<(Vec<String>, String)> {
    let body = body.trim();
    let end = guard::closing(body);
    let made = body[end..].trim_start().strip_prefix("=>")?.trim_start();
    let (made, rest) = made.split_at(guard::closing(made));
    if !matches!(rest.trim(), "" | ";") || body.contains("$(") {
        return None;
    }
    let parameters = split(&body[1..end - 1]).into_iter().map(|p| Some(p.split_once(':')?.0.trim().to_string()));
    Some((parameters.collect::<Option<_>>()?, made[1..made.len() - 1].to_string()))
}

/// The arguments between commas; a comma in a bracket is part of one.
fn split(arguments: &str) -> Vec<&str> {
    let (mut parts, mut start, mut depth) = (Vec::new(), 0, 0);
    for (i, c) in arguments.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(arguments[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(arguments[start..].trim());
    parts.retain(|p| !p.is_empty());
    parts
}

fn line_of(code: &str, at: usize) -> usize {
    code[..at].matches('\n').count() + 1
}

/// The folder of the repository, for what is kept beside `engine/` (`schema/events.json`).
pub fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Found {
        logged(&[Source { name: "a.rs".into(), text: text.into(), code: String::new() }])
    }

    fn known(found: &Found) -> Vec<(&str, &str, Vec<&str>)> {
        assert!(found.unreadable.is_empty(), "{:?}", found.unreadable);
        let name = |s: &'_ Site| match &s.name {
            Name::Known(n) | Name::Dynamic(n) => n.clone().leak() as &str,
        };
        found.sites.iter().map(|s| (s.level, name(s), s.fields.iter().map(|f| f.name.as_str()).collect())).collect()
    }

    #[test]
    fn a_line_is_read_with_its_level_its_name_and_its_fields() {
        let found = read(
            r#"
use tracing::{info, warn};
fn a() {
    // warn!("not this")
    info!("a.b");
    warn!(device = %d.id, n = f(1, 2), %error, ?tags, reason = "timeout", "a.c, (d");
    tracing::error!(
        ms = 3u64,
        "a.d {} \
         more", x
    );
}
#[cfg(test)]
mod tests { fn a() { warn!("a.test") } }
"#,
        );
        assert_eq!(
            known(&found),
            [
                ("info", "a.b", vec![]),
                ("warning", "a.c, (d", vec!["device", "n", "error", "tags", "reason"]),
                ("error", "a.d {} more", vec!["ms"]),
            ]
        );
        assert_eq!(found.sites[1].at, "a.rs:6");
        assert_eq!(found.sites[1].fields[4].literal.as_deref(), Some("timeout"));
        assert_eq!(found.sites[1].fields[0].literal, None);
    }

    #[test]
    fn a_field_called_event_is_the_name() {
        let found = read(
            r#"fn a() { warn!(event = "a.b", n, "free text"); info!(event = e.as_str(), "a.many"); info!(event, "x"); }"#,
        );
        assert_eq!(found.sites[0].name, Name::Known("a.b".into()));
        assert_eq!(found.sites[1].name, Name::Dynamic("a.many".into()));
        assert_eq!(found.sites[2].name, Name::Dynamic("x".into()));
        assert!(found.sites.iter().all(|s| s.fields.iter().all(|f| f.name != "event")));
    }

    #[test]
    fn a_macro_of_the_file_is_read_where_it_is_called() {
        let text = r#"
macro_rules! line {
    ($level:ident, $name:literal) => {
        tracing::$level!(tag = %r.key, $name)
    };
}
fn a() {
    line!(warn, "a.b");
    line!(info, "a.c");
}
macro_rules! number { ($($x:tt)*) => { f($($x)*) }; }
"#;
        let found = read(text);
        assert_eq!(known(&found), [("warning", "a.b", vec!["tag"]), ("info", "a.c", vec!["tag"])]);
        assert_eq!(found.sites[0].at, "a.rs:8");
    }

    #[test]
    fn no_other_way_to_write_a_line_goes_unseen() {
        for text in [
            r#"fn a() { tracing::event!(tracing::Level::WARN, "a.b"); }"#,
            r#"fn a() { event!(Level::INFO, "a.b"); }"#,
            r#"fn a() { log::log!(level, "a.b"); }"#,
            r#"fn a() { info!(target: "x", "a.b"); }"#,
            r#"fn a() { info!({ a = 1 }, "a.b"); }"#,
            r#"fn a() { info!(n = 1); }"#,
            r#"use tracing::warn as say;"#,
            r#"use tracing::{info, warn as say};"#,
            r#"#[tracing::instrument(err)] fn a() {}"#,
            r#"fn a() { Event::dispatch(m, v) }"#,
            r#"macro_rules! l { ($($t:tt)*) => { warn!($($t)*) }; } fn a() { l!("a.b") }"#,
            r#"macro_rules! l { () => { warn!("a.b") }; }"#,
            r#"macro_rules! l { (a) => { warn!("a.b") }; (b) => { f() }; } fn a() { l!(a) }"#,
        ] {
            let found = read(text);
            assert!(!found.unreadable.is_empty() && found.sites.is_empty(), "{text}: {found:?}");
        }
    }

    #[test]
    fn the_strings_of_tests_are_those_no_release_has() {
        let here = file!().rsplit(['/', '\\']).next().unwrap();
        let strings = strings_of_tests();
        let has = |s: &str| strings.iter().any(|(file, text)| file.ends_with(here) && text == s);
        assert!(has("a.rs:6"));
        // in two parts, or it would be in a test: here
        assert!(!has(&["a line without", "a name"].join(" ")));
    }
}
