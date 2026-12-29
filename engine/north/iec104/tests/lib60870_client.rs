//! The IEC 104 server against a **lib60870-C** 2.4.1 master, a CS 104 client written by someone else (ADR-0017, D-348).
//!
//! lib60870 is GPL-3.0. It is used here only as an independent test peer: `tests/lib60870_client/build.sh` clones and builds
//! it in CI into a throwaway executable (`client.c` is ours, it only calls lib60870's API), and this test starts that
//! executable as a **separate process** and talks to it over TCP. Nothing of lib60870 is linked into opentag, copied into
//! the repository or shipped (owner decision, `docs/adr/0017-iec104-native-rust-subset.md`).
//!
//! The master starts data transfer, interrogates (station and counters), reads one object, sends **ten commands** (single,
//! select, double, regulating step, three set points, bitstring, clock synchronisation, reset process) and stays for a
//! few seconds while this test changes tag values. Asserted from the master's own decoding: the data of the
//! interrogations with their causes, qualities and values; a negative confirmation (cause 7, P/N) for every command; the
//! spontaneous values with CP56Time2a and quality bits; the server's counters (ten commands refused) and the tag store
//! (not touched by any command).
//!
//! `OPENTAG_IEC104_CLIENT` names the executable. Without it the test prints that it is skipped and passes, unless
//! `OPENTAG_REQUIRE_IEC104_PEER` is set: `.github/workflows/iec104-peer.yml` builds the client and sets both, so a missing
//! client fails there instead of skipping.

mod rig;

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use opentag_core::config::iec104_server::{Iec104RedundancyGroup, Iec104ServerTls};
use opentag_core::time::Span;
use opentag_core::value::{Quality, Value};
use opentag_north::server::ServerReport;
use opentag_testkit::pki::Authority;
use rig::*;

/// 2026-06-15 12:30:01.500 UTC, which is `rig::t0()`.
const T0_MS: u64 = 1_781_526_601_500;

struct Master {
    child: Child,
    lines: Receiver<String>,
    seen: Vec<String>,
}

impl Drop for Master {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn required() -> bool {
    std::env::var_os("OPENTAG_REQUIRE_IEC104_PEER").is_some()
}

fn start(port: u16, wait_ms: u32, tls: &[&str]) -> Option<Master> {
    let Some(exe) = std::env::var_os("OPENTAG_IEC104_CLIENT").filter(|p| std::path::Path::new(p).is_file()) else {
        assert!(!required(), "OPENTAG_REQUIRE_IEC104_PEER is set but OPENTAG_IEC104_CLIENT names no executable");
        eprintln!(
            "skipped: no lib60870 client (tests/lib60870_client/build.sh <dir>, then OPENTAG_IEC104_CLIENT=<dir>/iec104-client)"
        );
        return None;
    };
    // CP56Time2a of lib60870 is local time: the expected values are UTC
    let mut child = Command::new(exe)
        .args(["127.0.0.1", &port.to_string(), "1", &wait_ms.to_string()])
        .args(tls)
        .env("TZ", "UTC")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start the client");
    let stdout = child.stdout.take().unwrap();
    let (tx, lines) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    Some(Master { child, lines, seen: Vec::new() })
}

impl Master {
    /// Wait for a line that is exactly `want`; everything before it is kept in `seen`.
    async fn wait_for(&mut self, want: &str) {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            while let Ok(l) = self.lines.try_recv() {
                let hit = l == want;
                self.seen.push(l);
                if hit {
                    return;
                }
            }
            assert!(Instant::now() < until, "the client never said {want:?}; it said:\n{}", self.seen.join("\n"));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Wait for a line that starts with `prefix` and contains `contains`.
    async fn wait_for_line(&mut self, prefix: &str, contains: &str) -> String {
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            while let Ok(l) = self.lines.try_recv() {
                self.seen.push(l);
            }
            if let Some(l) = self.seen.iter().find(|l| l.starts_with(prefix) && l.contains(contains)) {
                return l.clone();
            }
            assert!(
                Instant::now() < until,
                "no `{prefix}` line with `{contains}`; the client said:\n{}",
                self.seen.join("\n")
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The `OBJ` lines that follow the first `ASDU` line with this header.
    fn objects(&self, header: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut inside = false;
        for l in &self.seen {
            if l.starts_with("ASDU ") {
                inside = l.starts_with(header);
            } else if inside && l.starts_with("OBJ ") {
                out.push(l.clone());
            }
        }
        out
    }

    fn has(&self, line: &str) -> bool {
        self.seen.iter().any(|l| l == line)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_foreign_master_interrogates_reads_is_refused_when_it_commands_and_gets_spontaneous_data() {
    let r = rig(|_| {}).await;
    let Some(mut m) = start(r.port, 6000, &[]) else { return };

    m.wait_for("COMMANDS_DONE").await;
    // everything the master did until now, as it decoded the server's answers
    assert!(m.has("STARTDT_CON"));
    // general interrogation: confirmed, the data with cause 20 by address, terminated
    let station: Vec<&String> = m.seen.iter().filter(|l| l.starts_with("ASDU type=100")).collect();
    assert!(station.iter().any(|l| l.contains("cot=7 ") && l.contains("neg=0")), "{station:?}");
    assert!(station.iter().any(|l| l.contains("cot=10 ")), "{station:?}");
    assert_eq!(m.objects("ASDU type=13 cot=20 ca=1 ")[0], "OBJ ioa=1001 value=12.500 q=0x00");
    assert_eq!(m.objects("ASDU type=11 cot=20 ca=1 ")[0], "OBJ ioa=1002 value=-40 q=0x00");
    assert_eq!(m.objects("ASDU type=1 cot=20 ca=1 ")[0], "OBJ ioa=2001 value=1 q=0x00");
    assert_eq!(m.objects("ASDU type=3 cot=20 ca=1 ")[0], "OBJ ioa=2002 value=1 q=0x00", "off is state 1");
    assert!(m.has("GI_DONE"));
    // counter interrogation (FRZ 0)
    assert_eq!(m.objects("ASDU type=15 cot=37 ca=1 ")[0], "OBJ ioa=3001 value=123456 q=0x00");
    assert!(m.has("CI_DONE"));
    // read command
    assert_eq!(m.objects("ASDU type=1 cot=5 ca=1 ")[0], "OBJ ioa=2001 value=1 q=0x00");
    // ten commands, ten negative confirmations: cause 7 with P/N, the same type id
    let commands: Vec<&String> = m.seen.iter().filter(|l| l.starts_with("CMD ")).collect();
    assert_eq!(commands.len(), 10, "{commands:?}");
    for l in &commands {
        assert!(l.contains("sent=1 answered=1 cot=7 neg=1"), "{l}");
    }
    for name in [
        "C_SC_NA_1 ",
        "C_SC_NA_1_select ",
        "C_DC_NA_1 ",
        "C_RC_NA_1 ",
        "C_SE_NA_1 ",
        "C_SE_NB_1 ",
        "C_SE_NC_1 ",
        "C_BO_NA_1 ",
        "C_CS_NA_1 ",
        "C_RP_NA_1 ",
    ] {
        assert!(commands.iter().any(|l| l.starts_with(&format!("CMD {name}"))), "{name} was not sent: {commands:?}");
    }
    let c = &r.status.counters;
    assert_eq!(c.commands_refused.load(Relaxed), 10);
    assert_eq!(c.interrogations.load(Relaxed), 1);
    assert_eq!(c.counter_interrogations.load(Relaxed), 1);
    assert_eq!(c.reads.load(Relaxed), 1);

    // spontaneous data while the master is connected: the new value with its source time, then quality changes
    let t1 = t0() + Span::from_mins(5);
    r.set_at("Level", Value::Float(20.25), t1);
    let l = m.wait_for_line("OBJ ioa=1001 value=20.250", "").await;
    assert_eq!(l, format!("OBJ ioa=1001 value=20.250 q=0x00 time_ms={} time_iv=0 time_su=0", T0_MS + 300_000));
    assert!(m.seen.iter().any(|l| l.starts_with("ASDU type=36 cot=3 ca=1 ")), "M_ME_TF_1 with cause 3");
    r.set_at("Run", Value::Bool(false), t1);
    let l = m.wait_for_line("OBJ ioa=2001 value=0", "time_ms").await;
    assert!(l.ends_with(&format!("q=0x00 time_ms={} time_iv=0 time_su=0", T0_MS + 300_000)), "{l}");
    assert!(m.seen.iter().any(|l| l.starts_with("ASDU type=30 cot=3 ca=1 ")), "M_SP_TB_1");
    r.set_quality("Level", Quality::BadComm);
    m.wait_for_line("OBJ ioa=1001 value=20.250 q=0xc0", "time_ms").await;
    r.set_quality("Level", Quality::Stale);
    m.wait_for_line("OBJ ioa=1001 value=20.250 q=0x40", "time_ms").await;
    r.set_at("Pos", Value::Bool(true), t1);
    m.wait_for_line("OBJ ioa=2002 value=2 q=0x00", "time_ms").await;

    m.wait_for("DONE").await;
    assert!(m.has("STOPDT_CON"), "the server confirmed STOPDT");
    // no command changed anything: the values the test did not set itself are as they were
    let snap = r.store.snapshot("SITE/PLC");
    assert_eq!(snap.get("Count").unwrap().value, Some(Value::Int(123_456)));
    assert_eq!(snap.get("Temp").unwrap().value, Some(Value::Int(-40)));
    assert_eq!(c.commands_refused.load(Relaxed), 10, "and no more commands came");
    let status = m.child.wait().expect("the client ends");
    assert!(status.success(), "{status:?}");
    // what the master decoded, for the log (`cargo test -- --nocapture`)
    while let Ok(l) = m.lines.try_recv() {
        m.seen.push(l);
    }
    eprintln!("lib60870-C master saw:\n{}", m.seen.join("\n"));
    r.stop().await;
}

/// The two connections of the master are one redundancy group: the second takes the data over, the first stays open and gets
/// nothing any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_foreign_master_switches_to_its_second_connection_over_tls_1_2_and_1_3() {
    let ca = Authority::new();
    let (server, client) = (ca.sign("server"), ca.sign("client"));
    for version in ["12", "13"] {
        let r = rig(|c| {
            c.redundancy_groups =
                vec![Iec104RedundancyGroup { name: "Centre".into(), clients: vec!["127.0.0.1".into()] }];
            c.tls = Iec104ServerTls {
                enabled: true,
                ca_file: Some(ca.ca_file.clone()),
                certificate: Some(server.certificate.clone()),
                private_key: Some(server.private_key.clone()),
            };
        })
        .await;
        let tls = ["tls", &ca.ca_file, &client.certificate, &client.private_key, version];
        let Some(mut m) = start(r.port, 0, &tls) else { return };
        m.wait_for("COMMANDS_DONE").await;
        assert_eq!(m.objects("ASDU type=13 cot=20 ca=1 ")[0], "OBJ ioa=1001 value=12.500 q=0x00", "TLS {version}");
        m.wait_for("SECOND_DONE first_closed=0").await;
        assert!(m.has("SECOND ASDU type=13 cot=20"), "the interrogation over the second connection: {:?}", m.seen);
        r.set("Level", Value::Float(20.25));
        m.wait_for_line("SECOND ASDU type=36 cot=3", "").await;
        assert!(!m.seen.iter().any(|l| l.contains("value=20.250")), "the first connection gets nothing any more");
        let group = r.status.snapshot()["redundancy_groups"][0].clone();
        assert_eq!((&group["name"], &group["switchovers"]), (&"Centre".into(), &1.into()));
        m.wait_for("DONE").await;
        r.stop().await;
    }
}
