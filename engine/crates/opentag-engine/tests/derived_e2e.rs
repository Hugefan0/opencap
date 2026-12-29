//! Derived tags against a **real** `opentag-engine run` (docs/spec/derived-tags.md): simulator inputs (constants, so
//! the answers are exact), a project v2 with derived tags of each kind, driven over the REST API. The MQTT payload is
//! read from the store-and-forward outbox (the broker address is closed, so every publish waits there). Simulator
//! devices only; nothing here can reach a PLC.

use std::time::Duration;

use serde_json::{json, Value};

mod common;
use common::{until, Node};

const DERIVED: &str = "Derived/Calc";

fn sim_device(name: &str, tags: Value) -> Value {
    json!({"id": format!("Sim/{name}"), "channel": "Sim", "name": name, "driver": "simulator", "host": "sim", "port": 0,
           "scan_ms": 200, "min_scan_ms": 200, "publish": {"sub_device_id": format!("SIM_{name}"), "interval_ms": 500}, "tags": tags})
}

fn project() -> Value {
    let a = sim_device(
        "S1",
        json!([{"name": "A", "address": "CONST(7)", "dtype": "float32"}, {"name": "B", "address": "CONST(5)", "dtype": "float32"},
               {"name": "Status", "address": "CONST(13)", "dtype": "uint16"},
               {"name": "Flow", "address": "CONST(3600)", "dtype": "float32"}]),
    );
    json!({"version": 2, "revision": 1, "name": "derived-e2e", "title": "Derived e2e",
    "channels": [{"name": "Sim", "devices": [a]}],
    "derived": [
      {"id": "sum", "path": "Derived/Calc/Sum", "dtype": "float64", "unit": "x", "inputs": {"a": "Sim/S1/A", "b": "Sim/S1/B"}, "expression": "a + b"},
      {"id": "twice", "path": "Derived/Calc/Totals.Twice", "dtype": "float64", "inputs": {"s": "Derived/Calc/Sum"}, "expression": "s * 2"},
      {"id": "avg", "path": "Derived/Calc/Avg", "dtype": "float64", "inputs": {"a": "Sim/S1/A", "b": "Sim/S1/B"}, "expression": "avg(a, b)"},
      {"id": "bit", "path": "Derived/Calc/Bit2", "dtype": "bool", "inputs": {"s": "Sim/S1/Status"}, "expression": "bit(s, 2)"},
      {"id": "scaled", "path": "Derived/Calc/Scaled", "dtype": "float64", "inputs": {"a": "Sim/S1/A"}, "expression": "scale(a, 0, 10, 0, 100)"},
      {"id": "script", "path": "Derived/Calc/Script", "dtype": "float64", "kind": "script", "inputs": {"a": "Sim/S1/A", "b": "Sim/S1/B"},
       "script": "ctx.state.n = (ctx.state.n ?? 0) + 1; return Math.max(a, b) + Math.min(a, b) * 0;"},
      {"id": "total", "path": "Derived/Calc/Total", "dtype": "float64", "kind": "totalizer", "inputs": {"f": "Sim/S1/Flow"}, "rate": "f", "per": "hour",
       "trigger": {"kind": "interval", "every_ms": 100}}
    ]})
}

fn values(n: &Node, device: &str) -> Value {
    let path = format!("/api/v1/devices/{}/values", device.replace(' ', "%20").replace('/', "%2F"));
    n.http("GET", &path, "vera", None).1
}

#[test]
fn derived_tags_follow_simulator_inputs_over_the_api_and_into_the_mqtt_payload() {
    let mut n = Node::with_project("derived", project(), false);
    until("every derived tag to be good", 40, || {
        let v = values(&n, DERIVED);
        ["Sum", "Totals.Twice", "Avg", "Bit2", "Scaled", "Script", "Total"]
            .iter()
            .all(|t| v[*t]["quality"] == json!("good"))
    });
    let v = values(&n, DERIVED);
    assert_eq!(v["Sum"]["value"], json!(12.0));
    assert_eq!(v["Totals.Twice"]["value"], json!(24.0), "a chain settles in one pass");
    assert_eq!(v["Avg"]["value"], json!(6.0));
    assert_eq!(v["Bit2"]["value"], json!(true), "13 is 0b1101");
    assert_eq!(v["Scaled"]["value"], json!(70.0));
    assert_eq!(v["Script"]["value"], json!(7.0), "the script path");
    assert_eq!(v["Sum"]["dtype"], json!("float64"));
    // the totalizer integrates 3600 per hour = 1 per second
    let first = values(&n, DERIVED)["Total"]["value"].as_f64().unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    let second = values(&n, DERIVED)["Total"]["value"].as_f64().unwrap();
    assert!(second - first > 0.8 && second - first < 3.0, "{first} -> {second}");

    // the device is a device: detail, status and the system-less read all answer
    let (code, detail) = n.http("GET", "/api/v1/devices/Derived%2FCalc/status", "vera", None);
    assert_eq!((code, detail["driver"].clone(), detail["tags"].clone()), (200, json!("derived"), json!(7)), "{detail}");
    let qualities = detail["qualities"].as_object().unwrap();
    assert_eq!(qualities.values().filter_map(|n| n.as_u64()).sum::<u64>(), 7, "each tag has one quality: {detail}");

    // derived tags are read-only for clients: no route writes to them
    let (code, _) = n
        .try_http(
            "POST",
            "/api/v1/writes/request",
            Some("ada"),
            &[],
            Some(&json!({"device": DERIVED, "tag": "Sum", "value": 1})),
        )
        .unwrap();
    assert!(
        code == 404 || code == 403 || code == 400 || code == 405 || code == 501 || code == 422,
        "a write to a derived tag is refused, got {code}"
    );

    // what the engine runs, and what the editor needs: state, preview, and a 422 with the line of a syntax error
    let (code, st) = n.http("GET", "/api/v1/derived/_state", "vera", None);
    assert_eq!((code, st["running"].clone(), st["problems"].clone()), (200, json!(true), json!([])), "{st}");
    let engine_of = |id: &str| st["tags"].as_array().unwrap().iter().find(|t| t["id"] == id).unwrap()["engine"].clone();
    assert_eq!(
        (engine_of("sum"), engine_of("script"), engine_of("total")),
        (json!("plain"), json!("script"), json!("totalizer"))
    );
    let draft = json!({"derived": {"id": "draft", "path": "Derived/Calc/Draft", "dtype": "float64", "inputs": {"a": "Sim/S1/A", "b": "Sim/S1/B"}, "expression": "a - b"}});
    let (code, pv) = n.http("POST", "/api/v1/derived/_preview", "ada", Some(&draft));
    assert_eq!(
        (code, pv["ok"].clone(), pv["engine"].clone(), pv["result"]["value"].clone()),
        (200, json!(true), json!("plain"), json!(2.0)),
        "{pv}"
    );
    assert_eq!(pv["inputs"][0]["reading"]["quality"], json!("good"));
    let mut broken = draft.clone();
    broken["derived"]["expression"] = json!("a +\n* b");
    let (code, pv) = n.http("POST", "/api/v1/derived/_preview", "ada", Some(&broken));
    assert_eq!((code, pv["ok"].clone()), (200, json!(false)));
    assert!(pv["errors"][0]["message"].as_str().unwrap().contains("line 2"), "{pv}");
    assert_eq!(n.http("POST", "/api/v1/derived/_preview", "vera", Some(&draft)).0, 403, "a viewer cannot preview");
    let mut post = draft["derived"].clone();
    post["expression"] = json!("a + nosuch");
    let (code, e) = n.change("POST", "/api/v1/derived", Some(&post));
    assert_eq!(code, 422, "{e}");
    assert_eq!(e["detail"][0]["loc"], json!(["derived", "draft", "expression"]));
    assert!(e["detail"][0]["msg"].as_str().unwrap().contains("nosuch"), "{e}");

    // the API edits the definition and a reload applies it
    let (code, list) = n.http("GET", "/api/v1/derived", "vera", None);
    assert_eq!((code, list["total"].clone()), (200, json!(7)));
    let mut changed = list["derived"][0].clone();
    changed["expression"] = json!("a * b");
    let (code, w) = n.change_from(list["revision"].as_str().unwrap(), "PUT", "/api/v1/derived/sum", Some(&changed));
    assert_eq!(code, 200, "{w}");
    assert_eq!(values(&n, DERIVED)["Sum"]["value"], json!(12.0), "not applied before the reload");
    let (code, _) = n.http("POST", "/api/v1/reload", "ada", None);
    assert_eq!(code, 200);
    until("the new expression", 40, || values(&n, DERIVED)["Sum"]["value"] == json!(35.0));
    until("the chain", 40, || values(&n, DERIVED)["Totals.Twice"]["value"] == json!(70.0));

    // MQTT: the publisher sends the derived device like any device (the broker is closed, so it waits in the outbox)
    until("a derived payload in the outbox", 40, || {
        outbox(&n).iter().any(|(t, p)| t.contains("derived") && p.contains("\"Sum\""))
    });
    let (topic, payload) =
        outbox(&n).into_iter().rev().find(|(t, p)| t.contains("derived") && p.contains("\"Sum\"")).unwrap();
    let body: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(body["Data"]["Sum"], json!(35.0), "{topic}: {payload}");
    assert_eq!(body["Data"]["Totals.Twice"], json!(70.0));
    assert_eq!(body["Data"]["Bit2"], json!(true));
    assert_eq!(body["DataValid"], json!(true), "{payload}");
    n.stop();
}

/// What the publisher queued: `(topic, payload)`, read with the engine's own outbox type from a copy of the file.
fn outbox(n: &Node) -> Vec<(String, String)> {
    let copy = n.dir.join("saf-read.sqlite");
    let src = n.dir.join("saf.sqlite");
    for ext in ["", "-wal", "-shm"] {
        let from = format!("{}{ext}", src.display());
        let to = format!("{}{ext}", copy.display());
        if std::path::Path::new(&from).exists() {
            let _ = std::fs::copy(&from, &to);
        }
    }
    let Ok(saf) = opentag_north::saf::StoreAndForward::open(&copy, 64 << 20) else { return Vec::new() };
    saf.peek(2000)
        .map(|m| m.into_iter().map(|m| (m.topic, String::from_utf8_lossy(&m.payload).to_string())).collect())
        .unwrap_or_default()
}

/// CPU seconds (user + system) and resident KiB of a process, from /proc (Linux).
fn proc_figures(pid: u32) -> (f64, u64) {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let f: Vec<&str> = stat[stat.rfind(')').unwrap() + 2..].split_whitespace().collect();
    let ticks: f64 = f[11].parse::<f64>().unwrap() + f[12].parse::<f64>().unwrap();
    let rss = std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:").map(|v| v.split_whitespace().next().unwrap().parse().unwrap()))
        .unwrap_or(0);
    (ticks / 100.0, rss)
}

/// The 50-device simulator load run: 50 simulator devices of 20 tags polled every 200 ms, with `LOAD_DERIVED` derived tags
/// (default 0) on top; prints the engine's CPU seconds over 20 s and its RSS. Run by hand, in release, with and without
/// derived tags: `LOAD_DERIVED=0 cargo test --release -p opentag-engine --test derived_e2e -- --ignored --nocapture load_50`.
#[test]
#[ignore = "a measurement, not a check"]
fn load_50_simulator_devices() {
    let extra: usize = std::env::var("LOAD_DERIVED").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let devices: Vec<Value> = (0..50)
        .map(|d| {
            let tags: Vec<Value> = (0..20)
                .map(|t| json!({"name": format!("T{t}"), "address": if t % 2 == 0 { "SINE(60000, 20, 95)" } else { "RAMP(30000, 0, 100)" }, "dtype": "float32"}))
                .collect();
            sim_device(&format!("D{d:02}"), json!(tags))
        })
        .collect();
    let derived: Vec<Value> = (0..extra)
        .map(|i| {
            let d = i % 50;
            json!({"id": format!("d{i}"), "path": format!("Derived/G{}/X{i}", i % 10), "dtype": "float64",
                   "inputs": {"a": format!("Sim/D{d:02}/T0"), "b": format!("Sim/D{d:02}/T1")}, "expression": "a * 2 + b"})
        })
        .collect();
    let mut p = json!({"version": 2, "revision": 1, "name": "load", "title": "Load", "channels": [{"name": "Sim", "devices": devices}]});
    if !derived.is_empty() {
        p["derived"] = json!(derived);
    }
    let n = Node::with_project("load", p, false);
    let pid = n.child.as_ref().unwrap().id();
    std::thread::sleep(Duration::from_secs(5));
    let (c0, _) = proc_figures(pid);
    std::thread::sleep(Duration::from_secs(20));
    let (c1, rss) = proc_figures(pid);
    println!(
        "LOAD derived={extra}: engine CPU {:.2} s over 20 s ({:.1} % of one core), RSS {} MiB",
        c1 - c0,
        (c1 - c0) / 20.0 * 100.0,
        rss / 1024
    );
    let mut n = n;
    n.stop();
}

// ------------------------------------------------------------------------------- persisted totalizers (D-571)

#[cfg(unix)]
fn restart_project() -> Value {
    let a = sim_device(
        "S1",
        json!([{"name": "Flow", "address": "CONST(3600)", "dtype": "float32"},
               {"name": "A", "address": "CONST(7)", "dtype": "float32"}]),
    );
    json!({"version": 2, "revision": 1, "name": "derived-restart", "title": "Derived restart",
    "channels": [{"name": "Sim", "devices": [a]}],
    "derived": [
      {"id": "total", "path": "Derived/Calc/Total", "dtype": "float64", "kind": "totalizer", "inputs": {"f": "Sim/S1/Flow"},
       "rate": "f", "per": "hour", "trigger": {"kind": "interval", "every_ms": 100}},
      {"id": "volatile", "path": "Derived/Calc/Volatile", "dtype": "float64", "kind": "totalizer", "inputs": {"f": "Sim/S1/Flow"},
       "rate": "f", "per": "hour", "persist": false, "trigger": {"kind": "interval", "every_ms": 100}},
      {"id": "avg", "path": "Derived/Calc/Avg", "dtype": "float64", "kind": "window", "inputs": {"a": "Sim/S1/A"},
       "aggregate": "avg", "window_ms": 60000, "trigger": {"kind": "interval", "every_ms": 200}},
      {"id": "cnt", "path": "Derived/Calc/Count", "dtype": "uint32", "kind": "window", "inputs": {"a": "Sim/S1/A"},
       "aggregate": "count", "window_ms": 60000, "trigger": {"kind": "interval", "every_ms": 200}},
      {"id": "kept", "path": "Derived/Calc/Kept", "dtype": "uint32", "kind": "window", "inputs": {"a": "Sim/S1/A"},
       "aggregate": "count", "window_ms": 600000, "trigger": {"kind": "interval", "every_ms": 200}, "persist": true},
      {"id": "today", "path": "Derived/Calc/Today", "dtype": "uint32", "kind": "window", "inputs": {"a": "Sim/S1/A"},
       "aggregate": "count", "window_ms": 1000, "window_mode": "tumbling", "window_align": "clock", "time_zone": "Asia/Kolkata",
       "trigger": {"kind": "interval", "every_ms": 200}}
    ]})
}

#[cfg(unix)]
fn total_of(n: &Node, tag: &str) -> f64 {
    values(n, DERIVED)[tag]["value"].as_f64().unwrap_or(f64::NAN)
}

#[cfg(unix)]
fn state_file(n: &Node) -> std::path::PathBuf {
    n.dir.join("derived-state.json") // next to the outbox (`saf.path`)
}

#[cfg(unix)]
fn saved_total(n: &Node, id: &str) -> Option<f64> {
    let text = std::fs::read_to_string(state_file(n)).ok()?;
    let doc: Value = serde_json::from_str(&text).ok()?;
    doc["totals"][id]["total"].as_f64()
}

#[cfg(unix)]
#[test]
fn a_persisted_total_survives_a_clean_stop_and_a_window_starts_empty() {
    let mut n = Node::prepare("derived-clean", restart_project(), false);
    // an hour between writes: only the clean stop can have written the file
    n.add_yaml("derived:\n  persist_interval_s: 3600\n");
    n.start();
    until("a total above 2 and a good average", 40, || {
        total_of(&n, "Total") >= 2.0 && total_of(&n, "Avg") == 7.0 && total_of(&n, "Count") >= 3.0
    });
    let (code, st) = n.http("GET", "/api/v1/derived/_state", "vera", None);
    assert_eq!(code, 200, "{st}");
    let p = &st["persistence"];
    assert_eq!(
        (p["running"].clone(), p["restored"].clone(), p["problem"].clone()),
        (json!(true), json!(0), Value::Null),
        "{p}"
    );
    assert!(p["file"].as_str().unwrap().ends_with("derived-state.json"), "{p}");
    assert!(!state_file(&n).exists(), "nothing written before the interval or a stop");
    assert_eq!(
        st["tags"].as_array().unwrap().iter().filter(|t| t["engine"] == "window").count(),
        4,
        "the engine says which tags are windows: {st}"
    );

    n.terminate();
    let saved = saved_total(&n, "total").expect("a clean stop writes the totals");
    assert!(saved >= 2.0, "{saved}");
    let text = std::fs::read_to_string(state_file(&n)).unwrap();
    assert!(!text.contains("volatile") && !text.contains("\"avg\""), "only persisted totals are in the file: {text}");

    n.start();
    until("the tag after the restart", 40, || total_of(&n, "Total").is_finite());
    let after = total_of(&n, "Total");
    assert!(after >= saved - 1e-6 && after < saved + 6.0, "the total continues: saved {saved}, now {after}");
    let (_, st) = n.http("GET", "/api/v1/derived/_state", "vera", None);
    assert_eq!(st["persistence"]["restored"], json!(1), "{st}");
    // a totalizer that does not persist begins again, and so does a window
    until("the volatile total", 40, || total_of(&n, "Volatile").is_finite());
    assert!(total_of(&n, "Volatile") < saved, "{} vs {saved}", total_of(&n, "Volatile"));
    until("the window to take its first samples", 40, || total_of(&n, "Count").is_finite());
    assert!(total_of(&n, "Count") < 8.0, "a window does not survive a restart: {}", total_of(&n, "Count"));
    n.stop();
}

#[cfg(unix)]
#[test]
fn a_window_that_asks_for_it_goes_on_with_its_samples_after_a_restart() {
    let mut n = Node::prepare("derived-window", restart_project(), false);
    // an hour between writes: only the clean stop can have written the file
    n.add_yaml("derived:\n  window_persist_interval_s: 3600\n");
    n.start();
    until("40 samples", 60, || total_of(&n, "Kept") >= 40.0);
    until("a second of the clock with its samples", 40, || (1.0..=6.0).contains(&total_of(&n, "Today")));
    let file = n.dir.join("derived-state.windows.json");
    assert!(!file.exists(), "nothing written before the interval or a stop");
    n.terminate();
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(saved["windows"].as_object().unwrap().keys().collect::<Vec<_>>(), ["kept"], "only what asks for it");
    let samples = saved["windows"]["kept"]["samples"].as_array().unwrap().len() as f64;
    assert!(samples >= 40.0, "{samples}");

    n.start();
    until("the windows after the restart", 40, || {
        total_of(&n, "Kept").is_finite() && total_of(&n, "Count").is_finite()
    });
    let (kept, count) = (total_of(&n, "Kept"), total_of(&n, "Count"));
    assert!(kept > samples && count < samples, "one goes on from {samples} with {kept}, one starts empty with {count}");
    let (_, st) = n.http("GET", "/api/v1/derived/_state", "vera", None);
    let w = &st["persistence"]["windows"];
    assert_eq!(
        (w["running"].clone(), w["restored"].clone(), w["problem"].clone()),
        (json!(true), json!(1), Value::Null)
    );
    assert_eq!(n.logged("derived.windows_restored").len(), 1);

    // a file nobody can read costs the samples, not the start
    n.terminate();
    std::fs::write(&file, "{\"format\": 1,").unwrap();
    n.start();
    until("the window without its file", 40, || total_of(&n, "Kept").is_finite());
    assert!(total_of(&n, "Kept") < samples);
    let (_, st) = n.http("GET", "/api/v1/derived/_state", "vera", None);
    assert!(st["persistence"]["windows"]["problem"].as_str().unwrap().contains(".corrupt"), "{st}");
    assert_eq!(n.logged("derived.windows_unusable").len(), 1);

    // and a file that cannot be written is in the log
    std::fs::create_dir(&file).unwrap();
    n.terminate();
    assert_eq!(n.logged("derived.windows_write_failed").len(), 1);
}

#[cfg(unix)]
#[test]
fn a_crash_loses_at_most_one_interval_of_the_total() {
    let mut n = Node::prepare("derived-crash", restart_project(), false);
    n.add_yaml("derived:\n  persist_interval_s: 1\n");
    n.start();
    until("a written total above 2", 40, || saved_total(&n, "total").is_some_and(|t| t >= 2.0));
    let in_memory_before_kill = total_of(&n, "Total");
    n.stop(); // SIGKILL: no clean shutdown, no last write
    let saved = saved_total(&n, "total").expect("the interval wrote it");
    assert!(saved >= 2.0 && saved <= in_memory_before_kill + 1.5, "{saved} vs {in_memory_before_kill}");
    // at 1 per second and one write a second, what the file lacks is about a second of counting: the bound is stated
    // in the docs as one interval; allow the write interval plus the margin of a loaded machine
    assert!(in_memory_before_kill - saved <= 3.0, "lost {} s of counting", in_memory_before_kill - saved);
    n.start();
    until("the tag after the crash", 40, || total_of(&n, "Total").is_finite());
    let after = total_of(&n, "Total");
    assert!(after >= saved - 1e-6 && after < saved + 6.0, "saved {saved}, now {after}");
    n.stop();
}

#[cfg(unix)]
#[test]
fn a_corrupt_state_file_does_not_stop_the_engine() {
    let mut n = Node::prepare("derived-corrupt", restart_project(), false);
    std::fs::write(state_file(&n), b"{\"format\": 1, \"totals\": {\"total\": {\"total\": 500, \"fp").unwrap();
    n.start();
    until("the total", 40, || total_of(&n, "Total").is_finite());
    assert!(total_of(&n, "Total") < 100.0, "the total starts at 0, not at 500: {}", total_of(&n, "Total"));
    let (_, st) = n.http("GET", "/api/v1/derived/_state", "vera", None);
    let problem = st["persistence"]["problem"].as_str().unwrap_or_default().to_string();
    assert!(problem.contains("cannot be used") && problem.contains(".corrupt"), "{st}");
    assert!(n.dir.join("derived-state.json.corrupt").exists(), "kept for a look");
    n.terminate();
    assert!(saved_total(&n, "total").is_some(), "and the next write is a good file");
}

// ------------------------------------------------------------------------------- the reset of a total (D-601)

#[cfg(unix)]
#[test]
fn a_reset_total_is_audited_written_at_once_and_continued_by_the_next_start() {
    let mut n = Node::prepare("derived-reset", restart_project(), false);
    // an hour between writes: the file can only have the reset because the reset wrote it
    n.add_yaml("derived:\n  persist_interval_s: 3600\n");
    n.start();
    until("a total above 3", 40, || total_of(&n, "Total") >= 3.0 && total_of(&n, "Volatile") >= 3.0);
    let reset = "/api/v1/derived/total/reset-total";

    // who may, and what is refused
    assert_eq!(n.http("POST", reset, "vera", None).0, 403, "a viewer cannot");
    assert_eq!(n.http("POST", reset, "olga", None).0, 403, "an operator cannot");
    assert_eq!(n.http("POST", "/api/v1/derived/nope/reset-total", "ada", None).0, 404);
    let (code, body) = n.http("POST", "/api/v1/derived/avg/reset-total", "ada", None);
    assert_eq!(code, 409, "a window has no total: {body}");
    let (code, body) = n.http("POST", reset, "ada", Some(&json!({"value": "lots"})));
    assert_eq!(code, 422, "{body}");
    assert!(total_of(&n, "Total") < 100.0, "nothing was changed by the refusals");
    assert!(n.audit_lines().iter().all(|l| l["action"] != "derived.reset_total"), "and nothing recorded");

    // a reset to a value (a meter was swapped), with no If-Match: it is not an edit of the project
    let before = total_of(&n, "Total");
    let (code, r) = n.http("POST", reset, "ada", Some(&json!({"value": 1000.0})));
    assert_eq!(code, 200, "{r}");
    assert_eq!(
        (r["id"].clone(), r["value"].clone(), r["persists"].clone(), r["saved"].clone()),
        (json!("total"), json!(1000.0), json!(true), json!(true))
    );
    assert!(r["previous"].as_f64().unwrap() >= 3.0 && r["previous"].as_f64().unwrap() <= before + 3.0, "{r}");
    // the state file has it before the answer came (the interval is an hour)
    assert_eq!(saved_total(&n, "total"), Some(1000.0), "written at once");
    // the tag shows it now and counts on from there at 1 a second
    until("the tag at the reset total", 40, || {
        let t = total_of(&n, "Total");
        (1000.0..1006.0).contains(&t)
    });
    until("counting on from the reset total", 40, || {
        let t = total_of(&n, "Total");
        t > 1001.0 && t < 1015.0
    });
    // the audit log: who, what, the previous total and the new one
    let rec = n.audit_lines().into_iter().find(|l| l["action"] == "derived.reset_total").expect("recorded");
    assert_eq!((rec["target"].clone(), rec["who"].clone()), (json!("total"), json!("ada")), "{rec}");
    assert!(rec.to_string().contains("1000"), "{rec}");
    assert!(n.audit_verify(), "the chain of the audit log is intact");

    // a total that does not persist is reset in memory and never written
    let (code, r) = n.http("POST", "/api/v1/derived/volatile/reset-total", "ada", Some(&json!({"value": 77})));
    assert_eq!((code, r["saved"].clone(), r["persists"].clone()), (200, json!(false), json!(false)), "{r}");
    assert_eq!(saved_total(&n, "volatile"), None);
    until("the volatile tag at 77", 40, || (77.0..83.0).contains(&total_of(&n, "Volatile")));

    // a crash right after: the reset total is what the next start continues from, not the total before the reset
    n.stop(); // SIGKILL: no clean shutdown
    assert_eq!(saved_total(&n, "total"), Some(1000.0), "the file is the reset total");
    n.start();
    until("the tag after the crash", 40, || total_of(&n, "Total").is_finite());
    let after = total_of(&n, "Total");
    assert!((1000.0..1015.0).contains(&after), "continues from the reset total, got {after}");
    let (_, st) = n.http("GET", "/api/v1/derived/_state", "vera", None);
    assert_eq!(st["persistence"]["restored"], json!(1), "{st}");
    until("the volatile tag", 40, || total_of(&n, "Volatile").is_finite());
    assert!(total_of(&n, "Volatile") < 50.0, "a total that does not persist starts again, not at 77");

    // no body: back to zero, written at once
    let (code, r) = n.http("POST", reset, "ada", None);
    assert_eq!((code, r["value"].clone()), (200, json!(0.0)), "{r}");
    assert!(r["previous"].as_f64().unwrap() >= 1000.0, "{r}");
    assert_eq!(saved_total(&n, "total"), Some(0.0));
    until("the tag at zero", 40, || total_of(&n, "Total") < 6.0);
    n.stop();
}
