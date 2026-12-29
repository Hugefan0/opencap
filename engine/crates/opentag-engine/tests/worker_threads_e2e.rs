//! The threads of the runtime (D-782): a real `opentag-engine run`, and what its gauge `engine_worker_threads` says.

use serde_json::json;

mod common;
use common::Node;

fn node(name: &str) -> Node {
    let project = json!({"version": 2, "revision": 1, "name": "threads", "channels": []});
    Node::prepare(name, project, false)
}

fn threads(node: &Node) -> String {
    let metrics = node.metrics();
    let line = metrics.lines().find(|l| l.starts_with("engine_worker_threads ")).expect("the gauge");
    line.split_whitespace().nth(1).expect("a value").to_string()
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
