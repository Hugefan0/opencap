//! A real PostgreSQL server for the tests that need one (`#[ignore]`: run them with `-- --ignored`). Either
//!
//! - an external server, from `OPENCAP_TEST_PG_HOST`, `_PORT`, `_USER`, `_PASSWORD`, `_DB` and the shell commands
//!   `_STOP` and `_START` that stop and start it (CI: the job's service container, `docker stop` / `docker start`), or
//! - a throwaway cluster made with the machine's own `initdb` and `pg_ctl`, on a free loopback port.
//!
//! The client for the checks is `psql`. Shared by the logger's own tests and the engine's end-to-end test.
#![allow(dead_code)] // each test file uses part of it

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub enum Control {
    External { stop: String, start: String },
    Local { bin: PathBuf, dir: PathBuf },
}

pub struct Pg {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Option<String>,
    pub database: String,
    control: Control,
    running: bool,
}

/// The directory of the newest installed server programs.
fn server_bin() -> PathBuf {
    let root = std::path::Path::new("/usr/lib/postgresql");
    let mut versions: Vec<(u32, PathBuf)> = std::fs::read_dir(root)
        .map(|d| {
            d.filter_map(Result::ok)
                .filter_map(|e| Some((e.file_name().to_str()?.parse().ok()?, e.path().join("bin"))))
                .filter(|(_, p): &(u32, PathBuf)| p.join("pg_ctl").exists())
                .collect()
        })
        .unwrap_or_default();
    versions.sort();
    versions.pop().map(|v| v.1).unwrap_or_else(|| {
        panic!(
            "this test needs a PostgreSQL server: set OPENCAP_TEST_PG_HOST (and _STOP, _START) or install the server"
        )
    })
}

fn run(cmd: &mut Command) {
    let out = cmd.output().unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
    assert!(
        out.status.success(),
        "{cmd:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn shell(line: &str) {
    run(Command::new("sh").arg("-c").arg(line));
}

impl Pg {
    /// The external server of the environment, or a new local cluster.
    pub fn from_env_or_local(name: &str) -> Pg {
        let var = |n: &str| std::env::var(format!("OPENCAP_TEST_PG_{n}")).ok().filter(|v| !v.is_empty());
        let Some(host) = var("HOST") else { return Pg::local(name, "") };
        let need = |n: &str| var(n).unwrap_or_else(|| panic!("OPENCAP_TEST_PG_{n} is not set"));
        let pg = Pg {
            host,
            port: need("PORT").parse().expect("OPENCAP_TEST_PG_PORT"),
            user: need("USER"),
            password: var("PASSWORD"),
            database: need("DB"),
            control: Control::External { stop: need("STOP"), start: need("START") },
            running: true,
        };
        pg.wait();
        pg
    }

    /// A local cluster with `extra` appended to its `postgresql.conf`; connections on loopback are trusted.
    pub fn local(name: &str, extra: &str) -> Pg {
        let bin = server_bin();
        let dir = std::env::temp_dir().join(format!("ocpg-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        run(Command::new(bin.join("initdb"))
            .args(["-U", "postgres", "-A", "trust", "--no-sync", "-D"])
            .arg(dir.join("data")));
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let conf = dir.join("data/postgresql.conf");
        let mut text = std::fs::read_to_string(&conf).unwrap();
        text.push_str(&format!(
            "\nport = {port}\nlisten_addresses = '127.0.0.1'\nunix_socket_directories = '{}'\n{extra}\n",
            dir.display()
        ));
        std::fs::write(&conf, text).unwrap();
        let mut pg = Pg {
            host: "127.0.0.1".into(),
            port,
            user: "postgres".into(),
            password: None,
            database: "postgres".into(),
            control: Control::Local { bin, dir },
            running: false,
        };
        pg.start();
        pg
    }

    pub fn dir(&self) -> Option<&PathBuf> {
        match &self.control {
            Control::Local { dir, .. } => Some(dir),
            Control::External { .. } => None,
        }
    }

    fn psql_command(&self, sql: &str) -> Command {
        let program = match &self.control {
            Control::Local { bin, .. } => bin.join("psql"),
            Control::External { .. } => "psql".into(),
        };
        let mut c = Command::new(program);
        c.args(["-X", "-A", "-t", "-v", "ON_ERROR_STOP=1", "-h", &self.host, "-p", &self.port.to_string()])
            .args(["-U", &self.user, "-d", &self.database, "-c", sql])
            .env("PGCONNECT_TIMEOUT", "5");
        if let Some(p) = &self.password {
            c.env("PGPASSWORD", p);
        }
        c
    }

    /// The rows of a query, one line each (`|` between columns).
    pub fn query(&self, sql: &str) -> Vec<String> {
        let out = self.psql_command(sql).output().expect("psql");
        assert!(out.status.success(), "{sql}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).lines().filter(|l| !l.is_empty()).map(str::to_string).collect()
    }

    fn answers(&self) -> bool {
        self.psql_command("SELECT 1").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    }

    fn wait(&self) {
        let t = Instant::now();
        while !self.answers() {
            assert!(t.elapsed() < Duration::from_secs(60), "PostgreSQL does not answer on {}:{}", self.host, self.port);
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    pub fn stop(&mut self) {
        match &self.control {
            Control::External { stop, .. } => shell(stop),
            Control::Local { bin, dir } => run(Command::new(bin.join("pg_ctl"))
                .args(["stop", "-w", "-m", "fast", "-D"])
                .arg(dir.join("data"))
                .stdout(Stdio::null())),
        }
        self.running = false;
        assert!(!self.answers(), "the server still answers after it was stopped");
    }

    /// The server dies without a clean shutdown (`pg_ctl stop -m immediate`: connections are cut mid-statement and
    /// recovery runs at the next start). An external server uses `OPENCAP_TEST_PG_CRASH` when it is set, else `_STOP`.
    pub fn crash(&mut self) {
        match &self.control {
            Control::External { stop, .. } => shell(&std::env::var("OPENCAP_TEST_PG_CRASH").unwrap_or(stop.clone())),
            Control::Local { bin, dir } => run(Command::new(bin.join("pg_ctl"))
                .args(["stop", "-w", "-m", "immediate", "-D"])
                .arg(dir.join("data"))
                .stdout(Stdio::null())),
        }
        self.running = false;
        assert!(!self.answers(), "the server still answers after it crashed");
    }

    /// Cut every other connection (a network reset, a failover, an idle-timeout) while the server stays up.
    pub fn kill_connections(&self) {
        self.query("SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE pid <> pg_backend_pid() AND datname IS NOT NULL");
    }

    pub fn start(&mut self) {
        match &self.control {
            Control::External { start, .. } => shell(start),
            Control::Local { bin, dir } => {
                // pg_ctl's output goes to a file: a pipe would stay open as long as the server runs
                let status = Command::new(bin.join("pg_ctl"))
                    .args(["start", "-w", "-D"])
                    .arg(dir.join("data"))
                    .arg("-l")
                    .arg(dir.join("server.log"))
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .expect("pg_ctl");
                assert!(status.success(), "{}", std::fs::read_to_string(dir.join("server.log")).unwrap_or_default());
            }
        }
        self.running = true;
        self.wait();
    }
}

impl Drop for Pg {
    fn drop(&mut self) {
        match &self.control {
            Control::External { start, .. } => {
                if !self.running {
                    let _ = Command::new("sh").arg("-c").arg(start).status();
                }
            }
            Control::Local { bin, dir } => {
                let _ = Command::new(bin.join("pg_ctl"))
                    .args(["stop", "-m", "immediate", "-D"])
                    .arg(dir.join("data"))
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}
