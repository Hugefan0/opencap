//! A KEPServerEX project into this one: the dry run, the import that waits to be applied, and the merge into what an
//! earlier import made (D-412).

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use opentag_core::config::kep_import::{import_kep, write_outputs_v2};
use opentag_core::config::PollerConfig;
use serde_json::{json, Value};

use crate::client::{empty_project, revision, Api, Dir, ADMIN, VIEWER};
use crate::engine::Engine;

const IMPORT: &str = "/api/v1/project/import";
const UNKNOWN: &str = "00000000000000000000000000000000";

/// The export of a KEPServerEX project.
fn export() -> Vec<u8> {
    let path = "../../../tests/fixtures/project_sample.json";
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(path)).unwrap()
}

fn files(d: &Dir) -> Vec<(String, Vec<u8>)> {
    let entries = std::fs::read_dir(&**d).unwrap().map(Result::unwrap).filter(|entry| entry.path().is_file());
    let mut files: Vec<_> = entries
        .map(|entry| (entry.file_name().to_string_lossy().into_owned(), std::fs::read(entry.path()).unwrap()))
        .collect();
    files.sort();
    files
}

#[tokio::test]
async fn every_step_is_for_an_admin() {
    let d = Dir::with_project(&empty_project(), "instance: t\n");
    let a = Api::of(Arc::new(Engine::default()), &d);
    for (method, path) in [
        ("POST", IMPORT.to_string()),
        ("POST", format!("{IMPORT}?stage=true")),
        ("GET", format!("{IMPORT}/{UNKNOWN}")),
        ("POST", format!("{IMPORT}/{UNKNOWN}/apply")),
        ("DELETE", format!("{IMPORT}/{UNKNOWN}")),
    ] {
        a.ask(method, &path).body(export()).await.expect(401);
        a.ask(method, &path).by(VIEWER).body(export()).await.expect(403);
    }
    a.get(&format!("{IMPORT}/{UNKNOWN}")).by(ADMIN).await.expect(404);
    a.post(IMPORT).by(ADMIN).await.expect(422);
    a.post(&format!("{IMPORT}?stage=true")).by(ADMIN).body("nonsense").await.expect(422);
    a.post(&format!("{IMPORT}?prefer=mine")).by(ADMIN).body(export()).await.expect(422);
}

/// What the wizard does: upload, look at the report, apply with the reload.
#[tokio::test]
async fn an_import_waits_until_it_is_applied_or_discarded() {
    let d = Dir::with_project(&empty_project(), "instance: t\n");
    let engine = Arc::new(Engine::default());
    let a = Api::of(engine.clone(), &d);
    let before = d.text("project.json");
    let upload = || a.post(&format!("{IMPORT}?stage=true&filename=plant.json")).by(ADMIN).body(export());
    let staged = upload().await;
    let etag = staged.header("ETag").to_string();
    let staged = staged.expect(200);
    let (id, rev) = (staged["import_id"].as_str().unwrap().to_string(), revision(&staged));
    assert_eq!(etag, format!("\"{rev}\""));
    assert_eq!(
        (&staged["kind"], &staged["staged"], &staged["applied"], &staged["pending_reload"]),
        (&json!("kepserver"), &json!(true), &json!(false), &json!(false))
    );
    assert_eq!(staged["import_summary"]["source"]["file"], "plant.json");
    let one = format!("{IMPORT}/{id}");
    assert_eq!(a.get(&one).by(ADMIN).await.expect(200)["import_id"], id.as_str());
    assert_eq!(d.text("project.json"), before);

    let apply = |query: &str| a.post(&format!("{one}/apply{query}"));
    apply("").by(VIEWER).at(&rev).await.expect(403);
    apply("").by(ADMIN).await.expect(428);
    apply("").by(ADMIN).at("old").await.expect(412);
    assert_eq!(engine.reloads.load(Ordering::SeqCst), 0);
    let done = apply("?apply=true").by(ADMIN).at(&rev).await;
    let etag = done.header("ETag").to_string();
    let done = done.expect(200);
    assert_eq!((&done["applied"], &done["import_id"]), (&json!(true), &json!(id)));
    assert_eq!(done["files"], json!(["project.json", ".import-base.json"]));
    assert!(done.get("reload").is_some() && done.get("reload_error").is_none(), "{done}");
    assert_eq!(engine.reloads.load(Ordering::SeqCst), 1);
    assert_ne!(revision(&done), rev);
    assert_eq!(etag, format!("\"{}\"", revision(&done)));
    assert!(d.text("project.json").contains("SITE MODBUS"));
    // it is used up
    apply("").by(ADMIN).at(&revision(&done)).await.expect(404);
    a.get(&one).by(ADMIN).await.expect(404);

    let another = upload().await.expect(200)["import_id"].as_str().unwrap().to_string();
    let another = (format!("{IMPORT}/{another}"), another);
    a.delete(&another.0).by(VIEWER).await.expect(403);
    assert_eq!(a.delete(&another.0).by(ADMIN).await.expect(200)["discarded"], another.1);
    a.delete(&another.0).by(ADMIN).await.expect(404);

    // without a word in the query it is a dry run: a report, and nothing is kept
    let dry = a.post(IMPORT).by(ADMIN).body(export()).await.expect(200);
    assert_eq!((&dry["dry_run"], dry.get("import_id")), (&json!(true), None), "{dry}");
    assert_eq!(d.actions(), ["config.import_kep"]);
    assert!(d.text("audit.jsonl").contains("plant.json"));
}

/// A second import is merged into what the first has made and somebody may have changed since.
#[tokio::test]
async fn the_next_export_of_the_same_plant_is_merged() {
    let d = Dir::new();
    let first = d.join("first.json");
    std::fs::write(&first, export()).unwrap();
    let mut imported = import_kep(&first, &PollerConfig::default().defaults).unwrap();
    write_outputs_v2(&mut imported, &d, &d.join("reports")).unwrap();
    let engine = Arc::new(Engine::default());
    let a = Api::of(engine.clone(), &d);

    // the host of one device is another
    let export = export();
    let mut next: Value = serde_json::from_slice(export.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&export)).unwrap();
    let mut channels = next["project"]["channels"].as_array_mut().unwrap().iter_mut();
    let device = channels.find_map(|channel| {
        let mut devices = channel["devices"].as_array_mut()?.iter_mut();
        devices.find(|device| device.get("servermain.DEVICE_ID_STRING").is_some())
    });
    device.unwrap()["servermain.DEVICE_ID_STRING"] = json!("192.0.2.222");
    let next = next.to_string();

    // the sign-in is in the audit log by now
    a.session(ADMIN).await;
    let before = files(&d);
    let import = |query: &str| a.post(&format!("{IMPORT}{query}")).by(ADMIN).body(next.clone());
    let dry = import("?filename=plant2.json").await.expect(200);
    assert_eq!(
        (&dry["format"], &dry["dry_run"], &dry["merge"]["base"]),
        (&json!("project_v2"), &json!(true), &json!("recorded"))
    );
    assert_eq!(dry["merge"]["summary"]["devices_changed"].as_array().unwrap().len(), 1, "{dry}");
    assert!(files(&d) == before, "a dry run writes nothing");

    let staged = import("?stage=true").await.expect(200);
    let apply = format!("{IMPORT}/{}/apply?apply=true", staged["import_id"].as_str().unwrap());
    let done = a.post(&apply).by(ADMIN).at(&revision(&staged)).await.expect(200);
    assert_eq!(done["files"], json!(["project.json", ".import-base.json"]));
    assert_eq!(engine.reloads.load(Ordering::SeqCst), 1);
    assert_ne!(revision(&done), revision(&staged));
    assert!(d.versions() >= 2, "the version before is kept");
    assert!(d.text("project.json").contains("192.0.2.222"));
    let log = d.text("audit.jsonl");
    assert!(log.contains("config.import_kep") && log.contains("project_v2"), "{log}");
    // and once more: there is nothing to change
    let again = import("?dry_run=false").at(&revision(&done)).await.expect(200);
    assert_eq!(again["files"], json!([]), "{again}");
}
