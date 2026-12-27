//! The `log_groups` of a project through the API (docs/spec/data-logger.md section 8), edited like every list
//! ([`list_edit`](super::list_edit)): the project is loaded with the change in place, so a group naming a destination the
//! node does not have is refused. The destinations themselves are node settings and are only read here: no route can make
//! the node write anywhere new.

use std::path::Path;

use serde_json::{json, Value as Json};

use super::config_revision;
use super::list_edit::{stored, ListItem};
use super::loader::{is_v2, load_node};
use super::logger::{DestinationCfg, Layout, LogGroup};
use super::models::PollerConfig;
use super::writes::WriteFailure;

impl ListItem for LogGroup {
    const KEY: &'static str = "log_groups";
    const ANSWER: &'static str = "groups";
    const PATH: &'static str = "/api/v1/logger/groups";
    const AUDIT: &'static str = "logger.group";
    const NOUN: &'static str = "log group";

    fn id(&self) -> &str {
        &self.id
    }

    fn validate(&self, at: &str) -> Result<(), String> {
        self.validate(at)
    }
}

fn node(dir: &Path) -> Result<PollerConfig, WriteFailure> {
    load_node(dir).map_err(|e| WriteFailure::new(409, e.to_string()))
}

/// A log group with what the history route needs of its destination.
#[derive(Debug, Clone)]
pub struct HistorySource {
    pub group: LogGroup,
    /// `postgres`, `sqlite`, `csv` or `odbc`.
    pub kind: &'static str,
    /// The file of a SQLite destination.
    pub path: Option<String>,
}

impl HistorySource {
    /// Only a SQLite file with a row for each tag is read back (docs/spec/history-api.md section 1).
    pub fn can_be_read(&self) -> bool {
        self.kind == "sqlite" && self.group.layout == Layout::Narrow
    }
}

/// Every log group of the project with the type (and, for SQLite, the file) of its destination, in project order.
pub fn history_sources(dir: &Path) -> Result<Vec<HistorySource>, WriteFailure> {
    if !is_v2(dir) {
        return Ok(Vec::new());
    }
    let node = node(dir)?;
    Ok(stored::<LogGroup>(dir)?
        .into_iter()
        .filter_map(|group| {
            let destination = node.logger.destinations.get(&group.destination)?;
            let path = match destination {
                DestinationCfg::Sqlite { path } => Some(path.clone()),
                _ => None,
            };
            Some(HistorySource { kind: destination.kind(), path, group })
        })
        .collect())
}

/// The node's destinations: name, type, where (no environment value, no secret) and the groups that use each.
pub fn read_destinations(dir: &Path) -> Result<Json, WriteFailure> {
    let revision = config_revision(dir);
    let node = node(dir)?;
    let groups = stored::<LogGroup>(dir)?;
    let items: Vec<Json> = node
        .logger
        .destinations
        .iter()
        .map(|(name, d)| {
            let by: Vec<&str> = groups.iter().filter(|g| &g.destination == name).map(|g| g.id.as_str()).collect();
            json!({"name": name, "type": d.kind(), "target": d.target(), "used_by": by})
        })
        .collect();
    Ok(json!({"revision": revision, "destinations": items}))
}
