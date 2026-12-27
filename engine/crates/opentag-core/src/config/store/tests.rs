use std::sync::atomic::{AtomicU32, Ordering};

use super::*;
use crate::config::audit::AuditLog;
use crate::config::writes::ConfigWriter;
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
    let part = Partial::of(&dir.0, "Line/Pump").unwrap().unwrap();
    let tags = |i: usize| part.doc["channels"][0]["devices"][i]["tags"].as_array().unwrap().len();
    assert_eq!(
        [tags(0), tags(1), tags(2), tags(3)],
        [2, 2, 0, 1],
        "changed, named by an alarm, neither, can be written"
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
