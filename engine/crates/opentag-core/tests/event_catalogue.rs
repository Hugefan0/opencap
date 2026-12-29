//! `schema/events.json` has an entry for every event the engine logs at INFO or above (#134, D-770), and no other. The events are
//! read from the sources of every crate (`opentag_testkit::events`), so a new `warn!` without an entry fails here, and so does an
//! entry whose line is gone. `schema/README.md` says how to write one.
//!
//! The page `docs/commissioning/event-log.md` is made from the catalogue:
//! `OPENTAG_BLESS=1 cargo test --locked -p opentag-core --test event_catalogue` writes it again.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use opentag_core::reasons;
use opentag_testkit::events::{self, Name, Site};
use opentag_testkit::guard::{self, Source};
use regex::Regex;
use serde::Deserialize;

/// The entries of `event_catalogue/untested.txt`. Lower it with the list. It never goes up: a new event comes with a test that
/// expects its line.
const UNTESTED: usize = 262;

/// The last version that could bring a name that breaks the rule for names.
const LAST_WITH_LEGACY_NAMES: [u32; 3] = [3, 0, 0];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalogue {
    /// What can log, each with what it is.
    #[serde(deserialize_with = "in_order")]
    sources: Vec<(String, String)>,
    #[serde(deserialize_with = "in_order")]
    reasons: Vec<(String, String)>,
    events: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    /// As it is in the source, `{…}` included.
    name: String,
    levels: Vec<String>,
    source: String,
    since: String,
    /// The name is older than the rule for names.
    #[serde(default)]
    legacy: bool,
    /// The message at the place that logs it, when only the running program knows the name.
    site: Option<String>,
    /// What `{kind}` can be.
    #[serde(default)]
    kinds: Vec<String>,
    #[serde(deserialize_with = "in_order")]
    required: Vec<(String, String)>,
    #[serde(deserialize_with = "in_order")]
    optional: Vec<(String, String)>,
    message: String,
    cause: String,
    fix: String,
}

impl Entry {
    fn is_problem(&self) -> bool {
        self.levels.iter().any(|l| l != "info")
    }

    /// The message or name at the place that logs it.
    fn site(&self) -> &str {
        self.site.as_deref().unwrap_or(&self.name)
    }

    fn fields(&self) -> BTreeSet<&str> {
        self.required.iter().chain(&self.optional).map(|(name, _)| name.as_str()).collect()
    }

    /// Finds this name in a text, but not as a part of another one.
    fn finder(&self) -> Regex {
        // a name of one word (`panic`) is a word like others inside a sentence
        if !self.name.contains(['.', '_']) {
            return Regex::new(&format!("^{}$", regex::escape(&self.name))).unwrap();
        }
        // tests look for `ab_logix.kind_mismatch` and not for the sentence that is behind it in some old names
        let short = self.name.split([' ', ':', ';']).next().unwrap_or(&self.name);
        let name = if short.contains('.') && !short.contains('{') { short } else { &self.name };
        let kinds = format!("({})", self.kinds.join("|"));
        let parts: Vec<String> = name.split("{kind}").map(regex::escape).collect();
        let name = parts.join(&kinds);
        Regex::new(&format!(r"(^|[^A-Za-z0-9_.]){name}($|[^A-Za-z0-9_.]|\.($|[^a-z]))")).unwrap()
    }
}

fn placeholder() -> Regex {
    Regex::new(r"\{[^}]*\}").unwrap()
}

fn in_order<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<(String, String)>, D::Error> {
    struct Pairs;
    impl<'de> serde::de::Visitor<'de> for Pairs {
        type Value = Vec<(String, String)>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an object of strings")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut pairs: Self::Value = Vec::new();
            while let Some((key, value)) = map.next_entry()? {
                if pairs.iter().any(|(k, _)| *k == key) {
                    return Err(serde::de::Error::custom(format!("{key} is there twice")));
                }
                pairs.push((key, value));
            }
            Ok(pairs)
        }
    }
    d.deserialize_map(Pairs)
}

fn repository(path: &str) -> PathBuf {
    events::repository().join(path)
}

fn catalogue() -> Catalogue {
    let text = fs::read_to_string(repository("schema/events.json")).unwrap();
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("schema/events.json: {e}"))
}

fn assert_none(wrong: &[String], what: &str) {
    assert!(wrong.is_empty(), "{what}:\n\n{}\n", wrong.join("\n"));
}

/// On every line: `opentag-engine/src/logging.rs` writes them.
const COMMON: [&str; 3] = ["timestamp", "level", "event"];

/// The fields that `site` puts on the line. At WARNING and ERROR `reason` is a code on every line, and words given for it are
/// moved to `detail`; when the source does not say which of the two it is, the second set has both.
fn fields_of(site: &Site) -> (BTreeSet<&str>, BTreeSet<&str>) {
    let (mut sure, mut open) = (BTreeSet::new(), BTreeSet::new());
    for field in &site.fields {
        if field.name != "reason" || site.level == "info" {
            sure.insert(field.name.as_str());
            continue;
        }
        match &field.literal {
            Some(code) if reasons::is_reason(code) => {}
            Some(_) => drop(sure.insert("detail")),
            None => open.extend(["detail", "reason"]),
        }
    }
    (sure, open)
}

/// The names a place that logs many can give, read from the code that chooses them. A new place of this kind needs a row here.
fn names_of(site: &str, sources: &[Source]) -> Option<BTreeSet<String>> {
    match site {
        "pair.role_changed" => {
            let file = guard::file(sources, "crates/opentag-engine/src/redundancy/task.rs");
            let chosen = file.text.split("let event = match (change.role").nth(1)?.split("\n        };").next()?;
            Some(Regex::new(r#""(pair\.\w+)""#).unwrap().captures_iter(chosen).map(|c| c[1].to_string()).collect())
        }
        "snmp.notification_dropped (counted; logged once a minute)" => {
            let file = guard::file(sources, "drivers/snmp/src/trap.rs");
            let chosen = [r"\.dropped\(Event::(\w+)", r"Dropped::\w+ => Event::(\w+)"].map(|r| Regex::new(r).unwrap());
            let mut names = BTreeSet::new();
            for event in chosen.iter().flat_map(|r| r.captures_iter(&file.code)) {
                let says = Regex::new(&format!(r#"Event::{} => "(\w+)""#, &event[1])).unwrap();
                names.insert(says.captures(&file.text)?[1].to_string());
            }
            Some(names)
        }
        // the servers share this line; `{}` is their KIND
        "{}_server_tag_not_in_project" => Some(["{kind}_server_tag_not_in_project".to_string()].into()),
        _ => None,
    }
}

/// An entry to begin with, for an event that has none.
fn stub(name: &str, sites: &[&Site]) -> String {
    let field = |f: &&str| format!("{f:?}: \"string\"");
    let mut levels: Vec<_> = sites.iter().map(|s| format!("{:?}", s.level)).collect();
    levels.dedup();
    let fields: BTreeSet<&str> = sites.iter().flat_map(|s| fields_of(s).0).collect();
    format!(
        "{} logs {name:?}, which schema/events.json does not have. An entry to begin with:\n    {{\n      \"name\": {name:?},\n      \
         \"levels\": [{}],\n      \"source\": {:?},\n      \"since\": \"\",\n      \"required\": {{{}}},\n      \
         \"optional\": {{}},\n      \"message\": \"\",\n      \"cause\": \"\",\n      \"fix\": \"\"\n    }}",
        sites.iter().map(|s| s.at.as_str()).collect::<Vec<_>>().join(", "),
        levels.join(", "),
        name.split('.').next().unwrap_or(""),
        fields.iter().map(field).collect::<Vec<_>>().join(", "),
    )
}

#[test]
fn every_event_of_the_sources_has_an_entry_that_fits_and_every_entry_an_event() {
    let catalogue = catalogue();
    let sources = events::release_sources();
    let found = events::logged(&sources);
    assert_none(
        &found.unreadable,
        "lines of the log that the guard cannot read (crates/opentag-testkit/src/events.rs)",
    );
    // a guard that reads nothing finds nothing wrong
    assert!(found.sites.len() > 300, "only {} lines found", found.sites.len());

    let mut wrong = Vec::new();
    let mut logged: BTreeMap<String, Vec<&Site>> = BTreeMap::new();
    for site in &found.sites {
        let (Name::Known(text) | Name::Dynamic(text)) = &site.name;
        match (names_of(text, &sources), &site.name) {
            (Some(names), _) => {
                assert!(!names.is_empty(), "{}: the names of {text:?} are not found any more", site.at);
                for name in names {
                    let entry = catalogue.events.iter().find(|e| e.name == name);
                    if entry.is_some_and(|e| e.site() != text) {
                        wrong.push(format!("{name}: `site` is not {text:?}"));
                    }
                    logged.entry(name).or_default().push(site);
                }
            }
            (None, Name::Known(name)) => logged.entry(name.clone()).or_default().push(site),
            (None, Name::Dynamic(_)) => wrong.push(format!(
                "{}: only the running program knows the name (field `event`). Use a name of its own for each event, or teach \
                 `names_of` in this test where the names are",
                site.at
            )),
        }
    }
    for (name, sites) in &logged {
        if !catalogue.events.iter().any(|e| e.name == *name) {
            wrong.push(stub(name, sites));
        }
    }
    for entry in &catalogue.events {
        let name = &entry.name;
        let Some(sites) = logged.get(name) else {
            wrong.push(format!("{name:?} is in schema/events.json, but nothing logs it"));
            continue;
        };
        let places = sites.iter().map(|s| s.at.as_str()).collect::<Vec<_>>().join(", ");
        let levels: BTreeSet<&str> = sites.iter().map(|s| s.level).collect();
        if levels != entry.levels.iter().map(String::as_str).collect() {
            wrong.push(format!("{name}: `levels` is {:?}, but {places} logs {levels:?}", entry.levels));
        }
        let listed = entry.fields();
        for site in sites {
            let (sure, open) = fields_of(site);
            for field in sure.difference(&listed) {
                wrong.push(format!("{name}: the field `{field}` of {} is not listed", site.at));
            }
            if !open.is_empty() && open.is_disjoint(&listed) {
                wrong.push(format!("{name}: {} gives a `reason`: list `detail` (words) or `reason` (a code)", site.at));
            }
            for (field, _) in &entry.required {
                if !sure.contains(field.as_str()) && !open.contains(field.as_str()) {
                    wrong.push(format!("{name}: `{field}` is `required`, but {} does not give it", site.at));
                }
            }
        }
        let given: BTreeSet<&str> =
            sites.iter().flat_map(|s| fields_of(s).0.into_iter().chain(fields_of(s).1)).collect();
        for field in listed.difference(&given) {
            wrong.push(format!("{name}: the field `{field}` is listed, but {places} does not give it"));
        }
        let in_servers = sources.iter().filter(|s| s.code.contains("const KIND: &'static str ="));
        let kinds: BTreeSet<String> = in_servers
            .filter_map(|s| Some(s.text.split("const KIND: &'static str = \"").nth(1)?.split('"').next()?.to_string()))
            .collect();
        if name.contains("{kind}") && kinds != entry.kinds.iter().cloned().collect() {
            wrong.push(format!("{name}: `kinds` is {:?}, but the servers are {kinds:?}", entry.kinds));
        }
    }
    assert_none(&wrong, "schema/events.json and the sources differ");
}

#[test]
fn every_entry_says_what_a_person_needs() {
    let catalogue = catalogue();
    let mut wrong = Vec::new();
    let mut names = BTreeSet::new();
    let of_the_rule = Regex::new(r"^[a-z0-9_]+(\.[a-z0-9_]+)+$").unwrap();
    for e in &catalogue.events {
        let name = &e.name;
        let mut say = |why: String| wrong.push(format!("{name}: {why}"));
        if !names.insert(name) {
            say("is there twice".into());
        }
        if !catalogue.sources.iter().any(|(s, _)| *s == e.source) {
            say(format!("the source {:?} is not in `sources`", e.source));
        }
        let follows = of_the_rule.is_match(name) && name.starts_with(&format!("{}.", e.source));
        let since: Option<Vec<u32>> = e.since.split('.').map(|n| n.parse().ok()).collect();
        match since.filter(|v| v.len() == 3) {
            None => say(format!("`since` is {:?} and not a version like 3.1.0", e.since)),
            Some(v) if !follows && v.as_slice() > &LAST_WITH_LEGACY_NAMES[..] => {
                say("a new event is called `<source>.<what>`, in lower case".into());
            }
            _ if follows == e.legacy => say(format!("`legacy` is to be {}", !follows)),
            _ => {}
        }
        if e.levels.is_empty() || e.levels.iter().any(|l| !["info", "warning", "error"].contains(&l.as_str())) {
            say("`levels` has info, warning or error".into());
        }
        for (field, kind) in e.required.iter().chain(&e.optional) {
            if !["string", "integer", "number", "boolean"].contains(&kind.as_str()) {
                say(format!("the type of `{field}` is {kind:?}"));
            }
            if COMMON.contains(&field.as_str()) {
                say(format!("`{field}` is on every line and is not listed"));
            }
            // a field of that name takes the place of the name of the node (D-771)
            if field == "instance" && name != "poller_started" {
                say("`instance` is the name of the node: give the field another name".into());
            }
        }
        for (what, text) in [("message", &e.message), ("cause", &e.cause)] {
            if text.trim().is_empty() {
                say(format!("`{what}` is empty"));
            }
        }
        if e.is_problem() && e.fix.trim().is_empty() {
            say("a warning or an error says in `fix` what to do".into());
        }
        for text in [&e.message, &e.cause, &e.fix] {
            for held in placeholder().find_iter(text) {
                let held = held.as_str().trim_matches(['{', '}']);
                if !e.fields().contains(held) && !(held == "kind" && !e.kinds.is_empty()) {
                    say(format!("`{{{held}}}` is not one of its fields"));
                }
            }
        }
    }
    let codes: BTreeSet<&str> =
        [&reasons::DEVICE[..], &reasons::ALARM, &reasons::CONFIG, &reasons::OUTBOX].concat().into_iter().collect();
    if codes != catalogue.reasons.iter().map(|(code, _)| code.as_str()).collect() {
        wrong.push(format!("`reasons` has not the codes of crates/opentag-core/src/reasons.rs: {codes:?}"));
    }
    assert_none(&wrong, "schema/events.json");
}

/// Files whose tests take the name of an event as a sample and do not cause it.
const SAMPLES: [&str; 5] = [
    "crates/opentag-core/tests/event_catalogue.rs",
    "crates/opentag-core/src/eventlog.rs",
    "crates/opentag-core/src/reasons.rs",
    "crates/opentag-engine/src/logging.rs",
    "crates/opentag-testkit/src/events.rs",
];

#[test]
fn an_event_no_test_expects_is_on_the_list_and_the_list_only_gets_shorter() {
    let path = repository("engine/crates/opentag-core/tests/event_catalogue/untested.txt");
    let listed = fs::read_to_string(&path).unwrap();
    let listed: BTreeSet<&str> = listed.lines().filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
    let mut strings = events::strings_of_tests();
    strings.retain(|(file, _)| !SAMPLES.contains(&file.as_str()));
    let catalogue = catalogue();
    let mut untested = BTreeSet::new();
    for entry in &catalogue.events {
        let name = entry.finder();
        if !strings.iter().any(|(_, text)| name.is_match(text)) {
            untested.insert(entry.name.as_str());
        }
    }
    println!("{} of {} events are expected by a test", catalogue.events.len() - untested.len(), catalogue.events.len());
    let new: Vec<String> = untested.difference(&listed).map(|n| n.to_string()).collect();
    assert_none(&new, "no test expects these events; write one that looks for the name of the event");
    let done: Vec<String> = listed.difference(&untested).map(|n| n.to_string()).collect();
    assert_none(&done, "a test expects these events now, or they are gone: take them off event_catalogue/untested.txt");
    assert_eq!(listed.len(), UNTESTED, "set UNTESTED to the length of event_catalogue/untested.txt; it only goes down");
}

// ---------------------------------------------------------------------------------------------------- the page

const PAGE: &str = "docs/commissioning/event-log.md";

const INTRO: &str = "\
<!-- Made from schema/events.json. Do not edit: change the catalogue and run, in engine/,
     OPENTAG_BLESS=1 cargo test --locked -p opentag-core --test event_catalogue -->
# Event log messages

What each line of the event log means, why it is written and what to do. The page **Event Log** of the web UI shows the lines;
the engine also writes them to its log, one JSON object for each line. Search this page for the text in `event`.

**The levels**

| Level | Means |
|---|---|
| `error` | Something does not work and needs you. |
| `warning` | The engine goes on, but something should be put right. |
| `info` | Something has changed, or somebody has done something. |

Lines of the level `debug` are for looking for a fault and are not here. Neither are the few lines that libraries write in their own
words, nor what a Windows service writes to the event log of Windows.

**On every line** are `timestamp`, `level` and `event`, and `instance`, the name of the node. A `warning` or an `error` also has
`reason`, a code from the list below, and `suppressed` when the same line was left out so many times before. The other fields are
given with each event; in the texts, `a name like this` in the first sentence is the field of that name.

**Where things are changed.** A setting such as `saf.max_bytes` belongs to the node: change it on the page **Settings** or with
`opentag-engine config set KEY VALUE`. A setting of a device (`host`, `timeout_ms`, a parameter of its driver) is under **Edit device**
on the page **Project**. To reload is **Runtime > Reload project**.
";

fn page(catalogue: &Catalogue) -> String {
    let mut out = INTRO.to_string();
    out += "\n## Reasons\n\n| `reason` | Means |\n|---|---|\n";
    for (code, means) in &catalogue.reasons {
        writeln!(out, "| `{code}` | {means} |").unwrap();
    }
    out += "\nThe codes of refused writes (`write.…`) are in the audit log and on the page [Writes](../configuration/writes.md).\n";
    for (source, what) in &catalogue.sources {
        let of_it: Vec<&Entry> = catalogue.events.iter().filter(|e| e.source == *source).collect();
        if of_it.is_empty() {
            continue;
        }
        write!(out, "\n## {what}\n").unwrap();
        // what needs somebody first
        let (problems, news): (Vec<&Entry>, Vec<&Entry>) = of_it.into_iter().partition(|e| e.is_problem());
        for e in problems.into_iter().chain(news) {
            out += &section(e);
        }
    }
    out
}

fn section(e: &Entry) -> String {
    let shown = e.name.replace("{kind}", "<kind>");
    let mut out = format!("\n### `{shown}`\n\n");
    let levels: Vec<String> = e.levels.iter().map(|l| format!("`{l}`")).collect();
    write!(out, "{}, since {}.", levels.join(" or "), e.since).unwrap();
    if !e.kinds.is_empty() {
        let kinds: Vec<String> = e.kinds.iter().map(|k| format!("`{k}`")).collect();
        write!(out, " `<kind>` is {}.", kinds.join(", ")).unwrap();
    }
    write!(out, " {}\n\n**Why:** {}\n", with_fields(&e.message), with_fields(&e.cause)).unwrap();
    if !e.fix.is_empty() {
        write!(out, "\n**What to do:** {}\n", with_fields(&e.fix)).unwrap();
    }
    let list = |fields: &[(String, String)]| {
        fields.iter().map(|(name, kind)| format!("`{name}` ({kind})")).collect::<Vec<_>>().join(", ")
    };
    match (e.required.is_empty(), e.optional.is_empty()) {
        (true, true) => {}
        (false, true) => write!(out, "\nFields: {}.\n", list(&e.required)).unwrap(),
        (true, false) => write!(out, "\nFields: sometimes {}.\n", list(&e.optional)).unwrap(),
        (false, false) => {
            write!(out, "\nFields: {}; sometimes {}.\n", list(&e.required), list(&e.optional)).unwrap();
        }
    }
    out
}

/// `{device}` as code, or as `<kind>` where it is inside of code already.
fn with_fields(text: &str) -> String {
    let parts = text.split('`').enumerate().map(|(n, part)| {
        let shown = if n % 2 == 1 { "<$1>" } else { "`$1`" };
        Regex::new(r"\{(\w+)\}").unwrap().replace_all(part, shown).into_owned()
    });
    parts.collect::<Vec<_>>().join("`")
}

#[test]
fn the_page_of_the_docs_is_made_from_the_catalogue() {
    let made = page(&catalogue());
    let path = repository(PAGE);
    if std::env::var_os("OPENTAG_BLESS").is_some() {
        fs::write(&path, &made).unwrap();
    }
    let is = fs::read_to_string(&path).unwrap_or_default().replace("\r\n", "\n");
    assert!(
        is == made,
        "{PAGE} is not what schema/events.json says. Run, in engine/:\n  \
         OPENTAG_BLESS=1 cargo test --locked -p opentag-core --test event_catalogue"
    );
}
