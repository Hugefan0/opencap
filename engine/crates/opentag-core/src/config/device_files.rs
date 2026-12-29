//! The files of the computer that the parameters of devices name: certificates and keys (D-772). As with the settings of the
//! node (D-762), whoever edits a project over the API chooses none: the engine would read any file they name, and show the
//! key of one device to a host of their choice. Paths that the project has already may move with a device or be copied to
//! another one, and may go.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::{json, Value as Json};

use super::drivers::driver_info;
use super::project_doc;
use super::writes::WriteFailure;

/// The files that `device` (as `project.json` has it) names: (parameter, path).
fn files_of(device: &Json) -> impl Iterator<Item = (&'static str, &Json)> {
    let params = device["driver"].as_str().and_then(driver_info).map_or(&[][..], |d| d.file_params);
    let is_set = |path: &Json| !path.is_null() && path != "";
    params.iter().map(|param| (*param, &device["params"][*param])).filter(move |(_, path)| is_set(path))
}

fn devices(project: &Json) -> impl Iterator<Item = &Json> {
    let channels = project["channels"].as_array().into_iter().flatten();
    channels.flat_map(|channel| channel["devices"].as_array().into_iter().flatten())
}

/// The same for a `device` that somebody tries out over the API before it is in the project in `dir`.
pub fn check_unsaved(dir: &Path, device: &Json) -> Result<(), String> {
    if files_of(device).next().is_none() {
        return Ok(());
    }
    let project = project_doc::read(dir).map_err(|e| e.message)?;
    DeviceFiles::of(&project).check(device).map_err(|e| e.message)
}

/// The files that a project names.
pub(super) struct DeviceFiles(BTreeSet<(&'static str, String)>);

impl DeviceFiles {
    pub(super) fn of(project: &Json) -> Self {
        Self(devices(project).flat_map(files_of).map(|(param, path)| (param, path.to_string())).collect())
    }

    /// 403 for the first file of `device` that the project does not name.
    fn check(&self, device: &Json) -> Result<(), WriteFailure> {
        let Some((param, _)) = files_of(device).find(|(param, path)| !self.0.contains(&(*param, path.to_string())))
        else {
            return Ok(());
        };
        let name = device["id"].as_str().or(device["name"].as_str()).unwrap_or("the device");
        let message = format!(
            "{name}: params.{param} changes on the computer of the engine only (opentag-engine config import): it names a file of the computer"
        );
        let errors = vec![json!({"loc": ["body", "params", param], "msg": message, "type": "locked"})];
        Err(WriteFailure { status: 403, message, errors })
    }

    pub(super) fn check_all(&self, project: &Json) -> Result<(), WriteFailure> {
        devices(project).try_for_each(|device| self.check(device))
    }
}
