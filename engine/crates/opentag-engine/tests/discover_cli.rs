//! `opentag-engine discover` as a person or a script runs it (D-755): the real program against simulated devices on this computer.
//! What it prints, its exit code, and, seen from the devices, that nothing but the one question was sent.
//!
//! In every test one of the devices is at 127.0.0.1. So no two tests can have the same port, and none asks the devices of another.

use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, PoisonError};

use opentag_testkit::{EnipOptions, EnipSim, UdpBehaviour};
use serde_json::{json, Value};

const ENGINE: &str = env!("CARGO_BIN_EXE_opentag-engine");

/// All that a search may send: List Identity, without a session and without data. In its sender context are 500 ms and `OpnTag`.
const QUESTION: &[u8; 24] = b"\x63\0\0\0\0\0\0\0\0\0\0\0\xF4\x01OpnTag\0\0\0\0";

/// Starts it. One at a time: until a new process runs its own program it holds a copy of every pipe of this one, and then the
/// output of another test's engine that was closed is still open.
fn start(args: &[&str]) -> Child {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _held = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let mut command = Command::new(ENGINE);
    command.arg("discover").args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    command.spawn().unwrap()
}

/// The exit code, and what was printed to the output and to the errors.
fn said(output: Output) -> (Option<i32>, String, String) {
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap().replace("\r\n", "\n");
    (output.status.code(), text(output.stdout), text(output.stderr))
}

/// Runs it while the devices of the test go on answering.
async fn discover(args: &[&str]) -> (Option<i32>, String, String) {
    let running = start(args);
    said(tokio::task::spawn_blocking(move || running.wait_with_output().unwrap()).await.unwrap())
}

/// Nothing came to the device but the question, `times` times.
fn assert_asked(device: &EnipSim, times: usize) {
    let datagrams = device.datagrams();
    assert_eq!(datagrams.len(), times, "{}: {datagrams:?}", device.addr());
    assert!(datagrams.iter().all(|d| d.bytes == QUESTION), "{}: {datagrams:02x?}", device.addr());
    assert_eq!(device.counters().connections, 0, "{}: a search opens no connection", device.addr());
}

#[cfg(not(target_os = "macos"))] // where 127.0.0.1 is the only loopback address
#[tokio::test(flavor = "multi_thread")]
async fn it_lists_who_answers_in_a_range_and_sends_nothing_but_the_question() {
    let at = |last| std::net::Ipv4Addr::new(127, 0, 0, last);
    let devices = [
        (at(1), EnipOptions::compact_logix()),
        (at(3), EnipOptions::control_logix_module()),
        (at(4), EnipOptions::default()),
        (at(6), EnipOptions::default()),
    ];
    let [plc, module, drive, silent] = EnipSim::start_together(devices).await.unwrap();
    module.set_udp_behaviour(UdpBehaviour::SilentOnce);
    drive.set_udp_behaviour(UdpBehaviour::Twice);
    silent.set_udp_behaviour(UdpBehaviour::Silent);

    // nobody listens at .2 and .5
    let range = format!("127.0.0.0/29:{}", plc.port());
    let (code, out, err) = discover(&["--driver", "ab_logix", "--range", &range, "--timeout-ms", "2000"]).await;
    let mut lines: Vec<&str> = out.lines().collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            "127.0.0.1        ab_logix  1769-L33ER/A LOGIX5333    32.11   serial 60C0FFEE",
            "127.0.0.3        ab_logix  1756-EN2T/D               11.2    serial 00BEEF01  (check slot)",
            "127.0.0.4        enip      PowerFlex 525             3.11    serial 00C0FFEE",
        ],
        "{err}"
    );
    let port = plc.port();
    assert_eq!(
        err,
        format!(
            "asking 6 addresses, 127.0.0.1 to 127.0.0.6, over UDP {port}; this takes up to 8 s\n\
             6 addresses asked, 3 devices found\n"
        )
    );
    assert_eq!(code, Some(0));

    for (device, times) in [(&plc, 1), (&module, 2), (&drive, 1), (&silent, 2)] {
        assert_asked(device, times);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn with_json_it_prints_one_document_with_everything_about_a_device() {
    let plc = EnipSim::start(EnipOptions::compact_logix()).await.unwrap();
    let range = format!("127.0.0.1:{}", plc.port());
    // both drivers ask the same question
    let (code, out, err) = discover(&["--driver", "enip", "--range", &range, "--json"]).await;
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({
            "state": "done", "driver": "enip", "range": range, "addresses": 1, "asked": 1, "limit_reached": false,
            "devices": [{
                "host": "127.0.0.1", "port": plc.port(), "driver": "ab_logix", "compiled_in": true, "params": {}, "hint": null,
                "identity": {
                    "vendor": "Rockwell Automation/Allen-Bradley", "product_name": "1769-L33ER/A LOGIX5333",
                    "product_code": 107, "device_type": 14, "revision": "32.11", "serial": 0x60C0_FFEE
                }
            }]
        })
    );
    assert_eq!((code, err.lines().last()), (Some(0), Some("1 address asked, 1 device found")));
    assert_asked(&plc, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_range_without_a_device_is_no_error() {
    let silent = EnipSim::start(EnipOptions::default()).await.unwrap();
    silent.set_udp_behaviour(UdpBehaviour::Silent);
    let range = format!("127.0.0.1:{}", silent.port());
    let (code, out, err) = discover(&["--driver", "ab_logix", "--range", &range, "--timeout-ms", "500"]).await;
    assert_eq!((code, out.as_str()), (Some(0), ""), "{err}");
    assert_eq!(err.lines().last(), Some("1 address asked, 0 devices found"));
    assert_asked(&silent, 2);
}

/// Runs it when nobody reads its output or its errors any more, as after `| head -1`: `[output, errors]` says which is read. The
/// device answers from the moment when that is so.
async fn discover_unread(device: &EnipSim, args: &[&str], read: [bool; 2]) -> (Option<i32>, String, String) {
    device.set_udp_behaviour(UdpBehaviour::Silent);
    let mut running = start(args);
    if !read[0] {
        drop(running.stdout.take());
    }
    if !read[1] {
        drop(running.stderr.take());
    }
    device.set_udp_behaviour(UdpBehaviour::Normal);
    said(tokio::task::spawn_blocking(move || running.wait_with_output().unwrap()).await.unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_result_that_cannot_be_written_is_a_failure_and_progress_that_cannot_be_is_none() {
    let plc = EnipSim::start(EnipOptions::compact_logix()).await.unwrap();
    let range = format!("127.0.0.1:{}", plc.port());
    let table = ["--driver", "ab_logix", "--range", &range];
    let json = ["--driver", "ab_logix", "--range", &range, "--json"];
    for args in [&table[..], &json] {
        let (code, _, err) = discover_unread(&plc, args, [false, true]).await;
        assert_eq!(code, Some(2), "{args:?}: {err}");
        assert!(err.lines().last().unwrap().starts_with("discover: cannot write the result: "), "{args:?}: {err}");
        assert_eq!(discover_unread(&plc, args, [false, false]).await.0, Some(2), "{args:?}");
        let (code, out, _) = discover_unread(&plc, args, [true, false]).await;
        assert!(code == Some(0) && out.contains("1769-L33ER/A LOGIX5333"), "{args:?}: {code:?} {out}");
    }
}

#[cfg(not(target_os = "macos"))] // where 127.0.0.1 is the only loopback address
#[tokio::test(flavor = "multi_thread")]
async fn a_search_whose_result_nobody_reads_asks_nobody_any_more() {
    let at = |last| std::net::Ipv4Addr::new(127, 0, 0, last);
    let devices = [(at(1), EnipOptions::compact_logix()), (at(6), EnipOptions::default())];
    let [first, last] = EnipSim::start_together(devices).await.unwrap();
    last.set_udp_behaviour(UdpBehaviour::Silent);
    let range = format!("127.0.0.0/29:{}", first.port());
    let (code, _, err) = discover_unread(&first, &["--driver", "ab_logix", "--range", &range], [false, true]).await;
    assert_eq!(code, Some(2), "{err}");
    // the last of its questions was answered, and the other device is asked after it in each round
    assert_asked(&last, first.datagrams().len() - 1);
}

/// None of these ranges leads away from this computer, also if the check that is tested here were gone.
#[test]
fn what_cannot_be_searched_is_refused_with_the_reason_and_exit_code_2() {
    let refused = |args: &[&str]| {
        let (code, out, err) = said(start(args).wait_with_output().unwrap());
        assert_eq!((code, out.as_str()), (Some(2), ""), "{args:?}: {err}");
        err
    };
    for (driver, range, timeout, why) in [
        ("modbus_tcp", "127.0.0.1:1", "500", "modbus_tcp: this driver cannot look for devices"),
        ("plc", "127.0.0.1:1", "500", "unknown driver 'plc'"),
        (
            "ab_logix",
            "127.0.0.1-128.0.0.1",
            "500",
            "127.0.0.1-128.0.0.1 is not a private network: OpenTag looks for devices in private networks only",
        ),
        ("ab_logix", "127.0.0.1:0", "500", "\"127.0.0.1:0\": the port has to be a number from 1 to 65535"),
        ("ab_logix", "127.0.0.1:1", "499", "the timeout has to be 500 to 5000 ms, not 499"),
        ("ab_logix", "127.0.0.1:1", "5001", "the timeout has to be 500 to 5000 ms, not 5001"),
    ] {
        let err = refused(&["--driver", driver, "--range", range, "--timeout-ms", timeout]);
        assert_eq!(err, format!("discover: {why}\n"));
    }
    assert!(refused(&["--driver", "ab_logix"]).contains("--range"), "a range has to be named");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_ends_it_and_no_question_follows() {
    use opentag_testkit::wait::eventually;

    let silent = EnipSim::start(EnipOptions::default()).await.unwrap();
    silent.set_udp_behaviour(UdpBehaviour::Silent);
    let range = format!("127.0.0.1:{}", silent.port());
    // the second question would come after five seconds
    let running = start(&["--driver", "ab_logix", "--range", &range, "--timeout-ms", "5000", "--json"]);
    eventually("the first question", 60, || !silent.datagrams().is_empty()).await;
    assert!(Command::new("kill").args(["-INT", &running.id().to_string()]).status().unwrap().success());
    let output = tokio::task::spawn_blocking(move || running.wait_with_output().unwrap()).await.unwrap();
    let (code, out, err) = said(output);
    assert_eq!(code, Some(130), "{err}");
    assert_eq!(err.lines().last(), Some("cancelled: 1 address asked, 0 devices found"));
    let answer: Value = serde_json::from_str(&out).unwrap();
    assert_eq!((&answer["state"], &answer["devices"]), (&json!("cancelled"), &json!([])));
    assert_asked(&silent, 1);
}
