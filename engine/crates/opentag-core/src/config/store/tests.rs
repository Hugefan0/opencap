use std::sync::atomic::{AtomicU32, Ordering};

use super::*;
use crate::config::audit::AuditLog;
use crate::config::streams::{ConnectionCfg, StreamSpec};
use crate::config::writes::{ConfigWriter, Outcome, WriteFailure};
use crate::config::{config_revision, load_config};

/// A folder of its own, gone after the test.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let name = format!("opentag-store-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
        let dir = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn with(project: &Json, node: &str) -> Self {
        let dir = Self::new();
        fs::write(dir.0.join(PROJECT_FILE), project_doc::text(project.clone())).unwrap();
        fs::write(dir.0.join(NODE_FILE), node).unwrap();
        dir
    }

    fn sql(&self, sql: &str) {
        Connection::open(file(&self.0)).unwrap().execute_batch(sql).unwrap();
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<_> =
            fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn device(name: &str, tags: &[&str]) -> Json {
    let tags: Vec<Json> = tags.iter().map(|t| json!({"name": t, "address": "CONST(1)", "dtype": "float32"})).collect();
    json!({"id": format!("Line/{name}"), "channel": "Line", "name": name, "driver": "simulator", "host": "sim", "port": 0,
           "tags": tags})
}

fn plant() -> Json {
    json!({"version": 2, "revision": 1, "channels": [{"name": "Line", "devices": [
        device("Pump", &["Speed", "Level"]), device("Tank", &["Level", "Heat"]), device("Fan", &["Speed"])
    ]}], "alarms": [{"id": "hot", "tag": "Line/Tank/Heat", "type": "limit", "limits": {"hi": {"value": 5}}}]})
}

const NODE: &str = "# mine\ninstance: t  # its name\n";

fn me() -> Actor {
    Actor { who: "anna".into(), role: "admin".into(), via: "ui".into() }
}

fn note(actor: &Actor) -> Note<'_> {
    Note { actor, action: "tag.create", target: "x" }
}

#[test]
fn the_files_are_taken_in_as_they_are_and_set_aside() {
    let dir = Folder::with(&plant(), NODE);
    let before = load_config(&dir.0).unwrap();
    assert_eq!(move_in(&dir.0).unwrap(), [PROJECT_FILE, NODE_FILE]);
    assert_eq!(dir.names(), ["node.yaml.imported", "opentag.db", "project.json.imported"]);
    assert_eq!(project(&dir.0).unwrap(), plant());
    assert_eq!(node_text(&dir.0).unwrap(), NODE, "with its comments");
    assert_eq!(text(&dir.0, PROJECT_FILE).unwrap(), project_doc::text(plant()));
    let after = load_config(&dir.0).unwrap();
    assert_eq!((&after.channels, &after.poller, &after.alarms), (&before.channels, &before.poller, &before.alarms));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(file(&dir.0)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "nobody else reads or changes it");
    }
    assert!(move_in(&dir.0).unwrap().is_empty(), "once");
}

#[test]
fn a_file_that_cannot_be_kept_stays_in_force() {
    for (bad, why) in [("{not json", "invalid JSON"), ("[]", "not an object"), (r#"{"channels": 3}"#, "a list")] {
        let dir = Folder::with(&plant(), NODE);
        fs::write(dir.0.join(PROJECT_FILE), bad).unwrap();
        let refused = move_in(&dir.0).unwrap_err().to_string();
        assert!(refused.contains(why), "{refused}");
        assert_eq!(dir.names(), [NODE_FILE, PROJECT_FILE], "nothing half done is left");
    }
}

#[test]
fn a_file_beside_the_database_is_not_read_and_said_to_be() {
    let dir = Folder::with(&plant(), NODE);
    move_in(&dir.0).unwrap();
    // what a crash between the two steps leaves says the same, and is set aside at the next start
    fs::rename(dir.0.join("project.json.imported"), dir.0.join(PROJECT_FILE)).unwrap();
    move_in(&dir.0).unwrap();
    assert!(left_over(&dir.0).is_empty());
    // what somebody puts there does not, and stays
    fs::write(dir.0.join(PROJECT_FILE), r#"{"version": 2, "revision": 1, "channels": []}"#).unwrap();
    move_in(&dir.0).unwrap();
    assert_eq!(left_over(&dir.0), [PROJECT_FILE]);
    let loaded = load_config(&dir.0).unwrap();
    assert_eq!(loaded.devices().count(), 3);
    assert!(loaded.warnings.iter().any(|w| w.contains("project.json is not read")), "{:?}", loaded.warnings);
}

#[test]
fn a_version_is_whole_named_by_its_content_and_can_be_taken_back() {
    let dir = Folder::with(&plant(), NODE);
    move_in(&dir.0).unwrap();
    let (first, me) = (current(&dir.0).unwrap(), me());
    let same = save(&dir.0, vec![Document::Project(plant())], Some(&first), &note(&me)).unwrap();
    assert!(!same.is_new(), "nothing changed");
    let mut new = plant();
    new["channels"][0]["devices"][2]["tags"] = json!([]);
    let saved = save(&dir.0, vec![Document::Project(new.clone())], Some(&first), &note(&me)).unwrap();
    assert!(saved.is_new() && project(&dir.0).unwrap() == new && saved.revision != first.revision());
    // it was made of the first one: somebody else's change is not lost
    let stale = save(&dir.0, vec![Document::Project(plant())], Some(&first), &note(&me));
    assert!(matches!(stale, Err(StoreError::Stale)));
    let all = versions(&dir.0, None, 10).unwrap();
    assert_eq!(all.iter().map(|v| v.who.as_str()).collect::<Vec<_>>(), ["anna", "opentag"]);
    assert_eq!(documents(&dir.0, first.id).unwrap().1.project.unwrap(), plant());
    saved.undo().unwrap();
    assert_eq!(current(&dir.0).unwrap(), first);
    assert!(matches!(saved.undo(), Err(StoreError::Stale)), "only the newest one");
}

#[test]
fn a_change_of_one_tag_writes_one_device() {
    let dir = Folder::with(&plant(), NODE);
    move_in(&dir.0).unwrap();
    let count = || -> i64 {
        open(&file(&dir.0), false).unwrap().query_row("SELECT count(*) FROM object", [], |r| r.get(0)).unwrap()
    };
    let before = count();
    let mut new = plant();
    new["channels"][0]["devices"][0]["tags"][0]["scan_ms"] = json!(500);
    let me = me();
    let _ = save(&dir.0, vec![Document::Project(new)], None, &note(&me)).unwrap();
    assert_eq!(count() - before, 4, "a device, its channel, the project and the root");
}

#[test]
fn what_was_changed_outside_is_refused_and_the_version_before_it_can_be_had_back() {
    let dir = Folder::with(&plant(), NODE);
    move_in(&dir.0).unwrap();
    let mut new = plant();
    new["title"] = json!("second");
    let me = me();
    let _ = save(&dir.0, vec![Document::Project(new)], None, &note(&me)).unwrap();
    dir.sql("UPDATE object SET body = replace(body, 'second', 'mine') WHERE body LIKE '%second%'");
    let refused = load_config(&dir.0).unwrap_err().to_string();
    assert!(refused.contains("something other than OpenTag") && refused.contains("config repair"), "{refused}");
    let back = repair(&dir.0, &me).unwrap().unwrap();
    assert_eq!((back.action.as_str(), project(&dir.0).unwrap()), ("config.move_in", plant()));
    assert_eq!(repair(&dir.0, &me).unwrap(), None, "it is whole");
    // and one that is missing, and a file that is no database
    dir.sql("DELETE FROM object WHERE body LIKE '%Line/Fan%'");
    assert!(load_config(&dir.0).unwrap_err().to_string().contains("is missing"));
    fs::write(file(&dir.0), "not a database, but long enough to be read as the header of one").unwrap();
    assert!(matches!(current(&dir.0), Err(StoreError::Altered(_))));
}

#[test]
fn the_oldest_versions_go_and_what_the_others_have_stays() {
    let dir = Folder::with(&plant(), NODE);
    move_in(&dir.0).unwrap();
    let mut db = open(&file(&dir.0), true).unwrap();
    let me = me();
    let root = |title: i64| {
        let mut doc = plant();
        doc["title"] = json!(title.to_string());
        doc
    };
    let change = db.transaction().unwrap();
    for n in 0..KEEP + 20 {
        let objects = Objects(&change);
        let node = Some(objects.put(NODE).unwrap());
        let project = Some(objects.put_project(root(n)).unwrap());
        let name = objects.put(&Root { project, node }.body()).unwrap();
        add_version(&change, &name, &note(&me)).unwrap();
    }
    forget_old(&change).unwrap();
    change.commit().unwrap();
    let all = versions(&dir.0, None, 10_000).unwrap();
    assert_eq!(all.len() as i64, KEEP);
    for version in [all.first().unwrap(), all.last().unwrap()] {
        assert!(documents(&dir.0, version.id).unwrap().1.project.is_some());
    }
    let left: i64 = db.query_row("SELECT count(*) FROM object", [], |r| r.get(0)).unwrap();
    // three devices, a channel and the settings are in all of them; each has a project and a root
    assert_eq!(left, 5 + 2 * KEEP);
}

/// The quick way of a change must end as the long way does, whatever the change.
#[test]
fn a_change_with_a_part_of_the_project_ends_as_one_with_all_of_it() {
    type Change = fn(&ConfigWriter, &AuditLog, &Actor, &str) -> Result2;
    type Result2 = std::result::Result<Json, (u16, String)>;
    fn end(r: std::result::Result<crate::config::writes::Outcome, crate::config::writes::WriteFailure>) -> Result2 {
        r.map(|o| json!({"changes": o.changes, "revision": o.revision, "updated": o.references_updated}))
            .map_err(|e| (e.status, e.message))
    }
    let changes: [(&str, Change); 8] = [
        ("a new tag", |w, a, me, on| {
            end(w.create_tags(
                a,
                me,
                "Line/Pump",
                &json!({"name": "T", "address": "CONST(2)", "dtype": "int16"}),
                Some(on),
            ))
        }),
        ("a tag it has", |w, a, me, on| {
            end(w.create_tags(a, me, "Line/Pump", &json!({"name": "Speed", "address": "CONST(2)"}), Some(on)))
        }),
        ("a rename that an alarm follows", |w, a, me, on| {
            end(w.update_tag(a, me, "Line/Tank", "Heat", &json!({"name": "Hot"}), true, Some(on)))
        }),
        ("a tag that an alarm needs", |w, a, me, on| end(w.delete_tag(a, me, "Line/Tank", "Heat", Some(on)))),
        ("a tag that nobody needs", |w, a, me, on| end(w.delete_tag(a, me, "Line/Fan", "Speed", Some(on)))),
        ("a device that an alarm needs", |w, a, me, on| end(w.delete_device(a, me, "Line/Tank", Some(on)))),
        ("a new device", |w, a, me, on| {
            end(w.create_device(
                a,
                me,
                "Line",
                &json!({"name": "New", "driver": "simulator", "host": "s", "port": 0}),
                Some(on),
            ))
        }),
        ("a device that is not there", |w, a, me, on| end(w.delete_device(a, me, "Line/No", Some(on)))),
    ];
    for (what, change) in changes {
        let (quick, whole) = (Folder::with(&plant(), NODE), Folder::with(&plant(), NODE));
        let (audit, me) = (AuditLog::new(None), me());
        // every device goes through the model once, as it does with the first change of a real project
        for dir in [&quick, &whole] {
            let w = ConfigWriter::new(&dir.0);
            let on = config_revision(&dir.0);
            w.create_channel(&audit, &me, &json!({"name": "Other"}), Some(&on)).unwrap();
        }
        assert!(Partial::of(&quick.0, "Line/Pump").unwrap().is_some());
        let of = |dir: &Folder, w: ConfigWriter| {
            (change(&w, &audit, &me, &config_revision(&dir.0)), project(&dir.0).unwrap())
        };
        let one = of(&quick, ConfigWriter::new(&quick.0));
        let other = of(&whole, ConfigWriter::new(&whole.0).with_whole_projects());
        assert_eq!(one, other, "{what}");
    }
}

#[test]
fn a_part_has_the_tags_that_something_names_and_no_others() {
    let mut doc = plant();
    doc["channels"][0]["devices"].as_array_mut().unwrap().push(device("Valve", &["Set"]));
    doc["channels"][0]["devices"][3]["tags"][0]["write"] = json!({"min": 0, "max": 1});
    let dir = Folder::with(&doc, NODE);
    move_in(&dir.0).unwrap();
    loads(&dir.0, current(&dir.0).unwrap().revision(), &[]);
    let part = Partial::of(&dir.0, "Line/Pump").unwrap().unwrap();
    let tags = |i: usize| part.doc["channels"][0]["devices"][i]["tags"].as_array().unwrap().len();
    assert_eq!(
        [tags(0), tags(1), tags(2), tags(3)],
        [2, 1, 0, 1],
        "changed, one is named by an alarm, neither, can be written"
    );
    let back = part.whole_again(part.doc.clone()).unwrap();
    assert!(back["channels"][0]["devices"][2].is_string());
    // a change of a device that was left out is not made this way
    let mut touched = part.doc.clone();
    touched["channels"][0]["devices"][2]["host"] = json!("other");
    assert_eq!(part.whole_again(touched), None);
    let mut gone = part.doc.clone();
    gone["channels"][0]["devices"].as_array_mut().unwrap().remove(2);
    assert_eq!(part.whole_again(gone), None);
}

/// The power goes while a change is being written: the file has some of it, and the journal beside it has what was there before.
#[test]
fn a_change_that_was_cut_off_is_taken_back_by_whoever_reads_next() {
    let (whole, cut) = (Folder::with(&plant(), NODE), Folder::new());
    move_in(&whole.0).unwrap();
    let before = current(&whole.0).unwrap();
    let db = Connection::open(file(&whole.0)).unwrap();
    db.execute_batch(
        "PRAGMA cache_size = 1; PRAGMA cache_spill = 1; BEGIN IMMEDIATE;
         UPDATE version SET who = 'half';
         CREATE TABLE filler (x);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200) INSERT INTO filler SELECT randomblob(4000) FROM n;",
    )
    .unwrap();
    for name in ["opentag.db", "opentag.db-journal"] {
        fs::copy(whole.0.join(name), cut.0.join(name)).unwrap();
    }
    let read_only = Connection::open_with_flags(file(&cut.0), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let refused = read_only.query_row("PRAGMA application_id", [], |row| row.get::<_, i32>(0)).unwrap_err();
    assert!(is_half_written(&refused), "the copy is as after a power cut: {refused}");
    drop(read_only);
    assert_eq!(current(&cut.0).unwrap(), before);
    assert_eq!(cut.names(), ["opentag.db"]);
    assert_eq!(project(&cut.0).unwrap(), plant());
}

/// Numbers that look like chance and are the same in every run.
struct Chance(u64);

impl Chance {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % n
    }

    fn of<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }
}

const RICH_NODE: &str = "instance: t
connections:
  broker: {type: mqtt, host: 192.0.2.31}
  same: {type: mqtt, host: localhost}
logger:
  destinations:
    files: {type: csv, directory: data/logs}
writes:
  enabled: true
  interfaces: [rest]
";

fn stream(id: &str, include: Json) -> Json {
    json!({"id": id, "select": {"include": include}, "trigger": {"kind": "on_change"},
           "shape": {"kind": "template", "content_type": "json", "template": "{\"v\":{{value | json}}}"},
           "sink": {"type": "mqtt", "connection": "broker", "topic": "t/{{device.name | slug}}"}})
}

const TWICE: &str = "opentag/{{channel | topic_level}}/{{device | topic_level}}/data";

/// A plant in which everything that can name a tag does, with devices that warn, that have grants and that nothing is said of.
fn rich() -> Json {
    let grant = json!({"roles": ["operator"], "interfaces": ["rest"], "min": 0, "max": 85, "max_step": 10,
                       "max_per_minute": 6, "confirm": "single", "read_back": true, "interlocks": ["Run == 1"]});
    let named = |name: &str| {
        let tags: Vec<Json> = ["Speed", "Level", "Run", "A.x", "A.y", "A.B.z"]
            .iter()
            .enumerate()
            .map(|(i, t)| json!({"name": t, "address": format!("40010{i}"), "dtype": "int16"}))
            .collect();
        json!({"id": format!("Line/{name}"), "channel": "Line", "name": name, "driver": "modbus_tcp", "host": "192.0.2.1",
               "port": 502, "tags": tags})
    };
    let mut devices = ["Pump", "Tank", "Fan", "Valve", "Clash", "Calm", "Plain", "Quiet"].map(named);
    for (i, device) in devices.iter_mut().enumerate() {
        device["publish"] = json!({"sub_device_id": format!("S{i}")});
    }
    devices[1]["groups"] = json!([{"path": "A", "scan_ms": 5000}]);
    devices[3]["writes"] = json!({"enabled": true, "identity": {"vendor": "ACME", "serial": "1"}});
    devices[3]["tags"][0]["write"] = grant;
    devices[4]["tags"][0]["name"] = json!("A"); // a tag and a group: the load warns of it
    let mut twice = stream("twice", json!(["Line/*/Speed"]));
    // what the MQTT output of the node sends too, which is a warning with the devices in it (D-812)
    twice["sink"] = json!({"type": "mqtt", "connection": "same", "topic": TWICE});
    json!({"version": 2, "revision": 1, "channels": [{"name": "Line", "devices": devices}, {"name": "Other", "devices": []}],
        "alarms": [{"id": "a1", "tag": "Line/Pump/Speed", "type": "digital", "state": true}],
        "derived": [{"id": "d1", "path": "Derived/Calc/A", "dtype": "float64",
                     "inputs": {"a": "Line/Tank/Speed", "b": "Line/Pump/Level"}, "expression": "a + b"}],
        "streams": [stream("lit", json!(["Line/Pump/Run", "Line/Fan/Run"])), stream("pat", json!(["Line/*/A.*"])),
                    stream("grp", json!(["group:Line/Tank/A"])), twice],
        "log_groups": [{"id": "wide", "select": {"include": ["Line/Tank/A.x"]}, "trigger": {"kind": "interval", "every_ms": 1000},
                        "destination": "files", "table": "w", "layout": "wide", "columns": {"Line/Tank/A.x": "x"}}]})
}

type Edit = Box<dyn Fn(&ConfigWriter, &AuditLog, &Actor, &str) -> std::result::Result<Outcome, WriteFailure>>;

/// A change somebody could ask for, good or bad: what it is, the device it is about, and how it is asked.
fn any_edit(chance: &mut Chance) -> (String, String, Edit) {
    const TAGS: [&str; 12] = ["Speed", "Level", "Run", "A.x", "A.y", "A.B.z", "New", "More", "C.x", "C.y", "A", "_no"];
    let device = match chance.below(24) {
        0 => "No",
        1 | 2 => "Added",
        _ => chance.of(&["Pump", "Tank", "Fan", "Valve", "Clash", "Calm", "Plain", "Quiet"]),
    };
    let device = device.to_string();
    let id = format!("Line/{device}");
    let (tag, other) = (chance.of(&TAGS), chance.of(&TAGS));
    let address = chance.of(&["400200", "400201", "400202", "400203", "400204", "nonsense"]);
    let dtype = chance.of(&["int16", "float32", "uint16", "int32", "bool", "int99"]);
    let group = chance.of(&["A", "A.B", "C", "Speed"]);
    let grant = json!({"roles": ["operator"], "interfaces": [chance.of(&["rest", "rest", "mqtt"])], "min": 0, "max": 9,
                       "max_per_minute": 6, "confirm": "single", "read_back": true});
    let on_id = id.clone();
    let (what, edit): (String, Edit) = match chance.below(17) {
        0 | 1 => {
            let body = json!({"name": other, "address": address, "dtype": dtype});
            (format!("add {body}"), Box::new(move |w, a, me, on| w.create_tags(a, me, &on_id, &body, Some(on))))
        }
        2 => {
            let body = json!([{"name": tag, "address": "400300", "dtype": "int16"}, {"name": other, "address": address, "dtype": "int16"}]);
            (format!("add {body}"), Box::new(move |w, a, me, on| w.create_tags(a, me, &on_id, &body, Some(on))))
        }
        3 | 4 => (
            format!("{tag} is now {other}"),
            Box::new(move |w, a, me, on| w.update_tag(a, me, &on_id, tag, &json!({"name": other}), true, Some(on))),
        ),
        5 => {
            let body = json!({"address": address, "dtype": dtype, "enabled": chance.below(2) == 0});
            (
                format!("{tag} has {body}"),
                Box::new(move |w, a, me, on| w.update_tag(a, me, &on_id, tag, &body, true, Some(on))),
            )
        }
        6 => {
            let bodies =
                vec![json!({"name": tag, "scan_ms": 700}), json!({"name": other, "description": "it's \"new\""})];
            (format!("many: {bodies:?}"), Box::new(move |w, a, me, on| w.update_tags(a, me, &on_id, &bodies, Some(on))))
        }
        7 => (format!("no {tag}"), Box::new(move |w, a, me, on| w.delete_tag(a, me, &on_id, tag, Some(on)))),
        8 => {
            let gone = vec![tag.to_string(), other.to_string()];
            (format!("none of {gone:?}"), Box::new(move |w, a, me, on| w.delete_tags(a, me, &on_id, &gone, Some(on))))
        }
        9 => {
            let body = json!({"path": group, "enabled": chance.below(2) == 0});
            (format!("a group {body}"), Box::new(move |w, a, me, on| w.create_group(a, me, &on_id, &body, Some(on))))
        }
        10 => {
            let body = if chance.below(2) == 0 { json!({"path": "D"}) } else { json!({"scan_ms": 900}) };
            (
                format!("the group {group} has {body}"),
                Box::new(move |w, a, me, on| w.update_group(a, me, &on_id, group, &body, Some(on))),
            )
        }
        11 => {
            let all = chance.below(2) == 0;
            (
                format!("no group {group} ({all})"),
                Box::new(move |w, a, me, on| w.delete_group(a, me, &on_id, group, all, Some(on))),
            )
        }
        12 => {
            let body = match chance.below(8) {
                6 | 7 => json!({"publish": {"enabled": chance.below(2) == 0}}),
                0 => json!({"name": "Calm"}),
                1 => json!({"publish": {"sub_device_id": chance.of(&["S1", "S2"])}}),
                2 => json!({"port": 99999}),
                3 => json!({"scan_mode": "demand"}),
                4 => json!({"publish": {"topic": "one/topic"}}),
                _ => json!({"enabled": chance.below(2) == 0, "scan_ms": 1500}),
            };
            (
                format!("the device has {body}"),
                Box::new(move |w, a, me, on| w.update_device(a, me, &on_id, &body, true, Some(on))),
            )
        }
        13 if chance.below(4) == 0 => {
            ("no device".into(), Box::new(move |w, a, me, on| w.delete_device(a, me, &on_id, Some(on))))
        }
        13 => {
            let mut body = json!({"name": device, "driver": "modbus_tcp", "host": "192.0.2.9", "port": 502});
            body["tags"] = json!([{"name": tag, "address": address, "dtype": "int16"}, {"name": "A.q", "address": "400001", "dtype": "int16"}]);
            (format!("a device {body}"), Box::new(move |w, a, me, on| w.create_device(a, me, "Line", &body, Some(on))))
        }
        // these are about more than a device, and what the next change builds on
        14 => {
            let on = chance.below(2) == 0;
            let id = chance.of(&["twice", "pat", "made"]);
            (
                format!("the stream {id} is on: {on}"),
                Box::new(move |w, a, me, at| w.patch_item::<StreamSpec>(a, me, id, &json!({"enabled": on}), Some(at))),
            )
        }
        15 => {
            let name = chance.of(&["new", "same", "other"]);
            let mut body = stream(chance.of(&["made", "more"]), json!([format!("{id}/*")]));
            body["sink"] = json!({"type": "mqtt", "connection": name, "topic": TWICE});
            let host = chance.of(&["localhost", "192.0.2.32"]);
            let connection: ConnectionCfg = serde_json::from_value(json!({"type": "mqtt", "host": host})).unwrap();
            (
                format!("a stream over {name} to {host}: {body}"),
                Box::new(move |w, a, me, on| {
                    w.create_stream_and_connection(a, me, &body, (name, &connection), Some(on))
                }),
            )
        }
        _ => {
            let grant = (chance.below(3) > 0).then_some(grant);
            (
                format!("{tag} can be written: {grant:?}"),
                Box::new(move |w, a, me, on| w.set_tag_grant(a, me, &on_id, tag, grant.as_ref(), Some(on))),
            )
        }
    };
    (format!("{id}: {what}"), id, edit)
}

/// Many changes after each other, each made the quick way in one plant and with the whole project in its twin: the same answers,
/// refusals, warnings, revisions and projects, and nothing is saved that would not load.
#[test]
fn whatever_is_changed_the_quick_way_ends_as_the_long_way_does() {
    let (audit, me) = (AuditLog::new(None), me());
    let (mut quick_ones, mut refused, mut twice) = (0, 0, 0);
    for seed in 1..=6_u64 {
        let mut chance = Chance(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let (quick, whole) = (Folder::with(&rich(), RICH_NODE), Folder::with(&rich(), RICH_NODE));
        for dir in [&quick, &whole] {
            let on = config_revision(&dir.0);
            ConfigWriter::new(&dir.0).create_channel(&audit, &me, &json!({"name": "Third"}), Some(&on)).unwrap();
        }
        let mut said = Vec::new();
        for _ in 0..80 {
            let (what, id, edit) = any_edit(&mut chance);
            said.push(what);
            let made_quickly = Partial::of(&quick.0, &id).unwrap().is_some_and(|p| !p.without_tags.is_empty());
            let on = config_revision(&quick.0);
            let end = |w: ConfigWriter| match edit(&w, &audit, &me, &on) {
                Ok(o) => Ok(json!({"changes": o.changes, "revision": o.revision, "updated": o.references_updated,
                                   "data": o.data, "warnings": o.warnings})),
                Err(e) => Err((e.status, e.message, e.errors)),
            };
            let one = end(ConfigWriter::new(&quick.0));
            let other = end(ConfigWriter::new(&whole.0).with_whole_projects());
            assert_eq!(one, other, "seed {seed}: {said:#?}");
            let now = project(&quick.0).unwrap();
            assert_eq!(now, project(&whole.0).unwrap(), "seed {seed}: {said:#?}");
            assert_eq!(node_text(&quick.0).unwrap(), node_text(&whole.0).unwrap(), "seed {seed}: {said:#?}");
            twice += usize::from(
                one.as_ref().is_ok_and(|o| made_quickly && o["warnings"].to_string().contains("get both messages")),
            );
            crate::config::loader::load_with(&quick.0, &now).unwrap_or_else(|e| panic!("seed {seed}: {e}: {said:#?}"));
            quick_ones += usize::from(made_quickly && one.is_ok());
            refused += usize::from(one.is_err());
        }
    }
    assert!(quick_ones > 100 && refused > 100, "{quick_ones} quick, {refused} refused: the changes do not try enough");
    assert!(twice > 20, "{twice} quick ones with the warning of a topic that gets everything twice");
}

/// The devices whose tags are left out are not checked again, so there has to be a version to build on that is known to load.
#[test]
fn a_change_is_not_made_the_quick_way_on_top_of_a_project_that_does_not_load() {
    let dir = Folder::with(&plant(), NODE);
    let (audit, me) = (AuditLog::new(None), me());
    let add = |name: &str| {
        let body = json!({"name": name, "address": "CONST(2)", "dtype": "int16"});
        ConfigWriter::new(&dir.0).create_tags(&audit, &me, "Line/Pump", &body, Some(&config_revision(&dir.0)))
    };
    let quick = || Partial::of(&dir.0, "Line/Pump").unwrap().is_some();
    move_in(&dir.0).unwrap();
    assert!(!quick(), "nobody has loaded it");
    add("One").unwrap();
    assert!(quick(), "the change has loaded all of it");
    add("Two").unwrap();
    assert!(quick(), "and what is built on it loads too");
    // a fault in another device, from an engine that did not mind
    let mut bad = project(&dir.0).unwrap();
    bad["channels"][0]["devices"][2]["tags"][0]["name"] = json!("_Speed");
    let _ = save(&dir.0, vec![Document::Project(bad)], None, &note(&me)).unwrap();
    assert!(!quick());
    let before = config_revision(&dir.0);
    assert!(add("Three").unwrap_err().message.contains("_Speed"));
    assert_eq!(config_revision(&dir.0), before, "nothing was saved");
    // and one that somebody has loaded is one to build on
    let mut good = project(&dir.0).unwrap();
    good["channels"][0]["devices"][2]["tags"][0]["name"] = json!("Speed");
    let _ = save(&dir.0, vec![Document::Project(good)], None, &note(&me)).unwrap();
    load_config(&dir.0).unwrap();
    assert!(quick());
}

/// A device the engine warns of keeps its tags, so that the answer has the warning.
#[test]
fn a_device_that_warns_is_there_with_its_tags() {
    let dir = Folder::with(&rich(), RICH_NODE);
    move_in(&dir.0).unwrap();
    load_config(&dir.0).unwrap();
    let part = Partial::of(&dir.0, "Line/Fan").unwrap().unwrap();
    let devices = part.doc["channels"][0]["devices"].as_array().unwrap();
    assert!(!devices[4]["tags"].as_array().unwrap().is_empty(), "a tag of Clash is a group too");
    assert!(devices[6]["tags"].as_array().unwrap().is_empty(), "nothing is said of Plain");
    assert!(part.warnings.iter().any(|w| w.starts_with("Line/Clash: ")), "{:?}", part.warnings);
    let loaded = crate::config::loader::load_with(&dir.0, &part.doc).unwrap();
    assert_eq!(loaded.warnings, *part.warnings, "so a change is made with this part");
}
