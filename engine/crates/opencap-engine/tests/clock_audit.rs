//! Clock steps (NTP jump, manual change, DST): nothing here runs the engine under a stepped clock (no libfaketime), so this
//! is the next best thing: a source audit that fails when wall-clock time enters the code whose timing must not follow it.
//!
//! The rule: leases, heartbeats, takeover, give-back, the witness table and the alarm delays and rate windows run on the
//! monotonic clock (`Instant`, `tokio::time`, `opencap_core::value::mono`). The wall clock (`Utc::now`, `now_utc`,
//! `SystemTime`) may label a record or a status, never decide a duration. Each use below is a label; a new one fails this
//! test until it is read and added, with the reason, to the list.

use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Lines of non-test code that name a wall-clock source.
fn wall_clock_lines(file: &Path) -> Vec<String> {
    let src = std::fs::read_to_string(file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    // everything before the unit tests of the file
    let code = src.split("#[cfg(test)]").next().unwrap_or(&src);
    code.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with("//"))
        .filter(|l| {
            l.contains("Utc::now") || l.contains("now_utc()") || l.contains("SystemTime") || l.contains("UNIX_EPOCH")
        })
        .map(String::from)
        .collect()
}

fn audit(file: &str, allowed: &[&str]) {
    let path = root().join(file);
    let found = wall_clock_lines(&path);
    let unexpected: Vec<&String> = found.iter().filter(|l| !allowed.iter().any(|a| l.contains(a))).collect();
    assert!(
        unexpected.is_empty(),
        "{file}: wall-clock time in code that must run on the monotonic clock; read it, then list it in tests/clock_audit.rs with the reason:\n{}",
        unexpected.iter().map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn the_redundancy_pair_keeps_time_with_the_monotonic_clock() {
    // two labels shown on the status page: when the standby last copied the alarms and the project
    audit(
        "crates/opencap-engine/src/redundancy.rs",
        &["alarm_synced_at = Some(chrono::Utc::now()", "project_synced_at = Some(chrono::Utc::now()"],
    );
    // the witness table's leases are `Instant`s
    audit("crates/opencap-engine/src/witness.rs", &[]);
}

#[test]
fn alarm_delays_and_windows_use_the_monotonic_clock() {
    // `Now { ms: mono(), utc: now_utc() }`: `ms` decides, `utc` is the timestamp of the record
    audit("north/alarms/src/service.rs", &["utc: now_utc()"]);
    for f in ["machine.rs", "monitor.rs", "record.rs", "store.rs", "engine.rs"] {
        let p = format!("north/alarms/src/{f}");
        if root().join(&p).exists() {
            audit(&p, &[]);
        }
    }
}

#[test]
fn the_data_logger_stamps_records_with_the_wall_clock_and_nothing_else() {
    // record, status and error times; the retention cutoff is the one wall-clock decision (docs/known-gaps.md, "Clock steps")
    audit(
        "north/datalogger/src/engine.rs",
        &[
            "c.last_row = Some(iso_utc(Utc::now()))",
            "running.group.changed(d, &values, now, Utc::now())",
            "running.group.fire(&values, now, Utc::now())",
        ],
    );
    audit("north/datalogger/src/destination.rs", &["iso_utc(Utc::now())"]);
    audit("north/datalogger/src/sink/sqlite.rs", &["chrono::Utc::now() - chrono::Duration::days"]);
    audit("north/datalogger/src/sink/postgres.rs", &["chrono::Utc::now() - chrono::Duration::days"]);
}
