//! The IEC 60870-5-104 server (north) inside a real `opencap-engine run`: a simulator device feeds the tag store, a master
//! (raw frames over TCP) starts data transfer, interrogates, receives spontaneous changes and sends a command that is
//! refused; a reload with another map restarts the server; a node file that binds to the network without `allow_remote`
//! is refused by `check` and by a reload, and the old settings keep serving; a disabled server does not listen.

#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

mod common;
use common::{free_port, Node};

fn project() -> Value {
    json!({"version": 2, "revision": 1, "name": "iec104-server-e2e",
    "channels": [{"name": "Sim", "devices": [{"id": "Sim/S1", "channel": "Sim", "name": "S1", "driver": "simulator",
        "host": "sim", "port": 0, "scan_ms": 100, "min_scan_ms": 100,
        "tags": [{"name": "N", "address": "COUNTER", "dtype": "int32"},
                 {"name": "L", "address": "CONST(12.5)", "dtype": "float32"}]}]}]})
}

/// A node with the server on `port`: `N` as a scaled value at object 1, `L` as a float at `l_ioa`.
fn node(name: &str, port: u16, l_ioa: u32, enabled: bool) -> Node {
    let n = Node::prepare(name, project(), false);
    write_server(&n, port, l_ioa, enabled, "127.0.0.1", false);
    n
}

fn write_server(n: &Node, port: u16, l_ioa: u32, enabled: bool, bind: &str, allow_remote: bool) {
    let yaml = n.dir.join("cfg/node.yaml");
    let text = std::fs::read_to_string(&yaml).unwrap();
    let text: String =
        text.lines().take_while(|l| !l.starts_with("iec104_server:")).map(|l| format!("{l}\n")).collect();
    std::fs::write(
        yaml,
        format!(
            "{text}iec104_server:\n  enabled: {enabled}\n  bind: {bind}\n  port: {port}\n  allow_remote: {allow_remote}\n  time_zone: UTC\n  t1_s: 5\n  t2_s: 1\n  map:\n    - {{tag: Sim.S1.N, ioa: 1, type: M_ME_NB_1}}\n    - {{tag: Sim.S1.L, ioa: {l_ioa}, type: M_ME_NC_1}}\n"
        ),
    )
    .unwrap();
}

fn hex(s: &str) -> Vec<u8> {
    s.split_whitespace().map(|b| u8::from_str_radix(b, 16).unwrap()).collect()
}

/// A master: raw frames. N(S) and N(R) are kept and the frames are acknowledged by an S frame every few.
struct Master {
    s: TcpStream,
    vs: u16,
    vr: u16,
    received: u16,
}

impl Master {
    fn connect(port: u16) -> Master {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(s) => {
                    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    return Master { s, vs: 0, vr: 0, received: 0 };
                }
                Err(e) => {
                    assert!(Instant::now() < until, "no IEC 104 server on {port}: {e}");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    fn started(port: u16) -> Master {
        let mut m = Master::connect(port);
        m.s.write_all(&[0x68, 4, 0x07, 0, 0, 0]).unwrap();
        assert_eq!(m.frame().unwrap(), [0x68, 4, 0x0B, 0, 0, 0]);
        m
    }

    fn frame(&mut self) -> Option<Vec<u8>> {
        let mut head = [0u8; 2];
        self.s.read_exact(&mut head).ok()?;
        assert_eq!(head[0], 0x68);
        let mut body = vec![0u8; head[1] as usize];
        self.s.read_exact(&mut body).ok()?;
        let mut f = head.to_vec();
        f.extend(body);
        Some(f)
    }

    /// The next ASDU, acknowledging the I frames as they come.
    fn asdu(&mut self) -> Option<Vec<u8>> {
        loop {
            let f = self.frame()?;
            if f[2] & 1 == 0 {
                self.received += 1;
                self.vr = self.received;
                if self.received % 4 == 0 {
                    let r = (self.vr << 1).to_le_bytes();
                    self.s.write_all(&[0x68, 4, 1, 0, r[0], r[1]]).unwrap();
                }
                return Some(f[6..].to_vec());
            }
        }
    }

    fn send_asdu(&mut self, asdu: &str) {
        let a = hex(asdu);
        let mut f = vec![0x68, (4 + a.len()) as u8];
        f.extend((self.vs << 1).to_le_bytes());
        f.extend((self.vr << 1).to_le_bytes());
        f.extend(a);
        self.vs += 1;
        self.s.write_all(&f).unwrap();
    }

    /// Interrogate station 1; the objects (type, address, value octets) of the answer.
    fn interrogate(&mut self) -> Vec<(u8, u32, Vec<u8>)> {
        self.send_asdu("64 01 06 00 01 00 00 00 00 14");
        let mut out = Vec::new();
        loop {
            let a = self.asdu().expect("an answer to the interrogation");
            match (a[0], a[2] & 0x3F) {
                (100, 7) => assert_eq!(a[2] & 0x40, 0, "a positive confirmation"),
                (100, 10) => return out,
                // a change the server sent before it handled the request, or while it was queued behind nothing
                (_, 3) => continue,
                (t, 20) => {
                    let len = match t {
                        13 => 5,
                        11 => 3,
                        _ => panic!("type {t}"),
                    };
                    for i in 0..a[1] as usize {
                        let at = 6 + i * (3 + len);
                        out.push((
                            t,
                            u32::from_le_bytes([a[at], a[at + 1], a[at + 2], 0]),
                            a[at + 3..at + 3 + len].to_vec(),
                        ));
                    }
                }
                (t, c) => panic!("unexpected ASDU type {t} cause {c}"),
            }
        }
    }
}

#[test]
fn a_master_interrogates_gets_changes_and_a_command_is_refused() {
    let port = free_port();
    let mut n = node("iec104-srv", port, 2, true);
    n.start();
    let mut m = Master::started(port);

    // the tag store as the master sees it: L is the constant 12.5 (0x41480000), N is a counter at some value
    let objects = m.interrogate();
    let l = objects.iter().find(|o| o.1 == 2).expect("object 2 (L)");
    assert_eq!((l.0, l.2.clone()), (13, vec![0x00, 0x00, 0x48, 0x41, 0x00]), "12.5 as a short float, no quality bits");
    let n0 = objects.iter().find(|o| o.1 == 1).expect("object 1 (N)");
    assert_eq!(n0.0, 11);
    assert_eq!(n0.2[2], 0x00, "the counter has a good value");
    let first = i16::from_le_bytes([n0.2[0], n0.2[1]]);

    // spontaneous changes of the counter: M_ME_TE_1 with cause 3 and a time, the value going up
    let mut seen = Vec::new();
    let until = Instant::now() + Duration::from_secs(20);
    while seen.len() < 3 && Instant::now() < until {
        let a = m.asdu().expect("spontaneous data");
        if a[0] == 35 && a[2] & 0x3F == 3 {
            assert_eq!(&a[6..9], [1, 0, 0], "object 1");
            assert_eq!(a[11], 0x00, "no quality bits");
            // the time tag is a valid CP56Time2a in the same year as this machine's clock
            let year = a[18] & 0x7F;
            assert_eq!(a[14] & 0x80, 0, "IV clear");
            assert_eq!(i32::from(year), chrono::Datelike::year(&chrono::Utc::now()) - 2000, "{a:02X?}");
            seen.push(i16::from_le_bytes([a[9], a[10]]));
        }
    }
    assert!(seen.len() >= 3, "three spontaneous changes within 20 s: {seen:?}");
    assert!(seen.windows(2).all(|w| w[1] > w[0]) && seen[0] > first, "{first} then {seen:?}");

    // a single command is answered with a negative confirmation and goes nowhere
    m.send_asdu("2D 01 06 00 01 00 88 13 00 01");
    let mut answer = None;
    for _ in 0..200 {
        let a = m.asdu().expect("an answer to the command");
        if a[0] == 45 {
            answer = Some(a);
            break;
        }
    }
    assert_eq!(answer.expect("C_SC_NA_1 answered"), hex("2D 01 47 00 01 00 88 13 00 01"));
    // the API still answers and nothing was written: the audit log holds the start-up record of the write switch (off) and
    // no write request, no executed write
    assert_eq!(n.try_http("GET", "/health", None, &[], None).unwrap().0, 200);
    let audit = n.audit_lines();
    assert!(audit.iter().all(|l| l["action"] == "write.node_state" && l["detail"]["enabled"] == false), "{audit:?}");
    n.stop();
}

#[test]
fn a_reload_restarts_the_server_and_a_bad_node_file_changes_nothing() {
    let port = free_port();
    let mut n = node("iec104-reload", port, 2, true);
    n.start();
    let mut m = Master::started(port);
    assert!(m.interrogate().iter().any(|o| o.1 == 2));

    // another map: L moves to object 20; the old connection is closed, a new one sees the new address
    write_server(&n, port, 20, true, "127.0.0.1", false);
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        // the first connection is closed by the restart
        let mut closed = false;
        let mut buf = [0u8; 8];
        m.s.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        match m.s.read(&mut buf) {
            Ok(0) => closed = true,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => closed = true,
        }
        if closed {
            break;
        }
        assert!(Instant::now() < until, "the old connection was not closed by the reload");
    }
    let mut m2 = Master::started(port);
    let objects = m2.interrogate();
    assert!(objects.iter().any(|o| o.1 == 20) && !objects.iter().any(|o| o.1 == 2), "{objects:?}");

    // a node file that binds to the network without allow_remote is refused: the reload fails, the server stays as it was
    write_server(&n, port, 30, true, "0.0.0.0", false);
    let (code, _) = n.http("POST", "/api/v1/reload", "ada", None);
    assert!(code >= 400, "the reload of a bad node file is refused, got {code}");
    let mut m3 = Master::started(port);
    assert!(m3.interrogate().iter().any(|o| o.1 == 20), "still the map that loaded");
    // `check` says why
    let out = Command::new(env!("CARGO_BIN_EXE_opencap-engine"))
        .args(["check", "--config"])
        .arg(n.dir.join("cfg"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("allow_remote"), "{text}");
    n.stop();
}

#[test]
fn a_disabled_server_does_not_listen() {
    let port = free_port();
    let mut n = node("iec104-off", port, 2, false);
    n.start();
    std::thread::sleep(Duration::from_millis(500));
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err(), "nothing listens on {port}");
    // enabling it is a reload away
    write_server(&n, port, 2, true, "127.0.0.1", false);
    assert_eq!(n.http("POST", "/api/v1/reload", "ada", None).0, 200);
    let mut m = Master::started(port);
    assert!(m.interrogate().iter().any(|o| o.1 == 2));
    n.stop();
}
