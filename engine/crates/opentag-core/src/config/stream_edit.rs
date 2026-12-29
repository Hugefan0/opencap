//! The `streams` of a project through the API (RFC 0006, D-215), edited like every list ([`list_edit`](super::list_edit)):
//! the project is loaded with the change in place, so a stream's connection and the node's limits are checked too. The
//! connections themselves are settings of the node ([`connection_edit`](super::connection_edit)).

use serde_json::Value as Json;

use super::audit::{Actor, AuditLog};
use super::connection_edit::and_connection;
use super::list_edit::ListItem;
use super::streams::{ConnectionCfg, StreamSpec};
use super::writes::{ConfigWriter, Outcome, WriteFailure};

impl ListItem for StreamSpec {
    const KEY: &'static str = "streams";
    const PATH: &'static str = "/api/v1/streams";
    const AUDIT: &'static str = "stream";
    const NOUN: &'static str = "stream";

    fn id(&self) -> &str {
        &self.id
    }

    fn validate(&self, at: &str) -> Result<(), String> {
        self.validate(at)
    }
}

impl ConfigWriter {
    /// Add a stream together with the connection it sends over: both or neither, one version and one audit entry.
    pub fn create_stream_and_connection(
        &self,
        audit: &AuditLog,
        actor: &Actor,
        stream: &Json,
        (name, connection): (&str, &ConnectionCfg),
        if_match: Option<&str>,
    ) -> Result<Outcome, WriteFailure> {
        let also = |applied| and_connection(&self.dir, applied, name, connection);
        self.create_item_and::<StreamSpec>(audit, actor, stream, if_match, also)
    }
}
