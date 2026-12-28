//! A window across a restart: a new state with a monotonic clock that begins somewhere else, and the time the engine was off.

use std::sync::atomic::{AtomicI64, Ordering};

use opentag_core::config::streams::ScriptLimits;
use opentag_core::config::DType;
use opentag_core::value::Value;

use super::*;
use crate::derived::{DerivedSet, Out, Reading};

/// One run of the engine: its state, its monotonic clock, and the clock on the wall.
struct Run {
    set: DerivedSet,
    state: DerivedState,
    mono: Arc<AtomicI64>,
    wall: i64,
    loaded: Loaded,
    status: Arc<Mutex<PersistStatus>>,
}

fn at(s: &str) -> i64 {
    DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis()
}

fn utc(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap()
}

fn spec(extra: Json) -> DerivedSpec {
    let mut v = json!({"id": "w", "path": "D/C/w", "dtype": "float64", "kind": "window", "inputs": {"x": "P/D/x"},
                       "aggregate": "avg", "window_ms": 60_000, "persist": true});
    v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let s: DerivedSpec = serde_json::from_value(v).unwrap();
    s.validate("derived[0]").unwrap();
    s
}

fn folder(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("opentag-windows-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d.join("derived-state.windows.json")
}

impl Run {
    /// Start the engine at a time of the wall; its monotonic clock begins at `mono`.
    fn start(file: &Path, specs: &[DerivedSpec], wall: i64, mono: i64) -> Run {
        let clock = Arc::new(AtomicI64::new(mono));
        let read = clock.clone();
        let state = DerivedState { mono: Arc::new(move || read.load(Ordering::Relaxed)), ..Default::default() };
        let loaded = load_into(file, specs, &state, utc(wall));
        let set = DerivedSet::build(specs, &|_| Some(DType::Float64), &ScriptLimits::default(), state.clone());
        Run { set, state, mono: clock, wall, loaded, status: Default::default() }
    }

    fn pass_time(&mut self, ms: i64) {
        self.wall += ms;
        self.mono.fetch_add(ms, Ordering::Relaxed);
    }

    async fn sees(&self, v: f64) -> Out {
        let input = Reading { value: Some(Value::Float(v)), quality: Quality::Good, ts: Some(utc(self.wall)) };
        self.set.evaluate(0, &[input], utc(self.wall)).await
    }

    fn file(&self, path: &Path) -> WindowFile {
        WindowFile::new(path.to_path_buf(), self.state.clone(), self.status.clone())
    }

    fn save(&self, path: &Path) -> u64 {
        self.file(path).save(utc(self.wall)).unwrap()
    }
}

fn value(o: &Out) -> Option<f64> {
    o.value.as_ref().and_then(Value::as_f64)
}

const T0: &str = "2026-12-01T10:00:00Z";

/// Samples 10, 20, 30, ten seconds apart, the last one at the moment the engine stops.
async fn three_samples(path: &Path, specs: &[DerivedSpec]) -> i64 {
    let mut run = Run::start(path, specs, at(T0), 5_000_000);
    for v in [10.0, 20.0, 30.0] {
        run.pass_time(10_000);
        run.sees(v).await;
    }
    assert!(run.save(path) > 0);
    run.wall
}

#[tokio::test]
async fn a_window_goes_on_after_a_restart_and_the_time_the_engine_was_off_has_no_samples() {
    let path = folder("gap");
    for (aggregate, want) in [("avg", 25.0), ("min", 10.0), ("max", 40.0), ("sum", 100.0), ("count", 4.0)] {
        let specs = [spec(json!({"aggregate": aggregate}))];
        let stopped = three_samples(&path, &specs).await;
        // off for 30 s; the monotonic clock begins anew
        let run = Run::start(&path, &specs, stopped + 30_000, 7);
        assert_eq!(run.loaded, Loaded { restored: 1, problem: None });
        let o = run.sees(40.0).await;
        assert_eq!(
            (o.quality, value(&o)),
            (Quality::Good, Some(want)),
            "{aggregate}: three before the gap and one after"
        );
    }
}

#[tokio::test]
async fn samples_grow_older_while_the_engine_is_off() {
    let path = folder("older");
    let specs = [spec(json!({}))];
    let stopped = three_samples(&path, &specs).await;
    // 45 s later the ones at 10 and 20 s are 65 and 55 s old: one has left the window of a minute
    let run = Run::start(&path, &specs, stopped + 45_000, 0);
    assert_eq!(value(&run.sees(40.0).await), Some(30.0), "(20 + 30 + 40) / 3");
    // and after a longer stop none is left: the window starts as it did without the file
    let run = Run::start(&path, &specs, stopped + 60_000, 0);
    assert_eq!(run.loaded, Loaded { restored: 0, problem: None });
    assert_eq!(value(&run.sees(40.0).await), Some(40.0));
}

#[tokio::test]
async fn a_rate_is_measured_across_the_gap() {
    let path = folder("rate");
    let specs = [spec(json!({"aggregate": "rate", "per": "second"}))];
    let stopped = three_samples(&path, &specs).await;
    let run = Run::start(&path, &specs, stopped + 30_000, 0);
    // the counter went on: from 10 to 60 in 50 s
    assert_eq!(value(&run.sees(60.0).await), Some(1.0));
}

#[tokio::test]
async fn a_clock_behind_the_file_starts_the_windows_empty_and_says_so() {
    let path = folder("behind");
    let specs = [spec(json!({}))];
    let stopped = three_samples(&path, &specs).await;
    // a computer without a battery for its clock starts in the past
    let run = Run::start(&path, &specs, stopped - 3_600_000, 0);
    assert_eq!(run.loaded.restored, 0);
    assert!(run.loaded.problem.as_ref().unwrap().contains("3600 s behind"), "{:?}", run.loaded);
    assert_eq!(value(&run.sees(40.0).await), Some(40.0));
    // a correction of a second between two starts is no reason to lose them
    let run = Run::start(&path, &specs, stopped - 1000, 0);
    assert_eq!(value(&run.sees(40.0).await), Some(25.0));
}

#[tokio::test]
async fn a_tumbling_window_goes_on_and_shows_what_it_showed() {
    let path = folder("tumbling");
    let specs = [spec(json!({"window_mode": "tumbling"}))];
    let mut run = Run::start(&path, &specs, at(T0), 0);
    run.sees(1.0).await;
    run.pass_time(60_000);
    assert_eq!(value(&run.sees(10.0).await), Some(1.0));
    run.pass_time(20_000);
    run.sees(20.0).await;
    run.save(&path);
    let stopped = run.wall;

    // back within the window: the last one that ended is still shown, and this one ends when it would have
    let mut run = Run::start(&path, &specs, stopped + 10_000, 900_000);
    assert_eq!(run.loaded.restored, 1);
    assert_eq!(value(&run.sees(30.0).await), Some(1.0));
    run.pass_time(30_000);
    assert_eq!(value(&run.sees(0.0).await), Some(20.0), "10, 20 and 30");
    // back when it is over: its answer is that of the samples it got
    let run = Run::start(&path, &specs, stopped + 50_000, 0);
    assert_eq!(value(&run.sees(0.0).await), Some(15.0), "10 and 20");
    // back after another whole window went by: that one is empty
    let run = Run::start(&path, &specs, stopped + 110_000, 0);
    assert_eq!(run.sees(0.0).await.quality, Quality::Stale);
}

#[tokio::test]
async fn an_hour_on_the_clock_holds_the_samples_from_before_and_after_a_restart() {
    let path = folder("hour");
    let specs = [spec(json!({"window_ms": 3_600_000, "window_mode": "tumbling", "window_align": "clock",
                             "time_zone": "Asia/Kolkata"}))];
    let mut run = Run::start(&path, &specs, at("2026-12-01T10:05:00+05:30"), 0);
    run.sees(10.0).await;
    run.pass_time(600_000);
    run.sees(20.0).await;
    run.save(&path);
    let mut run = Run::start(&path, &specs, at("2026-12-01T10:45:00+05:30"), 0);
    run.sees(60.0).await;
    run.pass_time(900_000);
    assert_eq!(value(&run.sees(0.0).await), Some(30.0), "at eleven: 10, 20 and 60");
}

#[tokio::test]
async fn only_windows_that_ask_for_it_are_written_and_an_unchanged_one_is_not_written_again() {
    let path = folder("which");
    let mut other = spec(json!({"id": "other", "path": "D/C/other"}));
    other.persist = None;
    let specs = [spec(json!({})), other];
    let mut run = Run::start(&path, &specs, at(T0), 0);
    for i in 0..2 {
        let input = Reading { value: Some(Value::Float(1.0)), quality: Quality::Good, ts: None };
        run.set.evaluate(i, &[input], utc(run.wall)).await;
    }
    let file = run.file(&path);
    assert!(file.save(utc(run.wall)).unwrap() > 0);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("\"w\"") && !text.contains("other"), "{text}");
    run.pass_time(1000);
    assert_eq!(file.save(utc(run.wall)).unwrap(), 0, "no sample came: nothing to write");
    run.sees(2.0).await;
    assert!(file.save(utc(run.wall)).unwrap() > 0);
}

#[tokio::test]
async fn a_changed_definition_starts_a_new_window() {
    let path = folder("changed");
    let stopped = three_samples(&path, &[spec(json!({}))]).await;
    let run = Run::start(&path, &[spec(json!({"window_ms": 90_000}))], stopped, 0);
    assert_eq!(run.loaded, Loaded { restored: 0, problem: None });
    assert_eq!(value(&run.sees(40.0).await), Some(40.0));
}

#[tokio::test]
async fn a_file_that_cannot_be_used_costs_the_samples_and_not_the_start() {
    let path = folder("broken");
    let specs = [spec(json!({}))];
    std::fs::write(&path, "{\"format\": 1, \"saved_at\": \"2026-").unwrap();
    let run = Run::start(&path, &specs, at(T0), 0);
    assert!(run.loaded.problem.as_ref().unwrap().contains(".corrupt"), "{:?}", run.loaded);
    assert!(!path.exists(), "it was moved aside");
    assert_eq!(value(&run.sees(4.0).await), Some(4.0));
    run.save(&path);
    // one entry with a sample from the future: that window starts empty and is named
    let text = std::fs::read_to_string(&path).unwrap().replace("[[0,4.0]]", "[[-5,4.0]]");
    std::fs::write(&path, &text).unwrap();
    let run = Run::start(&path, &specs, at(T0), 0);
    assert_eq!(run.loaded.restored, 0);
    assert!(run.loaded.problem.as_ref().unwrap().ends_with("start empty: w"), "{:?} {text}", run.loaded);
}

#[tokio::test]
async fn a_file_that_cannot_be_written_is_reported_and_stops_nothing() {
    let path = folder("unwritable").with_file_name("no-such-folder").join("w.json");
    std::fs::write(path.parent().unwrap(), "a file where the folder should be").unwrap();
    let run = Run::start(&path, &[spec(json!({}))], at(T0), 0);
    run.sees(1.0).await;
    assert!(run.file(&path).save(utc(run.wall)).is_err());
    assert!(lock(&run.status).last_error.as_ref().unwrap().contains("no-such-folder"));
}

#[tokio::test]
async fn the_last_write_is_at_the_stop_whatever_the_interval() {
    let path = folder("stop");
    let run = Run::start(&path, &[spec(json!({}))], at(T0), 0);
    run.sees(1.0).await;
    let stop = CancellationToken::new();
    let task = tokio::spawn(Arc::new(run.file(&path)).run(Duration::from_secs(3600), stop.clone()));
    stop.cancel();
    task.await.unwrap();
    assert!(path.exists());
}

#[test]
fn the_largest_file_is_small_enough_and_written_so_seldom_that_a_disk_bears_it() {
    use opentag_core::config::derived::MAX_KEPT_WINDOW_SAMPLES;
    // samples a second apart over a day, with all the digits a measured value has
    let ring = (0..MAX_KEPT_WINDOW_SAMPLES).map(|i| (i * 1000, 20.0 + (i as f64) / 7.0)).collect();
    let times = Times { mono: MAX_KEPT_WINDOW_SAMPLES * 1000, wall: 0, on_the_clock: false };
    let bytes = held_json(&Held { ring, ..Held::NOTHING }, times).to_string().len() as u64;
    assert!(bytes < 4 << 20, "{bytes}");
    let minute = Duration::from_secs(60);
    assert_eq!(pause_after(minute, 20_000), minute);
    let pause = pause_after(minute, bytes);
    assert!(pause > minute && bytes / pause.as_secs() <= BYTES_PER_SECOND + 100, "{bytes} every {pause:?}");
}
