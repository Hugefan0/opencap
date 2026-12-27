//! The project as the model reads it, kept while its version is in force. After a change only the devices that are new are read:
//! a tag that is added to a plant of 200,000 costs the reading of one device.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::Value as Json;

use super::{file, hashes, is_there, newest, open, Objects, Result, StoreError};
use crate::config::loader::{from_json, ConfigError, PROJECT_FILE};
use crate::config::{Channel, Device, ProjectV2};
use crate::sync::lock;

/// The configuration in force: both documents are of one version, whoever saves another in this moment (D-754).
pub struct InForce {
    /// The revision of the documents, without the script files.
    pub revision: String,
    pub project: Option<Arc<ProjectV2>>,
    pub node: Option<String>,
}

#[derive(Clone)]
struct Kept {
    /// The name of the project's object.
    name: String,
    /// The names of its devices, in the order they have.
    devices: Vec<Vec<String>>,
    project: Arc<ProjectV2>,
}

fn kept() -> &'static Mutex<HashMap<PathBuf, Kept>> {
    static KEPT: OnceLock<Mutex<HashMap<PathBuf, Kept>>> = OnceLock::new();
    KEPT.get_or_init(Mutex::default)
}

fn store_failed(e: StoreError) -> ConfigError {
    ConfigError::Invalid(e.to_string())
}

/// What `dir` has in its database, `None` when it has none. The project is a valid one by itself; whether it fits the settings of
/// the node is for [`finalize_project`](crate::config::loader::finalize_project) to say.
pub fn in_force(dir: &Path) -> std::result::Result<Option<InForce>, ConfigError> {
    if !is_there(dir) {
        return Ok(None);
    }
    let read = || -> Result<_> {
        let mut db = open(&file(dir), false)?;
        let db = db.transaction()?; // nothing is cleaned away while it is read
        let version = newest(&db)?;
        let objects = Objects(&db);
        let root = objects.root(&version.root)?;
        let node = root.node.map(|name| objects.get(&name)).transpose()?;
        let project = root.project.map(|name| typed(&objects, dir, &name)).transpose()?;
        Ok((version, project, node))
    };
    let (version, project, node) = read().map_err(store_failed)?;
    Ok(Some(InForce { revision: version.revision().to_string(), project: project.transpose()?, node }))
}

type Checked = std::result::Result<Arc<ProjectV2>, ConfigError>;

fn typed(objects: &Objects<'_>, dir: &Path, name: &str) -> Result<Checked> {
    let last = lock(kept()).get(dir).cloned();
    if let Some(last) = last.as_ref().filter(|last| last.name == name) {
        return Ok(Ok(last.project.clone()));
    }
    let made = match assemble(objects, name, last.as_ref())? {
        Some((project, devices)) => project.validate().map(|()| (project, devices)).ok(),
        None => None,
    };
    let Some((project, devices)) = made else {
        // the whole document says where in it the fault is
        return Ok(crate::config::loader::project_of(Path::new(PROJECT_FILE), objects.project(name)?).map(Arc::new));
    };
    let project = Arc::new(project);
    let kept_now = Kept { name: name.into(), devices, project: project.clone() };
    lock(kept()).insert(dir.to_path_buf(), kept_now);
    Ok(Ok(project))
}

type Assembled = Option<(ProjectV2, Vec<Vec<String>>)>;

/// The project with the devices of `last` that are in it still, and the others read. `None`: the model refuses something.
fn assemble(objects: &Objects<'_>, name: &str, last: Option<&Kept>) -> Result<Assembled> {
    let mut there: HashMap<&str, &Device> = HashMap::new();
    if let Some(last) = last {
        for (names, channel) in last.devices.iter().zip(&last.project.channels) {
            there.extend(names.iter().map(String::as_str).zip(&channel.devices));
        }
    }
    let mut doc = objects.json(name)?;
    let Some(channels) = doc.get_mut("channels").map(|list| std::mem::replace(list, Json::Array(Vec::new()))) else {
        return Ok(None);
    };
    let Ok(mut project) = from_json::<ProjectV2>(doc) else { return Ok(None) };
    let mut names = Vec::new();
    for channel in hashes(&channels)? {
        let mut body = objects.json(channel)?;
        let Some(devices) = body.get_mut("devices").map(|list| std::mem::replace(list, Json::Array(Vec::new()))) else {
            return Ok(None);
        };
        let Ok(mut channel) = from_json::<Channel>(body) else { return Ok(None) };
        let devices: Vec<String> = hashes(&devices)?.into_iter().map(str::to_string).collect();
        for device in &devices {
            let device = match there.get(device.as_str()) {
                Some(device) => (*device).clone(),
                None => match serde_json::from_str(&objects.get(device)?) {
                    Ok(device) => device,
                    Err(_) => return Ok(None),
                },
            };
            channel.devices.push(device);
        }
        names.push(devices);
        project.channels.push(channel);
    }
    Ok(Some((project, names)))
}
