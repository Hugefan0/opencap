//! Real message brokers for the Kafka and NATS sink tests. Either
//!
//! - an external broker named by the environment (CI starts one with docker and gives the commands that stop and start it):
//!   `OPENCAP_TEST_NATS_URL` with `OPENCAP_TEST_NATS_STOP` and `_START`; `OPENCAP_TEST_KAFKA_BROKER` (`host:port`) with
//!   `OPENCAP_TEST_KAFKA_STOP` and `_START`, or
//! - a throwaway broker made from the machine's own programs, on free loopback ports with its own data directory:
//!   `nats-server` (on `PATH`, or `OPENCAP_TEST_NATS_SERVER`), and Apache Kafka in KRaft mode from the distribution in
//!   `OPENCAP_TEST_KAFKA_HOME` (it needs a JVM; `java` on `PATH`).
//!
//! With neither, `find` says why on stderr and returns `None`: the test **skips**. `OPENCAP_TEST_REQUIRE_BROKERS=1` (the CI
//! job sets it) turns a missing broker into a failure, so CI cannot skip these silently.
#![allow(dead_code)] // each test file uses part of it

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// A test that needs `what` and cannot have it: skip with the reason, or fail when the run requires brokers.
pub fn skipped<T>(what: &str, how: &str) -> Option<T> {
    let required = std::env::var("OPENCAP_TEST_REQUIRE_BROKERS").is_ok_and(|v| !v.is_empty() && v != "0");
    assert!(!required, "OPENCAP_TEST_REQUIRE_BROKERS is set but there is no {what}: {how}");
    eprintln!("SKIPPED: no {what} on this machine ({how}). This test did not run.");
    None
}

fn shell(line: &str) {
    let out = Command::new("sh").arg("-c").arg(line).output().unwrap();
    assert!(
        out.status.success(),
        "{line}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn on_path(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?.to_str()?.split(':').map(|d| Path::new(d).join(program)).find(|p| p.is_file())
}

fn until(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < Duration::from_secs(secs), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn listening(port: u16) -> bool {
    TcpStream::connect_timeout(&format!("127.0.0.1:{port}").parse().unwrap(), Duration::from_millis(300)).is_ok()
}

fn signal(child: &Child, sig: &str) {
    let _ = Command::new("kill").args([&format!("-{sig}"), &child.id().to_string()]).status();
}

enum Control {
    External { stop: String, start: String },
    Local { dir: PathBuf, child: Option<Child> },
}

// ---------------------------------------------------------------------------------------------------------- NATS

pub struct Nats {
    /// `nats://host:port`
    pub url: String,
    pub port: u16,
    bin: PathBuf,
    control: Control,
    /// extra command-line arguments of a local server (TLS, a token)
    args: Vec<String>,
}

impl Nats {
    /// The external server of the environment, or a new local one with JetStream.
    pub fn find(name: &str) -> Option<Nats> {
        Nats::find_with(name, &[])
    }

    /// As [`Nats::find`], with more arguments for a local server (an external one cannot be given any).
    pub fn find_with(name: &str, args: &[&str]) -> Option<Nats> {
        if let Some(url) = var("OPENCAP_TEST_NATS_URL") {
            if !args.is_empty() {
                return skipped(
                    "local nats-server",
                    "this test needs a server it can configure; OPENCAP_TEST_NATS_URL is an external one",
                );
            }
            let port =
                url.rsplit(':').next().and_then(|p| p.parse().ok()).expect("OPENCAP_TEST_NATS_URL: nats://host:port");
            let (Some(stop), Some(start)) = (var("OPENCAP_TEST_NATS_STOP"), var("OPENCAP_TEST_NATS_START")) else {
                panic!("OPENCAP_TEST_NATS_URL needs OPENCAP_TEST_NATS_STOP and OPENCAP_TEST_NATS_START");
            };
            let n =
                Nats { url, port, bin: PathBuf::new(), control: Control::External { stop, start }, args: Vec::new() };
            until("the NATS server", 60, || listening(n.port));
            return Some(n);
        }
        let Some(bin) = var("OPENCAP_TEST_NATS_SERVER").map(PathBuf::from).or_else(|| on_path("nats-server")) else {
            return skipped(
                "nats-server",
                "put nats-server on PATH or set OPENCAP_TEST_NATS_SERVER, or OPENCAP_TEST_NATS_URL with _STOP and _START",
            );
        };
        let dir = std::env::temp_dir().join(format!("opencap-nats-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let port = free_port();
        let mut n = Nats {
            url: format!("nats://127.0.0.1:{port}"),
            port,
            bin,
            control: Control::Local { dir, child: None },
            args: args.iter().map(|a| a.to_string()).collect(),
        };
        n.start();
        Some(n)
    }

    pub fn dir(&self) -> Option<&Path> {
        match &self.control {
            Control::Local { dir, .. } => Some(dir),
            Control::External { .. } => None,
        }
    }

    pub fn start(&mut self) {
        match &mut self.control {
            Control::External { start, .. } => shell(start),
            Control::Local { dir, child } => {
                *child = Some(
                    Command::new(&self.bin)
                        .args(["-js", "-a", "127.0.0.1", "-p", &self.port.to_string(), "-sd"])
                        .arg(dir.join("store"))
                        .args(&self.args)
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .expect("start nats-server"),
                );
            }
        }
        let port = self.port;
        until("the NATS server to listen", 60, || listening(port));
        // JetStream takes a moment longer than the listener
        std::thread::sleep(Duration::from_millis(500));
    }

    /// Kill it (a crash: the files are what the server wrote so far).
    pub fn stop(&mut self) {
        match &mut self.control {
            Control::External { stop, .. } => shell(stop),
            Control::Local { child, .. } => {
                if let Some(mut c) = child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }
        let port = self.port;
        until("the NATS server to stop", 60, || !listening(port));
    }
}

impl Drop for Nats {
    fn drop(&mut self) {
        if let Control::Local { dir, child } = &mut self.control {
            if let Some(mut c) = child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

// --------------------------------------------------------------------------------------------------------- Kafka

pub struct Kafka {
    /// `host:port`
    pub broker: String,
    pub port: u16,
    home: PathBuf,
    control: Control,
    /// `listener.security.protocol.map`-style extra lines of a local broker's `server.properties`
    extra: String,
}

impl Kafka {
    /// The external broker of the environment, or a new local one (one node, KRaft, no topic auto-creation).
    pub fn find(name: &str) -> Option<Kafka> {
        Kafka::find_with(name, "")
    }

    /// As [`Kafka::find`], with `extra` lines for a local broker's `server.properties` (an external one cannot be given any).
    pub fn find_with(name: &str, extra: &str) -> Option<Kafka> {
        if let Some(broker) = var("OPENCAP_TEST_KAFKA_BROKER") {
            if !extra.is_empty() {
                return skipped(
                    "local Kafka",
                    "this test needs a broker it can configure; OPENCAP_TEST_KAFKA_BROKER is an external one",
                );
            }
            let port =
                broker.rsplit(':').next().and_then(|p| p.parse().ok()).expect("OPENCAP_TEST_KAFKA_BROKER: host:port");
            let (Some(stop), Some(start)) = (var("OPENCAP_TEST_KAFKA_STOP"), var("OPENCAP_TEST_KAFKA_START")) else {
                panic!("OPENCAP_TEST_KAFKA_BROKER needs OPENCAP_TEST_KAFKA_STOP and OPENCAP_TEST_KAFKA_START");
            };
            let home = var("OPENCAP_TEST_KAFKA_HOME").map(PathBuf::from).unwrap_or_default();
            let k = Kafka { broker, port, home, control: Control::External { stop, start }, extra: String::new() };
            until("the Kafka broker", 120, || listening(k.port));
            return Some(k);
        }
        let Some(home) =
            var("OPENCAP_TEST_KAFKA_HOME").map(PathBuf::from).filter(|h| h.join("bin/kafka-server-start.sh").exists())
        else {
            return skipped(
                "Apache Kafka",
                "unpack a Kafka distribution and set OPENCAP_TEST_KAFKA_HOME (it needs a JVM), or set OPENCAP_TEST_KAFKA_BROKER with _STOP and _START",
            );
        };
        if on_path("java").is_none() {
            return skipped("JVM (java)", "Kafka runs on Java 17 or newer");
        }
        let dir = std::env::temp_dir().join(format!("opencap-kafka-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (port, controller) = (free_port(), free_port());
        let properties = format!(
            "process.roles=broker,controller\nnode.id=1\ncontroller.quorum.voters=1@127.0.0.1:{controller}\n\
             listeners=PLAINTEXT://127.0.0.1:{port},CONTROLLER://127.0.0.1:{controller}\n\
             advertised.listeners=PLAINTEXT://127.0.0.1:{port}\ncontroller.listener.names=CONTROLLER\n\
             listener.security.protocol.map=CONTROLLER:PLAINTEXT,PLAINTEXT:PLAINTEXT\ninter.broker.listener.name=PLAINTEXT\n\
             log.dirs={data}\nnum.partitions=1\noffsets.topic.replication.factor=1\ntransaction.state.log.replication.factor=1\n\
             transaction.state.log.min.isr=1\ngroup.initial.rebalance.delay.ms=0\nauto.create.topics.enable=false\n\
             log.flush.interval.messages=1\n{extra}\n",
            data = dir.join("data").display()
        );
        std::fs::write(dir.join("server.properties"), &properties).unwrap();
        let storage = Command::new(home.join("bin/kafka-storage.sh"))
            .args(["format", "--ignore-formatted", "-t", "MkU3OEVBNTcwNTJENDM2Qg", "-c"])
            .arg(dir.join("server.properties"))
            .env("LOG_DIR", dir.join("logs"))
            .output()
            .expect("kafka-storage.sh");
        assert!(storage.status.success(), "kafka-storage.sh format: {}", String::from_utf8_lossy(&storage.stderr));
        let mut k = Kafka {
            broker: format!("127.0.0.1:{port}"),
            port,
            home,
            control: Control::Local { dir, child: None },
            extra: extra.to_string(),
        };
        k.start();
        Some(k)
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn dir(&self) -> Option<&Path> {
        match &self.control {
            Control::Local { dir, .. } => Some(dir),
            Control::External { .. } => None,
        }
    }

    pub fn start(&mut self) {
        match &mut self.control {
            Control::External { start, .. } => shell(start),
            Control::Local { dir, child } => {
                *child = Some(
                    Command::new(self.home.join("bin/kafka-server-start.sh"))
                        .arg(dir.join("server.properties"))
                        .env("KAFKA_HEAP_OPTS", "-Xms256m -Xmx512m")
                        .env("LOG_DIR", dir.join("logs"))
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .expect("start kafka"),
                );
            }
        }
        let port = self.port;
        until("the Kafka broker to listen", 120, || listening(port));
    }

    /// Stop it with SIGTERM (a controlled shutdown) and wait for it to be gone.
    pub fn stop(&mut self) {
        match &mut self.control {
            Control::External { stop, .. } => shell(stop),
            Control::Local { child, .. } => {
                if let Some(mut c) = child.take() {
                    signal(&c, "TERM");
                    let t = Instant::now();
                    while c.try_wait().ok().flatten().is_none() {
                        if t.elapsed() > Duration::from_secs(60) {
                            let _ = c.kill();
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    let _ = c.wait();
                }
            }
        }
        let port = self.port;
        until("the Kafka broker to stop", 120, || !listening(port));
    }

    /// Run one of the distribution's command-line tools against the broker, e.g. `kafka-configs.sh`.
    pub fn tool(&self, script: &str, args: &[&str]) -> String {
        let out = Command::new(self.home.join("bin").join(script))
            .args(args)
            .args(["--bootstrap-server", &self.broker])
            .env("KAFKA_HEAP_OPTS", "-Xms64m -Xmx128m")
            .output()
            .unwrap_or_else(|e| panic!("{script}: {e}"));
        assert!(
            out.status.success(),
            "{script} {args:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

impl Drop for Kafka {
    fn drop(&mut self) {
        if let Control::Local { dir, child } = &mut self.control {
            if let Some(mut c) = child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

// ------------------------------------------------------------------------------------------------------------- TLS

/// A certificate authority and a server certificate for `127.0.0.1` and `localhost`, made with the machine's `openssl` in
/// `dir`; `None` (skip) without it.
pub struct Pki {
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl Pki {
    pub fn make(dir: &Path) -> Option<Pki> {
        if on_path("openssl").is_none() {
            return skipped("openssl", "the TLS tests make their own certificate authority with it");
        }
        std::fs::create_dir_all(dir).unwrap();
        let p = |n: &str| dir.join(n);
        let run = |args: &[&str]| {
            let out = Command::new("openssl").args(args).current_dir(dir).output().expect("openssl");
            assert!(out.status.success(), "openssl {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        std::fs::write(
            p("server.ext"),
            "subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n",
        )
        .unwrap();
        run(&[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "ca.key",
            "-out",
            "ca.pem",
            "-days",
            "2",
            "-subj",
            "/CN=opencap-test-ca",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
        ]);
        run(&[
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "server.key",
            "-out",
            "server.csr",
            "-subj",
            "/CN=localhost",
        ]);
        run(&[
            "x509",
            "-req",
            "-in",
            "server.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-out",
            "server.pem",
            "-days",
            "2",
            "-extfile",
            "server.ext",
        ]);
        Some(Pki { ca: p("ca.pem"), cert: p("server.pem"), key: p("server.key") })
    }
}
