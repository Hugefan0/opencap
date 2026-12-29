//! Guards over source code (ADR-0008, CONTRIBUTING rule 1). The rest of this crate measures on the wire that nothing is written
//! to a PLC; a guard reads it in the code: it fails when a crate names something that is forbidden there, whether or not a test
//! ever gets to it.
//!
//! A guard looks at [`Source::code`], what a release is made of: every file in every folder, to its last line, without comments,
//! the text of strings and what is compiled for tests only.
//!
//! - [`sources`] reads a crate and [`sources_in`] all crates in a folder of the workspace; for a driver that can write,
//!   [`read_path`] is what a build without the feature `writes` has and [`write_path`] the files the feature adds;
//! - [`assert_never_named`] is the usual check, [`named_in`] and [`count`] tell where something is used, and how often;
//! - [`Packages`] knows what a crate is built from.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

/// A Rust source file.
#[derive(Debug, Clone)]
pub struct Source {
    /// Its path below the `src` of its crate, with `/`; from [`sources_in`], below the workspace.
    pub name: String,
    /// The whole file, with `\n` at the end of a line whatever the checkout has.
    pub text: String,
    /// What is compiled of it: see the module. A line of it is the line of the same number in `text`.
    pub code: String,
}

impl Source {
    /// The code of the item that starts with `start` (`pub enum Request {`).
    pub fn item(&self, start: &str) -> &str {
        let at = self.code.find(start).unwrap_or_else(|| panic!("{} has no `{start}`", self.name));
        let item = &self.code[at..];
        &item[..item_end(item)]
    }

    /// The names of the variants of the enum `name`.
    pub fn variants(&self, name: &str) -> Vec<&str> {
        // rustfmt starts each on a line of its own, four spaces in
        let lines = self.item(&format!("enum {name} {{")).lines().filter_map(|l| l.strip_prefix("    "));
        let names = lines.filter(|l| l.starts_with(char::is_alphabetic));
        names.map(|l| l.split(|c: char| !c.is_alphanumeric()).next().unwrap_or(l)).collect()
    }
}

/// The sources of the crate in the folder `crate_dir`, which is `env!("CARGO_MANIFEST_DIR")` in its own tests.
pub fn sources(crate_dir: impl AsRef<Path>) -> Vec<Source> {
    compiled(&crate_dir.as_ref().join("src"), &[TESTS])
}

/// The sources of a driver as a build without the feature `writes` has them (RFC 0002 section 10). What only the feature brings is
/// not in them, so what should have been behind it and is not can be seen here.
pub fn read_path(crate_dir: impl AsRef<Path>) -> Vec<Source> {
    compiled(&crate_dir.as_ref().join("src"), &[TESTS, WRITES])
}

/// The files of a driver that only the feature `writes` brings: its write path.
pub fn write_path(crate_dir: impl AsRef<Path>) -> Vec<Source> {
    let read = read_path(&crate_dir);
    let mut files = sources(&crate_dir);
    files.retain(|f| read.iter().all(|r| r.name != f.name));
    files
}

/// The sources of all crates in a folder of the workspace (`north`). Their names begin with it: `north/alarms/src/lib.rs`.
pub fn sources_in(folder: &str) -> Vec<Source> {
    let crates = std::fs::read_dir(workspace().join(folder)).unwrap_or_else(|e| panic!("{folder}: {e}"));
    let mut names: Vec<String> =
        crates.map(|e| e.expect("a crate").file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names.retain(|name| workspace().join(folder).join(name).join("Cargo.toml").is_file());
    let of_crate = |name: &String| {
        let files = sources(workspace().join(folder).join(name));
        files.into_iter().map(|f| Source { name: format!("{folder}/{name}/src/{}", f.name), ..f }).collect::<Vec<_>>()
    };
    names.iter().flat_map(of_crate).collect()
}

/// The folder of the workspace, `engine/`.
fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Fails when the code of one of `files` names one of `words`. `rule` is what is broken then.
pub fn assert_never_named(files: &[Source], words: &[&str], rule: &str) {
    let mut broken = Vec::new();
    for file in files {
        for (n, line) in file.code.lines().enumerate() {
            for word in words.iter().filter(|w| line.contains(**w)) {
                broken.push(format!("{}:{}: `{word}`", file.name, n + 1));
            }
        }
    }
    assert!(broken.is_empty(), "{rule}, but the code names\n  {}", broken.join("\n  "));
}

/// The files whose code names `word`, each with how often it does.
pub fn count<'a>(files: &'a [Source], word: &str) -> Vec<(&'a str, usize)> {
    let of = |f: &'a Source| (f.name.as_str(), f.code.matches(word).count());
    files.iter().map(of).filter(|(_, n)| *n > 0).collect()
}

/// The files whose code names `word`.
pub fn named_in<'a>(files: &'a [Source], word: &str) -> Vec<&'a str> {
    count(files, word).into_iter().map(|(name, _)| name).collect()
}

/// The file called `name`.
pub fn file<'a>(files: &'a [Source], name: &str) -> &'a Source {
    files.iter().find(|f| f.name == name).unwrap_or_else(|| panic!("no source file is called {name}"))
}

// ------------------------------------------------------------------------------------------- from text to code

/// Before what is compiled for tests only, and before what only the feature `writes` brings. Another form of either (inside an
/// `all(…)`, say) stays in the code, and a guard sees it.
const TESTS: &str = "#[cfg(test)]";
const WRITES: &str = "#[cfg(feature = \"writes\")]";

/// The Rust files below `src`, without what is behind one of `gates`; a module in a file of its own can be, too.
fn compiled(src: &Path, gates: &[&str]) -> Vec<Source> {
    let paths = all_rust_files(src);
    let (mut found, mut left_out) = (Vec::new(), Vec::new());
    for path in paths {
        let text = read(&path);
        let mut code = without_prose(&text);
        assert_brackets(&code, &path);
        // the modules of a file are beside `lib.rs`, `main.rs` and `mod.rs`, and in a folder of its name for every other one
        let home = match path.file_stem().and_then(|s| s.to_str()) {
            Some("lib" | "main" | "mod") => path.parent().unwrap_or(src).to_path_buf(),
            _ => path.with_extension(""),
        };
        for gate in gates {
            let (rest, modules) = without(&code, gate);
            left_out.extend(modules.iter().flat_map(|m| [home.join(m), home.join(m).with_extension("rs")]));
            code = rest;
        }
        assert_brackets(&code, &path);
        found.push((path, text, code));
    }
    found.retain(|(path, ..)| !left_out.iter().any(|l| path.starts_with(l)));
    found.into_iter().map(|(path, text, code)| Source { name: name_below(src, &path), text, code }).collect()
}

/// The path of a file below `dir`, with `/`.
pub(crate) fn name_below(dir: &Path, path: &Path) -> String {
    path.strip_prefix(dir).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

/// A source file, with `\n` at the end of a line.
pub(crate) fn read(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    text.replace("\r\n", "\n")
}

pub(crate) fn all_rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    rust_files(dir, &mut paths);
    assert!(!paths.is_empty(), "{} has no Rust file", dir.display());
    paths.sort();
    paths
}

fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    for path in entries.map(|e| e.expect("a folder that can be read").path()) {
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push(path);
        }
    }
}

/// The brackets of code are in pairs. When they are not, the scanner lost its way, and a guard that goes on would see too little.
fn assert_brackets(code: &str, path: &Path) {
    let mut open = Vec::new();
    for (n, line) in code.lines().enumerate() {
        for c in line.chars() {
            let pair = match c {
                '(' | '[' | '{' => {
                    open.push(c);
                    continue;
                }
                ')' => '(',
                ']' => '[',
                '}' => '{',
                _ => continue,
            };
            assert!(open.pop() == Some(pair), "{}:{}: the guard cannot read this `{c}`", path.display(), n + 1);
        }
    }
    assert!(open.is_empty(), "{}: the guard does not find the end of {open:?}", path.display());
}

/// The code of `text` with a number in the place of what is inside each string, and what is inside them, by that number. For a
/// guard that has to know what a string says; brackets and commas in it are still out of the way.
pub(crate) fn numbered(text: &str) -> (String, Vec<String>) {
    let mut strings = Vec::new();
    let code = without_comments(text, &mut |inside| {
        strings.push(inside);
        (strings.len() - 1).to_string()
    });
    (code, strings)
}

/// `code` without what is compiled for tests only.
pub(crate) fn without_tests(code: &str) -> String {
    without(code, TESTS).0
}

/// `text` without comments and without what is inside strings and character literals; the name of a feature stays. So do the line
/// breaks in all of them.
fn without_prose(text: &str) -> String {
    without_comments(text, &mut |_| String::new())
}

/// The same, with what `string` makes of the inside of each string.
fn without_comments(text: &str, string: &mut dyn FnMut(String) -> String) -> String {
    let c: Vec<char> = text.chars().collect();
    let mut code = String::with_capacity(text.len());
    let mut i = 0;
    while i < c.len() {
        let after_a_name = i > 0 && (c[i - 1].is_alphanumeric() || c[i - 1] == '_');
        let (end, stays) = match (c[i], c.get(i + 1)) {
            ('/', Some('/')) => (line_end(&c, i), String::new()),
            ('/', Some('*')) => (comment_end(&c, i), " ".into()),
            ('"', _) if !code.ends_with("feature = ") => {
                let end = string_end(&c, i);
                (end, format!("\"{}\"", string(unescaped(&c[i + 1..end - 1]))))
            }
            ('r', Some('"' | '#')) if !after_a_name || matches!(c[i - 1], 'b' | 'c') => match raw_string_end(&c, i) {
                Some(end) => {
                    let raw: String = c[i + 1..end].iter().collect();
                    (end, format!("r\"{}\"", string(raw.trim_matches('#').trim_matches('"').into())))
                }
                None => (i + 1, "r".into()),
            },
            ('\'', _) => match char_end(&c, i) {
                Some(end) => (end, "''".into()),
                None => (i + 1, "'".into()),
            },
            ('"', _) => {
                let end = string_end(&c, i);
                code.extend(&c[i..end]);
                i = end;
                continue;
            }
            (other, _) => {
                code.push(other);
                i += 1;
                continue;
            }
        };
        code.push_str(&stays);
        code.extend(c[i..end].iter().filter(|c| **c == '\n'));
        i = end;
    }
    code
}

fn line_end(c: &[char], start: usize) -> usize {
    c[start..].iter().position(|c| *c == '\n').map_or(c.len(), |n| start + n)
}

/// After a block comment, which can have others inside it.
fn comment_end(c: &[char], start: usize) -> usize {
    let (mut i, mut depth) = (start, 0);
    while i + 1 < c.len() {
        match (c[i], c[i + 1]) {
            ('/', '*') => depth += 1,
            ('*', '/') => depth -= 1,
            _ => {
                i += 1;
                continue;
            }
        }
        i += 2;
        if depth == 0 {
            return i;
        }
    }
    c.len()
}

/// After the string whose opening quote is at `start`.
fn string_end(c: &[char], start: usize) -> usize {
    let mut i = start + 1;
    while i < c.len() {
        match c[i] {
            '\\' => i += 2,
            '"' => return i + 1,
            _ => i += 1,
        }
    }
    c.len()
}

/// What a string says whose text in the source is `c`. Only the escapes a sentence can have; another one loses its backslash.
fn unescaped(c: &[char]) -> String {
    let (mut says, mut i) = (String::new(), 0);
    while i < c.len() {
        match (c[i], c.get(i + 1)) {
            ('\\', Some('\n')) => {
                i += 1;
                while c.get(i).is_some_and(|c| c.is_whitespace()) {
                    i += 1;
                }
                continue;
            }
            ('\\', Some(escaped)) => {
                says.push(if *escaped == 'n' { '\n' } else { *escaped });
                i += 2;
                continue;
            }
            (other, _) => says.push(other),
        }
        i += 1;
    }
    says
}

/// After the raw string whose `r` is at `start`; `None` when it starts something else (`r#type`).
fn raw_string_end(c: &[char], start: usize) -> Option<usize> {
    let hashes = c[start + 1..].iter().take_while(|c| **c == '#').count();
    let open = start + 1 + hashes;
    if c.get(open) != Some(&'"') {
        return None;
    }
    let closes = |i: usize| c[i] == '"' && c[i + 1..].iter().take(hashes).filter(|c| **c == '#').count() == hashes;
    (open + 1..c.len()).find(|i| closes(*i)).map(|i| i + 1 + hashes)
}

/// After the character literal whose quote is at `start`; `None` for a lifetime or a label.
fn char_end(c: &[char], start: usize) -> Option<usize> {
    if c.get(start + 1) == Some(&'\\') {
        return (start + 3..c.len()).find(|i| c[*i] == '\'').map(|i| i + 1);
    }
    (c.get(start + 2) == Some(&'\'')).then_some(start + 3)
}

/// `code` without the items that have the attribute `gate`, and the names of those that are a module in a file of its own.
fn without(code: &str, gate: &str) -> (String, Vec<String>) {
    let (mut kept, mut modules, mut rest) = (String::with_capacity(code.len()), Vec::new(), code);
    while let Some(at) = rest.find(gate) {
        let (before, from) = rest.split_at(at);
        let (item, after) = from[gate.len()..].split_at(item_end(&from[gate.len()..]));
        kept.push_str(before);
        kept.extend(item.chars().filter(|c| *c == '\n'));
        modules.extend(item.split_once("mod ").and_then(|(_, m)| m.strip_suffix(';')).map(|m| m.trim().to_string()));
        rest = after;
    }
    kept.push_str(rest);
    (kept, modules)
}

/// Where the item ends that starts `code`, its attributes included. When in doubt this is too early and never too late: a guard
/// must rather see too much than too little.
fn item_end(code: &str) -> usize {
    let mut start = 0;
    loop {
        start += code[start..].len() - code[start..].trim_start().len();
        if !code[start..].starts_with("#[") {
            break;
        }
        start += 1 + closing(&code[start + 1..]);
    }
    let mut words = after_visibility(&code[start..]).split(|c: char| !c.is_alphanumeric() && c != '_');
    let (first, second) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    let ends_with = match first {
        "use" | "static" | "type" | "let" => End::Semicolon,
        "const" if second != "fn" => End::Semicolon,
        "extern" if second == "crate" => End::Semicolon,
        "fn" | "async" | "unsafe" | "const" | "extern" | "mod" | "impl" | "struct" | "enum" | "trait" => End::Block,
        // a field, an argument, an arm, a statement
        _ => End::BlockOrComma,
    };
    let mut i = start;
    while let Some(c) = code[i..].chars().next() {
        match c {
            '(' | '[' | '{' => {
                i += closing(&code[i..]);
                if c == '{' && ends_with != End::Semicolon {
                    return i;
                }
            }
            ';' => return i + 1,
            ',' if ends_with == End::BlockOrComma => return i + 1,
            ')' | ']' | '}' => return i,
            _ => i += c.len_utf8(),
        }
    }
    code.len()
}

/// What an item ends with. A semicolon always ends it.
#[derive(PartialEq)]
enum End {
    Semicolon,
    Block,
    BlockOrComma,
}

fn after_visibility(item: &str) -> &str {
    match item.strip_prefix("pub").map(str::trim_start) {
        Some(rest) if rest.starts_with('(') => rest[closing(rest)..].trim_start(),
        Some(rest) => rest,
        None => item,
    }
}

/// After the bracket that closes the one `code` starts with ([`assert_brackets`] saw that there is one).
pub(crate) fn closing(code: &str) -> usize {
    let mut depth = 0;
    for (i, c) in code.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return i + 1;
        }
    }
    code.len()
}

// ------------------------------------------------------------------------------------------------ the crates

/// The crates of the workspace and what they are built from, as `cargo metadata` tells.
pub struct Packages(Value);

impl Packages {
    pub fn read() -> Packages {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let out = Command::new(cargo)
            .args(["metadata", "--format-version", "1", "--locked", "--manifest-path"])
            .arg(workspace().join("Cargo.toml"))
            .output()
            .expect("cargo metadata runs");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        Packages(serde_json::from_slice(&out.stdout).expect("metadata is JSON"))
    }

    fn all(&self) -> &[Value] {
        self.0["packages"].as_array().expect("packages")
    }

    fn package(&self, name: &str) -> &Value {
        self.all().iter().find(|p| p["name"] == name).unwrap_or_else(|| panic!("no package is called {name}"))
    }

    /// The names of the crates in a folder of the workspace (`north`).
    pub fn in_folder(&self, folder: &str) -> Vec<&str> {
        let here = |p: &&Value| {
            let manifest = p["manifest_path"].as_str().unwrap_or("").replace('\\', "/");
            p["source"].is_null() && manifest.rsplit('/').nth(2) == Some(folder)
        };
        self.all().iter().filter(here).filter_map(|p| p["name"].as_str()).collect()
    }

    /// Every crate of the workspace, wherever it is, with its folder; not what others wrote (`vendor`).
    pub fn crates(&self) -> Vec<(&str, PathBuf)> {
        let folder = |p: &Value| Path::new(p["manifest_path"].as_str().unwrap_or("")).parent().map(Path::to_path_buf);
        let ours = |p: &&Value| p["source"].is_null();
        let mut found: Vec<(&str, PathBuf)> =
            self.all().iter().filter(ours).filter_map(|p| Some((p["name"].as_str()?, folder(p)?))).collect();
        found.retain(|(_, dir)| !dir.components().any(|c| c.as_os_str() == "vendor"));
        found.sort();
        found
    }

    /// Everything the crate `name` is built from, directly or not. A dev-dependency is not among it: no release has it.
    pub fn built_from(&self, name: &str) -> BTreeSet<&str> {
        let nodes = self.0["resolve"]["nodes"].as_array().expect("nodes");
        let mut ids = vec![self.package(name)["id"].as_str().expect("id")];
        let mut seen = BTreeSet::new();
        while let Some(id) = ids.pop() {
            if seen.insert(id) {
                let node = nodes.iter().find(|n| n["id"] == id).expect("a node for every package");
                let is_normal =
                    |d: &&Value| d["dep_kinds"].as_array().is_some_and(|k| k.iter().any(|k| k["kind"].is_null()));
                let deps = node["deps"].as_array().expect("deps").iter();
                ids.extend(deps.filter(is_normal).filter_map(|d| d["pkg"].as_str()));
            }
        }
        let part = |p: &&Value| p["id"].as_str().is_some_and(|id| seen.contains(id));
        self.all().iter().filter(part).filter_map(|p| p["name"].as_str()).filter(|n| *n != name).collect()
    }

    /// The crates of the workspace that name `dependency` in their `Cargo.toml`, for tests and for one platform included.
    pub fn that_name(&self, dependency: &str) -> Vec<&str> {
        let names = |krate: &str| {
            let dependencies = self.package(krate)["dependencies"].as_array().expect("dependencies");
            dependencies.iter().any(|d| d["name"] == dependency)
        };
        self.crates().into_iter().map(|(krate, _)| krate).filter(|krate| names(krate)).collect()
    }

    /// The features the crate `name` has, each with what it switches on.
    pub fn features(&self, name: &str) -> Vec<(&str, Vec<&str>)> {
        let features = self.package(name)["features"].as_object().expect("features").iter();
        features.map(|(feature, on)| (feature.as_str(), strings(on).collect())).collect()
    }

    /// The features the crate `name` asks its dependencies for, those of its tests included.
    pub fn asks_for(&self, name: &str) -> BTreeSet<&str> {
        let dependencies = self.package(name)["dependencies"].as_array().expect("dependencies");
        dependencies.iter().flat_map(|d| strings(&d["features"])).collect()
    }
}

fn strings(list: &Value) -> impl Iterator<Item = &str> {
    list.as_array().into_iter().flatten().filter_map(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is compiled of `text`, as [`sources`] or, with `WRITES` too, [`read_path`] gives it.
    fn code(text: &str, gates: &[&str]) -> String {
        gates.iter().fold(without_prose(text), |code, gate| without(&code, gate).0)
    }

    #[test]
    fn a_word_counts_in_code_and_not_in_a_comment_or_a_string() {
        for hidden in [
            "// set(1)\n",
            "/// set(1)\n",
            "/* set(1) */",
            "/* a /* nested */ set(1) */",
            r#"let s = "set(1)";"#,
            r#"let s = "a \" set(1)";"#,
            r#"let s = b"set(1)";"#,
            r#"let s = r"\"; let t = "set(1)";"#,
            r##"let s = r#"a " set(1)"#;"##,
            r###"let s = br##"a "# set(1)"##;"###,
        ] {
            assert!(!code(hidden, &[]).contains("set"), "{hidden}: {}", code(hidden, &[]));
        }
        for seen in [
            "x.set(1);",
            "a / b; x.set(1)",
            r#"let s = "//"; x.set(1)"#,
            "/* a */ x.set(1) /* b */",
            // a quote that is a character starts no string
            r#"if c == '"' { x.set(1) }"#,
            r#"if c == b'"' { x.set(1) }"#,
            r"if c == '\'' { x.set(1) } // '",
            r"if c == '\\' { x.set(1) } // '",
            // and one that is not a character hides nothing
            "fn f<'a>(x: &'a mut X) { x.set(1) }",
            "'outer: loop { x.set(1); break 'outer }",
            "let r = r#type; x.set(1)",
        ] {
            assert!(code(seen, &[]).contains("x.set(1)"), "{seen}: {}", code(seen, &[]));
        }
    }

    #[test]
    fn what_is_behind_a_gate_is_left_out_and_not_what_comes_after_it() {
        for item in [
            "mod tests {\n    fn a() { x.set(1) }\n}\n",
            "#[allow(clippy::all)] // why\nmod tests { fn a() { x.set(1) } }\n",
            "pub(crate) mod support {\n    use super::*;\n    fn a(b: char) { if b == '}' { x.set(1) } }\n}\n",
            "mod set;\n",
            "use x::{set, y};\n",
            "pub fn set<A, B>(&self) -> (A, B) { x.set(1) }\n",
            "pub(in crate::x) async fn a() -> [u8; 2] { x.set(1) }\n",
            "const A: [u8; 2] = [set, 1];\n",
            "const fn a() -> u8 { set }\n",
            "static A: X = X { set };\n",
            "#[async_trait]\nimpl Set for X {\n    async fn set(&self) {}\n}\n",
            "struct Set(u8);\n",
        ] {
            for gate in [TESTS, WRITES] {
                let text = format!("fn before() {{}}\n{gate}\n{item}fn after() {{ y.put(2) }}\n");
                let code = code(&text, &[TESTS, WRITES]);
                assert!(!code.to_lowercase().contains("set"), "{item}: {code}");
                assert!(code.contains("fn before() {}") && code.contains("fn after() { y.put(2) }"), "{item}: {code}");
                assert_eq!(code.lines().count(), text.lines().count(), "{item}");
            }
        }
        // inside something else: a field, an argument, a statement
        for (text, left) in [
            ("struct A { #[cfg(test)] set: Vec<u8>, b: u8 }", "struct A {  b: u8 }"),
            ("f(a, #[cfg(test)] set)", "f(a, )"),
            ("{ #[cfg(test)] let set = S { a, b }; put(1) }", "{  put(1) }"),
            ("{ #[cfg(test)] if let Some(a) = set(1) { b } put(1) }", "{  put(1) }"),
        ] {
            assert_eq!(code(text, &[TESTS]), left);
        }
        // what a release has as well stays
        for stays in ["#[cfg(not(test))]", "#[cfg(any(test, feature = \"x\"))]", "#[cfg(feature = \"x\")]", WRITES] {
            assert!(code(&format!("{stays}\nfn a() {{ x.set(1) }}"), &[TESTS]).contains("set"), "{stays}");
        }
        assert!(code("#[cfg(not(feature = \"writes\"))]\nfn a() { x.set(1) }", &[TESTS, WRITES]).contains("set"));
    }

    #[test]
    fn a_crate_is_read_with_all_its_folders_and_without_the_files_that_are_behind_a_gate() {
        let dir = std::env::temp_dir().join(format!("opentag-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (name, text) in [
            ("lib.rs", "mod a;\r\nmod deep;\r\n#[cfg(test)]\r\nmod tests;\r\n#[cfg(feature = \"writes\")]\r\npub mod write;\r\n"),
            ("tests.rs", "set"),
            ("write.rs", "fn w() { put(4) }"),
            ("a.rs", "// set\nfn a() { put(1) }\n#[cfg(test)]\nmod cases;\nfn b() { put(2) }"),
            ("a/cases.rs", "set"),
            ("a/cases/more.rs", "set"),
            ("deep/mod.rs", "mod tests;"),
            ("deep/tests.rs", "fn c() { put(3) }"),
        ] {
            let path = dir.join("src").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let files = sources(&dir);
        let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            ["a.rs", "deep/mod.rs", "deep/tests.rs", "lib.rs", "write.rs"],
            "deep/tests.rs is not for tests only"
        );
        assert_eq!(count(&files, "put("), [("a.rs", 2), ("deep/tests.rs", 1), ("write.rs", 1)]);
        assert_eq!(count(&read_path(&dir), "put("), [("a.rs", 2), ("deep/tests.rs", 1)]);
        assert_eq!(count(&write_path(&dir), "put("), [("write.rs", 1)]);
        assert_eq!(file(&files, "lib.rs").text.lines().next(), Some("mod a;"));

        assert_never_named(&files, &["set"], "nothing is set");
        let broken = std::panic::catch_unwind(|| assert_never_named(&files, &["put(2)", "set"], "nothing is put"));
        let why = *broken.unwrap_err().downcast::<String>().unwrap();
        assert_eq!(why, "nothing is put, but the code names\n  a.rs:5: `put(2)`");

        // a file it cannot read is not one without a finding
        std::fs::write(dir.join("src/a.rs"), "fn a() { x.set(1) ").unwrap();
        assert!(std::panic::catch_unwind(|| sources(&dir)).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_item_and_the_variants_of_an_enum() {
        let text = "\
fn before() { command(1) }
/// What can be asked for: a Write is not among it.
#[derive(Debug)]
pub enum Request {
    /// Write nothing
    ReadState,
    #[allow(dead_code)]
    Read { group: u32, length: u32 },
    Notify {
        group: u32,
    },
}
pub fn command(r: &Request) -> u16 { if x { 1 } else { 2 } }
fn after() {}
";
        let source = Source { name: "codec.rs".into(), text: text.into(), code: code(text, &[TESTS]) };
        assert_eq!(source.variants("Request"), ["ReadState", "Read", "Notify"]);
        assert_eq!(source.item("pub fn command"), "pub fn command(r: &Request) -> u16 { if x { 1 } else { 2 } }");
    }

    #[test]
    fn the_crates_of_a_folder_and_what_they_are_built_from() {
        let packages = Packages::read();
        let north = packages.in_folder("north");
        assert!(north.contains(&"opentag-alarms") && !north.contains(&"opentag-core"), "{north:?}");
        let engine = packages.built_from("opentag-engine");
        assert!(engine.contains("opentag-driver-s7") && engine.contains("tokio"), "{engine:?}");
        assert!(!engine.contains("opentag-testkit"), "the simulators are in no release");
        assert!(packages.features("opentag-core").iter().any(|(feature, _)| *feature == "writes"));
        let asked = packages.asks_for("opentag-testkit");
        assert!(asked.contains("rt-multi-thread") && !asked.contains("writes"), "{asked:?}");
    }
}
