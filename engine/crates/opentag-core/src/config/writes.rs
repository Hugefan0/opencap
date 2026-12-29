//! The configuration writer: what the API changes the project of a node with (G7). A `PUT`, `POST`, `PATCH` or `DELETE`
//! of the API is one method of [`ConfigWriter`] and gives an [`Outcome`] or a [`WriteFailure`].
//!
//! How a change is made, checked, written and audited is in [`change`](super::change); the methods are with what they
//! change: channels and devices in [`device_edit`](super::device_edit) and [`move_edit`](super::move_edit), tags in [`tag_edit`](super::tag_edit), tag
//! groups in [`group_edit`](super::group_edit), the lists of the project in [`list_edit`](super::list_edit), the limits
//! of the OPC UA server in [`opcua_edit`](super::opcua_edit), an import in [`import_stage`](super::import_stage).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value as Json};

use super::audit::Change;
use super::store::StoreError;
use super::writer::WriteError;

/// Why a change was refused or failed, in the shape the API answers with.
#[derive(Debug)]
pub struct WriteFailure {
    pub status: u16,
    pub message: String,
    /// What is wrong, one by one: `{"loc": [...], "msg", "type"}` (a 422 names the fields, a 409 what stands in the way).
    pub errors: Vec<Json>,
}

impl WriteFailure {
    pub(super) fn new(status: u16, message: impl Into<String>) -> Self {
        Self { status, message: message.into(), errors: Vec::new() }
    }

    pub(super) fn invalid(message: impl Into<String>, loc: &[&str]) -> Self {
        let message = message.into();
        let errors = vec![json!({"loc": loc, "msg": message, "type": "value_error"})];
        Self { status: 422, message, errors }
    }
}

impl From<WriteError> for WriteFailure {
    fn from(e: WriteError) -> Self {
        Self::new(e.status(), e.message())
    }
}

impl From<StoreError> for WriteFailure {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::NotFound => super::project_doc::no_project(),
            StoreError::Stale => Self::new(412, e.to_string()),
            StoreError::Document(why) => Self::new(409, why),
            StoreError::Altered(_) => Self::new(503, e.to_string()),
            StoreError::Io(_) => Self::new(500, format!("could not write the configuration: {e}")),
        }
    }
}

/// What a change did: the body of the write answer.
#[derive(Debug)]
pub struct Outcome {
    pub action: String,
    pub target: String,
    pub revision: String,
    pub files: Vec<String>,
    pub changes: Vec<Json>,
    pub warnings: Vec<String>,
    pub data: Json,
    /// YAML files whose comments could not be kept (the version before has the old text).
    pub comments_lost: Vec<String>,
    /// What a rename of a tag rewrote elsewhere in the project (D-512): `{kind, id, field, from, to}` each. Empty
    /// (and left out of the answer) for every other change.
    pub references_updated: Vec<Json>,
    /// It says what would be changed, and nothing was.
    pub dry_run: bool,
}

impl Outcome {
    pub fn body(&self) -> Json {
        let mut o = json!({"ok": true, "action": self.action, "target": self.target, "revision": self.revision,
            "files": self.files, "changes": self.changes, "truncated": 0, "warnings": self.warnings});
        if !self.data.is_null() {
            o["data"] = self.data.clone();
        }
        if !self.comments_lost.is_empty() {
            o["comments_lost"] = json!(self.comments_lost);
        }
        if !self.references_updated.is_empty() {
            o["references_updated"] = json!(self.references_updated);
        }
        if self.dry_run {
            o["dry_run"] = json!(true);
        }
        o
    }

    /// The change as the audit log keeps it.
    pub(super) fn audit_entry(&self, detail: Option<Json>) -> Change {
        Change {
            action: self.action.clone(),
            target: self.target.clone(),
            revision: Some(self.revision.clone()),
            files: Some(self.files.clone()),
            changes: Some(self.changes.clone()),
            detail,
        }
    }
}

/// Asks the engine's driver to plan one device (given as JSON): `(tag name, reason)` for each tag it
/// cannot read (an address the driver does not parse, a dtype it cannot serve).
pub type TagCheck = Arc<dyn Fn(&Json) -> Vec<(String, String)> + Send + Sync>;

/// Asks the engine's driver whether it accepts a device (given as JSON) at all: `Some(reason)` for parameters it
/// refuses. `None` also for a driver this build does not have.
pub type DeviceCheck = Arc<dyn Fn(&Json) -> Option<String> + Send + Sync>;

pub struct ConfigWriter {
    pub(super) dir: PathBuf,
    /// One change at a time.
    pub(super) lock: Mutex<()>,
    pub(super) tag_check: Option<TagCheck>,
    pub(super) device_check: Option<DeviceCheck>,
    /// Never make a change with a part of the project (a test that compares the two ways).
    pub(super) whole_projects: bool,
}

impl ConfigWriter {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into(), lock: Mutex::new(()), tag_check: None, device_check: None, whole_projects: false }
    }

    /// Tag writes then run the device's driver planner on the tags they touch (422 with its reason).
    pub fn with_tag_check(mut self, check: TagCheck) -> Self {
        self.tag_check = Some(check);
        self
    }

    #[cfg(test)]
    pub(super) fn with_whole_projects(mut self) -> Self {
        self.whole_projects = true;
        self
    }

    /// Device writes then refuse a device whose driver does not accept it (422, field `params`).
    pub fn with_device_check(mut self, check: DeviceCheck) -> Self {
        self.device_check = Some(check);
        self
    }
}
