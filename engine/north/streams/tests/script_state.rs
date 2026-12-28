//! Stream scripts that keep `ctx.state` (`persist: true`) and read their code from a project file (`file:`): the state
//! survives a restart of the streams task, a corrupt state file is moved aside, a state that is not JSON or is too big is
//! refused, and a script file is read from the project directory only.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use opentag_core::config::streams::StreamSpec;
use opentag_core::config::{Channel, DType, Device, Tag};
use opentag_core::store::{DeviceWriter, TagStore};
use opentag_core::value::{TagValue, Value};
use opentag_north::plugin::{self, DeviceStatusReader, NorthContext, NorthHandle};
use opentag_streams::catalog::Catalog;
use opentag_streams::engine::{Clock, CollectingSink, StreamStats, StreamsPlugin};
use opentag_streams::script_state::ScriptEnv;
use serde_json::{json, Value as Json};

fn base() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap()
}

fn clock() -> Clock {
    let start = tokio::time::Instant::now();
    Arc::new(move || base() + chrono::Duration::from_std(tokio::time::Instant::now() - start).unwrap())
}

fn channel() -> Channel {
    let tags = vec![Tag::new("FLOW", "1", DType::Float32)];
    Channel {
        name: "Plant A".into(),
        enabled: true,
        description: None,
        devices: vec![Device::new("Plant A/PLC1", "Plant A", "PLC1", "simulator", "192.0.2.1", 502, tags)],
    }
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opentag-script-state-it-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("project/scripts")).unwrap();
    d
}

fn env(d: &Path) -> ScriptEnv {
    ScriptEnv {
        project_dir: Some(d.join("project")),
        state_dir: Some(d.join("data/script-state")),
        flush_every: Some(Duration::from_secs(5)),
    }
}

fn spec(id: &str, shape: Json) -> StreamSpec {
    serde_json::from_value(json!({"id": id, "select": {"include": ["Plant A/PLC1/FLOW"]},
        "trigger": {"kind": "on_change"}, "shape": shape,
        "sink": {"type": "mqtt", "connection": "c", "topic": "t"}}))
    .unwrap()
}

const COUNTER: &str =
    "export default (frame, ctx) => { ctx.state.n = (ctx.state.n || 0) + 1; return {n: ctx.state.n}; }";

fn persisting(id: &str) -> StreamSpec {
    spec(id, json!({"kind": "script", "source": COUNTER, "persist": true}))
}

struct Rig {
    store: Arc<TagStore>,
    writer: DeviceWriter,
    sink: Arc<CollectingSink>,
    v: std::cell::Cell<f64>,
}

fn rig() -> Rig {
    let store = Arc::new(TagStore::with_options(64, None));
    let writer = store.register(&channel().devices[0]);
    Rig { store, writer, sink: Arc::new(CollectingSink::default()), v: std::cell::Cell::new(0.0) }
}

impl Rig {
    /// A new value for the tag (a change) and the time for the stream to see it.
    async fn tick(&self) {
        self.v.set(self.v.get() + 1.0);
        self.writer.update([("FLOW", &TagValue::good(Value::Float(self.v.get()), base()))]);
        tokio::time::sleep(Duration::from_millis(60)).await;
    }

    fn payloads(&self) -> Vec<String> {
        self.sink
            .messages
            .lock()
            .unwrap()
            .iter()
            .map(|(_, _, m)| String::from_utf8(m.payload.clone()).unwrap())
            .collect()
    }
}

struct Run {
    handle: NorthHandle,
    stats: Vec<(String, Arc<StreamStats>)>,
    problems: Vec<String>,
}

impl Run {
    fn stats(&self, id: &str) -> Arc<StreamStats> {
        self.stats.iter().find(|(i, _)| i == id).unwrap().1.clone()
    }
}

fn start(rig: &Rig, specs: &[StreamSpec], env: ScriptEnv) -> Run {
    let plugin = StreamsPlugin::build_in(
        specs,
        Catalog::from_channels(&[channel()]),
        rig.sink.clone(),
        clock(),
        None,
        Default::default(),
        env,
    );
    let stats = plugin.stats();
    let problems = plugin.problems().iter().map(|p| format!("{}: {}", p.stream, p.message)).collect();
    let ctx = NorthContext::new("streams", rig.store.reader(), DeviceStatusReader::new(|_| None));
    Run { handle: plugin::spawn(Box::new(plugin), ctx), stats, problems }
}

async fn stop(r: Run) {
    r.handle.stop(Duration::from_secs(2)).await;
}

fn state_file(d: &Path, id: &str) -> PathBuf {
    d.join("data/script-state").join(format!("{id}.json"))
}

fn saved(d: &Path, id: &str) -> Json {
    serde_json::from_slice::<Json>(&std::fs::read(state_file(d, id)).unwrap()).unwrap()["state"].clone()
}

#[tokio::test(start_paused = true)]
async fn state_survives_a_restart_of_the_streams() {
    let d = dir("restart");
    let rig = rig();
    let r = start(&rig, &[persisting("count")], env(&d));
    rig.tick().await;
    rig.tick().await;
    rig.tick().await;
    assert_eq!(rig.payloads(), [r#"{"n":1}"#, r#"{"n":2}"#, r#"{"n":3}"#]);
    assert!(!state_file(&d, "count").exists(), "nothing is written before the interval or a stop (debounce)");
    stop(r).await;
    assert_eq!(saved(&d, "count"), json!({"n": 3}), "a clean stop writes the last state");
    assert!(!d.join("data/script-state/.count.json.tmp").exists());

    // a reload builds the streams again: the counter goes on
    let r = start(&rig, &[persisting("count")], env(&d));
    rig.tick().await;
    assert_eq!(rig.payloads().last().unwrap(), r#"{"n":4}"#);
    assert_eq!(r.stats("count").state_problem(), None);
    stop(r).await;
    assert_eq!(saved(&d, "count"), json!({"n": 4}));
    // a stream that does not persist starts at 1 every time
    let plain = spec("plain", json!({"kind": "script", "source": COUNTER}));
    for _ in 0..2 {
        let r = start(&rig, std::slice::from_ref(&plain), env(&d));
        rig.tick().await;
        assert_eq!(rig.payloads().last().unwrap(), r#"{"n":1}"#);
        stop(r).await;
    }
    assert!(!state_file(&d, "plain").exists());
}

#[tokio::test(start_paused = true)]
async fn state_is_written_on_an_interval_when_it_changed() {
    let d = dir("interval");
    let rig = rig();
    let r = start(&rig, &[persisting("count")], env(&d));
    rig.tick().await;
    rig.tick().await;
    assert!(!state_file(&d, "count").exists());
    tokio::time::sleep(Duration::from_secs(6)).await;
    // the blocking write runs on a real thread: give it the time
    for _ in 0..50 {
        if state_file(&d, "count").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        tokio::task::yield_now().await;
    }
    assert_eq!(saved(&d, "count"), json!({"n": 2}), "written without a stop");
    assert_eq!(r.stats("count").state_saves.load(Relaxed), 1);
    let mtime = std::fs::metadata(state_file(&d, "count")).unwrap().modified().unwrap();
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(
        std::fs::metadata(state_file(&d, "count")).unwrap().modified().unwrap(),
        mtime,
        "unchanged state is not rewritten"
    );
    stop(r).await;
}

#[tokio::test(start_paused = true)]
async fn a_corrupt_state_file_is_moved_aside_and_the_stream_starts_empty() {
    let d = dir("corrupt");
    std::fs::create_dir_all(d.join("data/script-state")).unwrap();
    std::fs::write(state_file(&d, "count"), "{this is not json").unwrap();
    let rig = rig();
    let r = start(&rig, &[persisting("count")], env(&d));
    assert!(r.problems.is_empty(), "the stream runs: {:?}", r.problems);
    let why = r.stats("count").state_problem().unwrap();
    assert!(why.contains("cannot be used") && why.contains("count.json.corrupt"), "{why}");
    assert!(d.join("data/script-state/count.json.corrupt").exists());
    rig.tick().await;
    assert_eq!(rig.payloads(), [r#"{"n":1}"#]);
    stop(r).await;
    assert_eq!(saved(&d, "count"), json!({"n": 1}), "a new file replaces the moved one");
}

#[tokio::test(start_paused = true)]
async fn a_changed_script_keeps_its_state_and_a_removed_stream_loses_it() {
    let d = dir("lifecycle");
    let rig = rig();
    let r = start(&rig, &[persisting("count"), persisting("other")], env(&d));
    rig.tick().await;
    stop(r).await;
    // another script text, same stream: the state is kept
    let changed = spec(
        "count",
        json!({"kind": "script", "persist": true,
               "source": "export default (f, ctx) => { ctx.state.n = (ctx.state.n || 0) + 10; return {n: ctx.state.n}; }"}),
    );
    let r = start(&rig, &[changed, persisting("other")], env(&d));
    rig.tick().await;
    assert_eq!(rig.payloads().last().unwrap(), r#"{"n":2}"#, "the second stream goes on from 1");
    assert!(rig.payloads().iter().any(|p| p == r#"{"n":11}"#), "{:?}", rig.payloads());
    stop(r).await;
    assert_eq!(saved(&d, "count"), json!({"n": 11}));
    // `other` is gone from the project, `count` stops persisting: both files are removed; a disabled stream keeps its file
    std::fs::write(state_file(&d, "off"), r#"{"format":1,"stream":"off","saved_at":"t","state":{"n":5}}"#).unwrap();
    let mut off = persisting("off");
    off.enabled = false;
    let r = start(&rig, &[spec("count", json!({"kind": "script", "source": COUNTER})), off], env(&d));
    assert!(!state_file(&d, "count").exists() && !state_file(&d, "other").exists());
    assert!(state_file(&d, "off").exists(), "a disabled stream keeps its state");
    stop(r).await;
}

#[tokio::test(start_paused = true)]
async fn state_that_is_not_json_or_too_big_is_refused_and_the_last_state_stays() {
    let d = dir("refused");
    let rig = rig();
    let src = r#"export default (f, ctx) => {
        ctx.state.n = (ctx.state.n || 0) + 1;
        const v = f.samples[0].value;
        if (v === 2) ctx.state.fn = () => 1;
        if (v === 3) ctx.state.big = "x".repeat(70000);
        return {n: ctx.state.n};
    }"#;
    let s = spec("bad", json!({"kind": "script", "source": src, "persist": true}));
    let r = start(&rig, std::slice::from_ref(&s), env(&d));
    for _ in 0..4 {
        rig.tick().await;
    }
    // call 1 works; call 2 (a function) and call 3 (64 KiB) are refused and rolled back; call 4 goes on from call 1
    let st = r.stats("bad");
    assert_eq!(st.errors.load(Relaxed), 2, "{:?}", st.last_error());
    assert!(st.last_error().unwrap().1.contains("64 KiB") || st.last_error().unwrap().1.contains("cannot be saved"));
    stop(r).await;
    let state = saved(&d, "bad");
    assert_eq!(state, json!({"n": 2}));
    assert_eq!(rig.payloads(), [r#"{"n":1}"#, r#"{"n":2}"#]);
}

#[tokio::test(start_paused = true)]
async fn a_state_file_over_the_limit_is_not_used() {
    let d = dir("toobig");
    std::fs::create_dir_all(d.join("data/script-state")).unwrap();
    let big = json!({"format": 1, "stream": "count", "saved_at": "t", "state": {"n": 7, "pad": "x".repeat(70_000)}});
    std::fs::write(state_file(&d, "count"), big.to_string()).unwrap();
    let rig = rig();
    let r = start(&rig, &[persisting("count")], env(&d));
    assert!(r.stats("count").state_problem().unwrap().contains("limit"));
    rig.tick().await;
    assert_eq!(rig.payloads(), [r#"{"n":1}"#]);
    stop(r).await;
}

#[tokio::test(start_paused = true)]
async fn a_script_file_is_read_from_the_project_and_a_reload_reads_it_again() {
    let d = dir("file");
    let scripts = d.join("project/scripts");
    std::fs::write(scripts.join("a.js"), "export default () => ({v: 'one'})").unwrap();
    let rig = rig();
    let s = spec("f", json!({"kind": "script", "file": "scripts/a.js"}));
    let r = start(&rig, std::slice::from_ref(&s), env(&d));
    assert!(r.problems.is_empty(), "{:?}", r.problems);
    rig.tick().await;
    stop(r).await;
    // the file changed on disk: the next build (a reload) runs the new text
    std::fs::write(scripts.join("a.js"), "export default () => ({v: 'two'})").unwrap();
    let r = start(&rig, std::slice::from_ref(&s), env(&d));
    rig.tick().await;
    stop(r).await;
    assert_eq!(rig.payloads(), [r#"{"v":"one"}"#, r#"{"v":"two"}"#]);
    // a file with a syntax error says so, and the other streams run
    std::fs::write(scripts.join("a.js"), "export default () => {").unwrap();
    let ok = persisting("ok");
    let r = start(&rig, &[s.clone(), ok], env(&d));
    assert_eq!(r.problems.len(), 1, "{:?}", r.problems);
    assert!(r.problems[0].starts_with("f: ") && r.problems[0].contains("script"), "{:?}", r.problems);
    stop(r).await;
}

#[tokio::test(start_paused = true)]
async fn a_script_file_that_is_missing_or_leaves_the_project_is_refused() {
    let d = dir("escape");
    std::fs::write(d.join("outside.js"), "export default () => 'secret'").unwrap();
    std::fs::write(d.join("project/scripts/ok.js"), "export default () => 'ok'").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(d.join("outside.js"), d.join("project/scripts/link.js")).unwrap();
        std::os::unix::fs::symlink(&d, d.join("project/scripts/dir")).unwrap();
        std::os::unix::fs::symlink(d.join("project/scripts/ok.js"), d.join("project/scripts/inside.js")).unwrap();
    }
    std::fs::write(d.join("project/scripts/empty.js"), "  \n").unwrap();
    std::fs::create_dir_all(d.join("project/scripts/asdir.js")).unwrap();
    let rig = rig();
    let mut cases = vec![
        ("missing", "scripts/missing.js", "does not exist"),
        ("dotdot", "scripts/../outside.js", "relative path"),
        ("absolute", "/etc/passwd", "relative path"),
        ("outside scripts", "outside.js", "scripts/<name>.js"),
        ("empty", "scripts/empty.js", "is empty"),
        ("a directory", "scripts/asdir.js", "not a regular file"),
    ];
    #[cfg(unix)]
    {
        cases.push(("a link out", "scripts/link.js", "outside the project"));
        cases.push(("through a linked directory", "scripts/dir/outside.js", "outside the project"));
    }
    for (what, file, why) in cases {
        let r = start(&rig, &[spec("f", json!({"kind": "script", "file": file}))], env(&d));
        assert_eq!(r.problems.len(), 1, "{what}: {:?}", r.problems);
        assert!(r.problems[0].contains(why), "{what}: {:?}", r.problems);
        stop(r).await;
    }
    // a link that stays inside the project is fine
    #[cfg(unix)]
    {
        let r = start(&rig, &[spec("f", json!({"kind": "script", "file": "scripts/inside.js"}))], env(&d));
        assert!(r.problems.is_empty(), "{:?}", r.problems);
        stop(r).await;
    }
    // without a project directory (a preview of a draft in a build that has none)
    let r = start(&rig, &[spec("f", json!({"kind": "script", "file": "scripts/ok.js"}))], ScriptEnv::default());
    assert!(r.problems[0].contains("project directory"), "{:?}", r.problems);
    stop(r).await;
}
