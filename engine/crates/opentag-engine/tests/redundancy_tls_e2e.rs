//! The copy link of a pair over TLS (D-807): two real `opentag-engine run` processes with certificates of one authority, each made
//! out to the name of its node. Loopback only. What each side accepts of a certificate is tested in `redundancy/link.rs`; here it
//! is what becomes of the pair.

#![cfg(unix)]

use std::io::Write;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use opentag_testkit::pki::{Authority, Signed};
use opentag_testkit::ModbusSlave;
use serde_json::{json, Value};

mod common;
use common::pair::{dual_polling, modbus_project, polls, role, start, status, witness, Member, Proc};
use common::{free_port, until, Node, ENGINE};

struct Pair {
    /// The slave runs on it.
    _rt: tokio::runtime::Runtime,
    slave: ModbusSlave,
    ca: Authority,
    a: Node,
    b: Node,
    /// The redundancy ports of the two.
    ports: [u16; 2],
    _witness: Proc,
    dir: PathBuf,
}

impl Drop for Pair {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Two nodes with a witness and without TLS. Not started.
fn plain(name: &str) -> Pair {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let slave = rt.block_on(ModbusSlave::start()).unwrap();
    let (pa, pb, pw) = (free_port(), free_port(), free_port());
    let dir = std::env::temp_dir().join(format!("opentag-witness-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let host = format!("{{kind: host, host: '127.0.0.1:{pw}'}}");
    let node = |own: &str, unit: u8, listen: u16, peer: u16| {
        let project = modbus_project(slave.addr().port(), unit, own);
        let (heartbeat_ms, takeover_ms) = (300, 1800);
        let primary = unit == 1;
        Member { project, primary, listen, peer, witness: &host, heartbeat_ms, takeover_ms, ..Default::default() }
            .prepare(&format!("{name}-{own}"))
    };
    let (a, b) = (node("a", 1, pa, pb), node("b", 2, pb, pa));
    let _witness = witness(pw, &dir);
    Pair { a, b, ports: [pa, pb], _rt: rt, slave, ca: Authority::new(), _witness, dir }
}

/// The settings for a node that shows `own` and wants to see the name `peer`.
fn tls(ca: &Authority, own: &Signed, peer: &str) -> String {
    format!(
        "  tls:\n    enabled: true\n    ca_file: {}\n    certificate: {}\n    private_key: {}\n    peer_name: {peer}\n",
        ca.ca_file, own.certificate, own.private_key
    )
}

impl Pair {
    /// Give a node its certificate and TLS; it holds from its next start.
    fn with_tls(&self, node: &Node, own: &str, peer: &str) {
        node.add_yaml(&tls(&self.ca, &self.ca.sign_for(own, &[own]), peer));
    }
}

fn project(n: &Node) -> String {
    opentag_core::config::store::text(&n.dir.join("cfg"), "project.json").unwrap()
}

fn add_channel(n: &Node, name: &str) {
    let (code, body) = n.change("POST", "/api/v1/channels", Some(&json!({"name": name, "devices": []})));
    assert_eq!(code, 201, "{body}");
}

fn error(status: &Value) -> &str {
    status["tls_error"].as_str().unwrap_or_default()
}

#[test]
fn a_pair_copies_over_tls_and_a_certificate_that_is_refused_stops_the_copy_and_not_the_failover() {
    let mut p = plain("tls-good");
    p.with_tls(&p.a, "node-a", "node-b");
    p.with_tls(&p.b, "node-b", "node-a");
    start(&mut p.a, &mut p.b);
    until("b to have a's project", 20, || project(&p.a) == project(&p.b));
    for node in [&p.a, &p.b] {
        until("a connection over TLS that both took", 20, || status(node)["tls_ok_at"].is_string());
        let said = status(node);
        assert_eq!((&said["tls"], &said["peer_tls"], &said["tls_error"]), (&json!(true), &json!(true), &Value::Null));
    }
    add_channel(&p.a, "Extra");
    until("b to follow an edit", 20, || project(&p.b).contains("Extra"));

    // the certificate of b is one for another host now, of the same authority. Nobody starts anything again
    let certificate = p.ca.sign_for("node-b", &["node-c"]);
    add_channel(&p.a, "NotForNodeC");
    until("b to say that it is refused", 20, || error(&status(&p.b)).contains("the other node refused"));
    until("a to say why", 20, || error(&status(&p.a)).contains("not valid for name"));
    until("b to say that nothing was copied", 20, || {
        status(&p.b)["project_sync_error"].as_str().is_some_and(|why| why.contains("TLS"))
    });
    let refused = p.a.logged("pair.tls_refused");
    assert!(refused[0]["error"].as_str().unwrap().contains("node-c"), "{refused:?}");
    assert!(!p.b.logged("pair.project_sync_failed").is_empty());
    // the heartbeats go on, and nothing changed hands
    assert_eq!((role(&p.a), role(&p.b)), ("active".into(), "standby".into()));
    assert_eq!((&p.a.health()["pair_ok"], &p.b.health()["pair_ok"]), (&json!(true), &json!(true)));
    assert!(!project(&p.b).contains("NotForNodeC"));

    // it is renewed, at the same place, with the right name
    assert_eq!(p.ca.sign_for("node-b", &["node-b"]).certificate, certificate.certificate);
    until("b to have the project after all", 60, || project(&p.b).contains("NotForNodeC"));
    until("both to be content", 60, || [&p.a, &p.b].iter().all(|n| status(n)["tls_error"].is_null()));
    until("b to have no error of the copy", 20, || status(&p.b)["project_sync_error"].is_null());

    // refused once more, and then the active node dies: b takes over with what it copied last
    p.ca.sign_expired("node-b", &["node-b"]);
    add_channel(&p.a, "Never");
    until("b to be refused again", 20, || error(&status(&p.b)).contains("the other node refused"));
    p.a.stop();
    let took = until("b to take over", 15, || role(&p.b) == "active");
    assert!(took < Duration::from_secs(10), "{took:?}");
    until("b to poll with a's project", 10, || polls(&p.slave, 1).len() > 5);
    assert!(polls(&p.slave, 2).is_empty(), "not with its own");
    assert!(project(&p.b).contains("NotForNodeC") && !project(&p.b).contains("Never"));
}

/// The certificate of b is missing from the start, and somebody holds handshakes open at both nodes.
#[test]
fn a_node_without_its_files_and_stalled_handshakes_do_not_touch_the_failover() {
    let mut p = plain("tls-files");
    p.with_tls(&p.a, "node-a", "node-b");
    p.with_tls(&p.b, "node-b", "node-a");
    let own = p.ca.sign_for("node-b", &["node-b"]);
    std::fs::remove_file(&own.certificate).unwrap();
    let check = |n: &Node| {
        let mut run = Command::new(ENGINE);
        run.args(["check", "--config"]).arg(n.dir.join("cfg"));
        let done = run.env("OPENTAG_PAIR_SECRET", common::pair::SECRET).output().unwrap();
        (done.status.success(), String::from_utf8_lossy(&done.stderr).into_owned())
    };
    assert!(check(&p.a).0, "{}", check(&p.a).1);
    let (is_good, said) = check(&p.b);
    assert!(
        !is_good && said.contains(&format!("pair error: redundancy.tls: certificate {}", own.certificate)),
        "{said}"
    );

    start(&mut p.a, &mut p.b);
    until("b to say what is wrong", 20, || !p.b.logged("pair.tls_files_unusable").is_empty());
    until("b to have tried", 20, || !p.b.logged("pair.link_failed").is_empty());
    assert!(error(&status(&p.b)).contains(&own.certificate), "{}", status(&p.b));
    assert_ne!(project(&p.a), project(&p.b));

    let mut stalled = Vec::new();
    for n in 0..40 {
        let mut stream = TcpStream::connect(("127.0.0.1", p.ports[n % 2])).unwrap();
        stream.write_all(&[22, 3, 1, 1, 0, 1]).unwrap(); // the beginning of a ClientHello
        stalled.push(stream);
    }
    assert_eq!((role(&p.a), role(&p.b)), ("active".into(), "standby".into()));
    p.a.stop();
    let took = until("b to take over", 15, || role(&p.b) == "active");
    assert!(took < Duration::from_secs(10), "{took:?}");
    until("b to poll", 10, || polls(&p.slave, 2).len() > 5);
    drop(stalled);
}

/// The steps of docs/configuration/redundancy.md, "Turn it on in a pair that runs".
#[test]
fn tls_is_turned_on_node_by_node_while_the_pair_goes_on() {
    let mut p = plain("tls-rollout");
    start(&mut p.a, &mut p.b);
    until("b to have a's project", 20, || project(&p.a) == project(&p.b));
    assert_eq!(status(&p.a)["tls"], json!(false));
    until("a to know that b has none either", 10, || status(&p.a)["peer_tls"] == json!(false));

    // the standby first
    p.with_tls(&p.b, "node-b", "node-a");
    let pending = p.b.http("GET", "/api/v1/project/pending", "ada", None).1;
    assert_eq!(pending["restart_needed"], json!(["redundancy"]), "a reload would not turn it on: {pending}");
    p.b.terminate();
    p.b.start();
    until("b to stand by", 20, || role(&p.b) == "standby");
    until("both to say that only one has it", 20, || {
        error(&status(&p.a)).contains("on at the other node and off at this one")
            && error(&status(&p.b)).contains("on at this node and off at the other one")
    });
    assert_eq!((p.a.logged("pair.tls_mismatch")[0]["here"].clone(), role(&p.a)), (json!(false), "active".into()));
    assert_eq!(p.b.logged("pair.tls_mismatch")[0]["here"], json!(true));
    // hand over, then the other one
    until("b to be ready", 20, || p.a.health()["pair_ok"] == json!(true) && status(&p.b)["witness_ok"] == json!(true));
    assert_eq!(p.a.http("POST", "/api/v1/redundancy/switchover", "ada", None).0, 200);
    until("b to be active", 20, || role(&p.b) == "active");
    until("a to stand by", 20, || role(&p.a) == "standby");
    // a change waits, and is not copied without TLS
    add_channel(&p.b, "Waits");
    until("a to say that it is not copied", 20, || {
        status(&p.a)["project_sync_error"].as_str().is_some_and(|e| e.contains("nothing is copied until both have it"))
    });
    assert!(!project(&p.a).contains("Waits"));
    assert_eq!(p.b.logged("pair.project_served").len(), 0);
    p.a.terminate();
    p.with_tls(&p.a, "node-a", "node-b");
    p.a.start();
    until("both to have it", 30, || {
        [&p.a, &p.b].iter().all(|n| status(n)["tls_ok_at"].is_string() && status(n)["tls_error"].is_null())
    });
    until("a to copy what waited", 20, || project(&p.a).contains("Waits"));
    assert_eq!(role(&p.b), "active");

    // somebody polled all the time, but for the moment of the switchover, and never two (the project is a's on both nodes)
    let log = polls(&p.slave, 1);
    let longest = log.windows(2).map(|two| two[1].saturating_duration_since(two[0])).max().unwrap();
    assert!(longest < Duration::from_secs(4), "nobody polled for {longest:?}");
    assert_eq!(dual_polling(&p.slave, 3), None);
}
