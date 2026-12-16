//! The destinations (`docs/spec/data-logger.md` sections 5 and 6). A sink writes queued firings in order and remembers
//! the last outbox row it wrote, together with the rows, so that a retry writes nothing twice.

use std::sync::Arc;

use async_trait::async_trait;

use opencap_core::config::logger::DestinationCfg;

use crate::record::Record;

pub mod csv;
#[cfg(feature = "odbc")]
pub mod odbc;
pub mod odbc_dialect;
pub mod postgres;
pub mod prune;
pub mod sqlite;

pub use prune::{Clock, PruneControl, PruneGuard, PruneStats, Pruner, SystemClock, Verdict};

/// One queued firing: its outbox row and the record.
#[derive(Debug, Clone)]
pub struct Entry {
    pub id: i64,
    pub record: Record,
}

#[derive(Debug, thiserror::Error)]
pub enum SinkError {
    /// The destination cannot be reached or is not set up: the rows wait and are tried again.
    #[error("{0}")]
    Unavailable(String),
    /// The destination refuses these rows for what they are: trying again cannot help.
    #[error("{0}")]
    Rejected(String),
}

/// Reads one environment variable.
pub type Env = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Delete the rows of `table` whose `time_column` is older than `days` (a log group's `retain_days`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Retention {
    pub table: String,
    pub time_column: String,
    pub days: u32,
}

/// The most rows one pass deletes from one table in a statement, and the most statements before it comes back later
/// (how often a pass runs, and what lets it run, is in [`prune`]).
pub(crate) const PRUNE_CHUNK: i64 = 10_000;
pub(crate) const PRUNE_MAX_CHUNKS: usize = 50;

#[async_trait]
pub trait Sink: Send {
    /// What to delete when there is time (default: nothing is ever deleted).
    fn set_retention(&mut self, _rules: Vec<Retention>) {}

    /// The clock guard and the numbers of the retention passes (default: the process's guard, numbers nobody reads).
    fn set_prune_control(&mut self, _control: PruneControl) {}

    /// Write the entries in order, all or none. Entries at or before the last id this destination remembers for
    /// `writer` (the outbox) are already there and are skipped.
    async fn write(&mut self, writer: &str, entries: &[Entry]) -> Result<(), SinkError>;

    /// Housekeeping while there is nothing to write.
    async fn idle(&mut self) -> Result<(), SinkError> {
        Ok(())
    }
}

/// A destination that cannot be written to for a reason that is not the database's: the rows wait and the reason shows in
/// the status.
pub(crate) struct Unavailable(pub &'static str);

#[async_trait]
impl Sink for Unavailable {
    async fn write(&mut self, _writer: &str, _entries: &[Entry]) -> Result<(), SinkError> {
        Err(SinkError::Unavailable(self.0.into()))
    }
}

pub fn open(cfg: &DestinationCfg, env: Env) -> Box<dyn Sink> {
    match cfg {
        DestinationCfg::Postgres { .. } => Box::new(postgres::PostgresSink::new(cfg.clone(), env)),
        #[cfg(feature = "odbc")]
        DestinationCfg::Odbc { .. } => odbc::open(cfg, env),
        #[cfg(not(feature = "odbc"))]
        DestinationCfg::Odbc { .. } => Box::new(Unavailable(
            "this build has no ODBC support (build opencap-datalogger with the cargo feature `odbc`)",
        )),
        DestinationCfg::Sqlite { path } => Box::new(sqlite::SqliteSink::new(path.into())),
        DestinationCfg::Csv { directory, max_bytes, max_age_s, keep_files } => Box::new(csv::CsvSink::new(
            directory.into(),
            csv::Rotation { max_bytes: *max_bytes as u64, max_age_s: *max_age_s, keep_files: *keep_files as usize },
        )),
    }
}

/// `"name"` with the quotes doubled: names are checked when the configuration loads, and a queued record is still not
/// trusted.
pub(crate) fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `"schema"."table"` or `"table"`.
pub(crate) fn quoted_table(table: &str) -> String {
    table.split('.').map(quoted).collect::<Vec<_>>().join(".")
}

/// Run blocking file or SQLite work: the writer moves to a thread and back.
pub(crate) async fn blocking<W: Send + 'static>(
    slot: &mut Option<W>,
    work: impl FnOnce(&mut W) -> Result<(), SinkError> + Send + 'static,
) -> Result<(), SinkError> {
    let Some(mut writer) = slot.take() else {
        return Err(SinkError::Unavailable("the destination's writer was lost; it starts again at a reload".into()));
    };
    match tokio::task::spawn_blocking(move || {
        let result = work(&mut writer);
        (writer, result)
    })
    .await
    {
        Ok((writer, result)) => {
            *slot = Some(writer);
            result
        }
        Err(e) => Err(SinkError::Unavailable(format!("the destination's writer failed: {e}"))),
    }
}
