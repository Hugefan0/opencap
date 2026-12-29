//! The threads of the runtime (D-782): a real `opentag-engine run`, and what its gauge `engine_worker_threads` says.

use serde_json::json;

mod common;
use common::Node;

fn node(name: &str) -> Node {
    let project = json!({"version": 2, "revision": 1, "name": "threads", "channels": []});
    Node::prepare(name, project, false)
}

fn threads(node: &Node) -> String {
    gauge(node, "engine_worker_threads")
}

fn gauge(node: &Node, name: &str) -> String {
    let metrics = node.metrics();
    let value = metrics.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')).expect("the gauge");
    value.to_string()
}

/// How many threads of the process have this name, and how "nice" they are (`/proc/<pid>/task/<tid>/stat`).
#[cfg(target_os = "linux")]
fn nice_of(pid: u32, name: &str) -> Vec<i64> {
    let mut found = Vec::new();
    for task in std::fs::read_dir(format!("/proc/{pid}/task")).unwrap().flatten() {
        // a thread that has ended in this moment has no file any more
        let Ok(stat) = std::fs::read_to_string(task.path().join("stat")) else { continue };
        let (before, after) = stat.rsplit_once(')').unwrap();
        if before.split_once('(').unwrap().1 == name {
            found.push(after.split_whitespace().nth(16).unwrap().parse().unwrap());
        }
    }
    found
}

/// The first two CPUs this test may use itself, as `taskset -c` takes them. Linux says them as `0-3,6`.
#[cfg(target_os = "linux")]
fn two_cpus() -> Option<String> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let list = status.lines().find_map(|l| l.strip_prefix("Cpus_allowed_list:"))?.trim();
    let mut cpus = list.split(',').flat_map(|part| {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        first.parse::<usize>().unwrap()..=last.parse::<usize>().unwrap()
    });
    Some(format!("{},{}", cpus.next()?, cpus.next()?))
}

#[cfg(target_os = "linux")]
#[test]
fn an_engine_pinned_to_two_cpus_has_two_worker_threads() {
    let Some(cpus) = two_cpus() else {
        eprintln!("skipped: this machine gives the test fewer than two CPUs");
        return;
    };
    let mut node = node("pinned");
    node.start_through(&["taskset", "-c", &cpus]);
    node.start();
    // a CPU quota of less than two CPUs around the test lowers it: the standard library says what is left
    let available = std::thread::available_parallelism().unwrap().get();
    assert_eq!(threads(&node), available.min(2).to_string());
}

#[test]
fn the_setting_says_the_worker_threads_and_a_change_waits_for_a_restart() {
    let mut node = node("threads-set");
    node.add_yaml("runtime: {worker_threads: 3}\n");
    node.set_env("TOKIO_WORKER_THREADS", "5");
    node.start();
    assert_eq!(threads(&node), "3");
    for (runtime, expected) in [("polls", "3"), ("engine", "3"), ("api", "2")] {
        assert_eq!(gauge(&node, &format!("engine_runtime_threads{{runtime=\"{runtime}\"}}")), expected, "{runtime}");
    }
    #[cfg(target_os = "linux")]
    {
        let of = |name: &str| nice_of(node.child.as_ref().unwrap().id(), name);
        let (polls, engine, api) = (of("opentag-polls"), of("opentag-engine"), of("opentag-api"));
        assert!(polls.len() >= 3 && engine.len() >= 3 && api.len() >= 2, "{polls:?} {engine:?} {api:?}");
        let own = polls[0];
        assert!(polls.iter().chain(&engine).all(|nice| *nice == own), "{polls:?} {engine:?}");
        assert!(api.iter().all(|nice| *nice == (own + 5).min(19)), "the API gives way: {api:?}, the others {own}");
    }
    let settings = node.http("GET", "/api/v1/node/settings", "ada", None).1;
    let revision = settings["revision"].as_str().unwrap();
    let body = json!({"runtime.worker_threads": 2});
    let headers = [("If-Match", revision.to_string())];
    let (code, done) =
        node.try_http("PATCH", "/api/v1/node/settings", Some("ada"), &headers, Some(&body)).expect("http");
    assert_eq!((code, &done["restart_needed"]), (200, &json!(["runtime"])), "{done}");
    let pending = node.http("GET", "/api/v1/project/pending", "ada", None).1;
    assert_eq!(pending["restart_needed"], json!(["runtime"]), "{pending}");
    assert_eq!(node.http("POST", "/api/v1/reload", "ada", None).0, 200);
    assert_eq!(threads(&node), "3", "a reload leaves the threads");
    node.stop();
    node.start();
    assert_eq!(threads(&node), "2");
}
