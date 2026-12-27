//! Where the accounts are on the disk: which file, whose it is, and one writer at a time (RFC 0005 section 1, "Two writers").

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use opentag_shared::files::{prepare_private, Prepared};
use opentag_shared::lock::FileLock;
use opentag_shared::owner::Owner;

use super::file::Users;
use super::refused::Refused;
use crate::config::cache::FileId;
use crate::config::loader::NODE_FILE;
use crate::config::store;

/// The name of the file beside `node.yaml`.
pub const USERS_FILE: &str = "users.json";
/// How long a change waits for another one to end.
pub const LOCK_WAIT: Duration = Duration::from_secs(5);

/// The file of the accounts of one node.
#[derive(Debug, Clone)]
pub struct Place {
    config_dir: PathBuf,
    file: PathBuf,
    lock_wait: Duration,
}

/// What the file was like when it was read. `None`: it has to be read again to know.
pub(super) type Seen = Option<Option<FileId>>;

impl Place {
    /// `users_file` is `api.users_file` of `node.yaml`: a whole path, or one relative to the configuration folder.
    pub fn new(config_dir: &Path, users_file: Option<&str>) -> Self {
        // a whole path in every message: the command line is run from anywhere
        let config_dir = std::path::absolute(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
        let file = config_dir.join(users_file.unwrap_or(USERS_FILE));
        Self { config_dir, file, lock_wait: LOCK_WAIT }
    }

    /// Another limit than [`LOCK_WAIT`], for a test that does not want to wait for it.
    pub fn with_lock_wait(mut self, limit: Duration) -> Self {
        self.lock_wait = limit;
        self
    }

    pub(super) fn lock_wait(&self) -> Duration {
        self.lock_wait
    }

    pub fn file(&self) -> &Path {
        &self.file
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    fn lock_file(&self) -> PathBuf {
        let mut name = self.file.as_os_str().to_owned();
        name.push(".lock");
        name.into()
    }

    pub(super) fn seen(&self) -> Seen {
        FileId::of(&self.file, SystemTime::now())
    }

    /// The accounts, none when there is no file. A file that cannot be read or understood is an error: it is not "no accounts".
    pub(super) fn read(&self) -> Result<Users, String> {
        let text = match fs::read(&self.file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Users::default()),
            Err(e) => return Err(format!("cannot read {}: {e}", self.file.display())),
        };
        let text = String::from_utf8(text).map_err(|_| "it is not UTF-8 text".to_string());
        text.and_then(|text| Users::from_text(&text))
            .map_err(|why| format!("cannot understand {}: {why}", self.file.display()))
    }

    /// Nobody else changes the accounts while this is held.
    pub(super) fn lock(&self, limit: Duration) -> Result<FileLock, Refused> {
        let file = self.lock_file();
        match FileLock::wait_private(&file, self.owner(), limit) {
            Ok(Some(held)) => Ok(held),
            Ok(None) => Err(Refused::Busy(file.display().to_string())),
            Err(e) => Err(Refused::ReadOnly(format!("cannot write {}: {e}", file.display()))),
        }
    }

    /// The new file, whole and on the disk, but not in its place yet.
    pub(super) fn prepare(&self, users: &Users) -> Result<Prepared, Refused> {
        prepare_private(&self.file, users.to_text(), self.owner()).map_err(|e| self.not_written(&e))
    }

    pub(super) fn not_written(&self, e: &io::Error) -> Refused {
        Refused::ReadOnly(format!("cannot write {}: {e}", self.file.display()))
    }

    /// Whose the files are when root writes them: who has the old one, or else who would have to read the new one.
    fn owner(&self) -> Option<Owner> {
        Owner::of(&self.file).or_else(|| self.owner_of_the_first())
    }

    /// The owner of the folder, and when that is root's, of the configuration in it.
    fn owner_of_the_first(&self) -> Option<Owner> {
        let folder = self.file.ancestors().skip(1).find_map(Owner::of);
        let node = || Owner::of(&store::file(&self.config_dir)).or_else(|| Owner::of(&self.config_dir.join(NODE_FILE)));
        folder.filter(|owner| !owner.is_root()).or_else(node).or(folder)
    }

    /// May the engine be unable to read the file? The sentence for whoever has just changed it, and perhaps made it.
    pub fn who_has_to_read_it(&self, is_new: bool) -> Option<String> {
        let (is, expected) = (Owner::of(&self.file)?, self.owner_of_the_first()?);
        let whose = if is.is_root() {
            "root"
        } else if is_new && !expected.is_root() && !expected.is_same_user(&is) {
            "you and the configuration to somebody else"
        } else {
            return None;
        };
        let (file, lock) = (self.file.display(), self.lock_file());
        Some(format!(
            "{file} belongs to {whose}. The user the engine runs as has to be able to read it: chown <user> {file} {}",
            lock.display()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("opentag-accounts-place-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_file_is_beside_node_yaml_unless_it_is_said_where() {
        // whole paths of this system: on Windows one without a drive is not whole
        let (config, state) = (std::env::temp_dir().join("etc"), std::env::temp_dir().join("var"));
        let of = |users_file| Place::new(&config, users_file).file().to_path_buf();
        assert_eq!(of(None), config.join("users.json"));
        assert_eq!(of(Some("state/people.json")), config.join("state/people.json"));
        assert_eq!(of(state.join("users.json").to_str()), state.join("users.json"));
        let relative = Place::new(Path::new("config"), None);
        assert!(relative.file().is_absolute() && relative.file().ends_with("config/users.json"));
        assert!(relative.lock_file().ends_with("config/users.json.lock"));
    }

    #[test]
    fn a_file_that_is_missing_is_no_account_and_one_that_cannot_be_read_is_an_error() {
        let dir = dir("read");
        let place = Place::new(&dir, None);
        assert_eq!(place.read(), Ok(Users::default()));
        for (bytes, why) in
            [(&b""[..], "the end is missing"), (b"\xff\xfe", "UTF-8"), (b"{\"version\": 9}", "newer version")]
        {
            fs::write(place.file(), bytes).unwrap();
            let refused = place.read().unwrap_err();
            let named = refused.starts_with(&format!("cannot understand {}: ", place.file().display()));
            assert!(named && refused.contains(why), "{refused}");
        }
        fs::remove_file(place.file()).unwrap();
        fs::create_dir(place.file()).unwrap();
        let refused = place.read().unwrap_err();
        assert!(refused.starts_with(&format!("cannot read {}: ", place.file().display())), "{refused}");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// What root makes for the first account of an installed node. It proves something only where the tests run as root.
    #[cfg(unix)]
    #[test]
    fn what_root_writes_belongs_to_who_has_to_read_it() {
        use std::os::unix::fs::{chown, MetadataExt, PermissionsExt};
        let whose = |path: &Path| fs::metadata(path).map(|m| (m.uid(), m.gid())).unwrap();
        let write = |place: &Place| {
            drop(place.lock(Duration::ZERO).unwrap());
            place.prepare(&Users::default()).unwrap().put().unwrap();
            assert_eq!(whose(&place.lock_file()), whose(place.file()), "the lock file has the same owner");
            assert_eq!(fs::metadata(place.file()).unwrap().permissions().mode() & 0o777, 0o600);
            whose(place.file())
        };
        let config = |name: &str| {
            let dir = dir(name);
            fs::write(dir.join(NODE_FILE), "").unwrap();
            dir
        };

        let packaged = config("packaged"); // as the Linux packages make it: the folder is root's, node.yaml the engine's
        if whose(&packaged).0 != 0 {
            return;
        }
        let place = Place::new(&packaged, None);
        assert_eq!(write(&place), (0, 0));
        let note = place.who_has_to_read_it(false).unwrap();
        assert!(note.contains("belongs to root") && note.contains(&place.file().display().to_string()), "{note}");
        for file in [place.file(), &place.lock_file()] {
            fs::remove_file(file).unwrap();
        }
        fs::set_permissions(&packaged, fs::Permissions::from_mode(0o1775)).unwrap();
        chown(packaged.join(NODE_FILE), Some(54_321), Some(54_322)).unwrap();
        assert_eq!(write(&place), (54_321, 54_322), "without an old file and in a folder of root: who has node.yaml");
        assert_eq!(place.who_has_to_read_it(true), None);

        chown(place.file(), Some(54_323), Some(54_324)).unwrap();
        chown(place.lock_file(), Some(54_323), Some(54_324)).unwrap();
        assert_eq!(write(&place), (54_323, 54_324), "who had the old file");
        assert_eq!(place.who_has_to_read_it(false), None, "somebody meant it so");
        assert!(place.who_has_to_read_it(true).is_some());

        let own = config("own"); // a folder of the engine's user
        chown(&own, Some(54_321), Some(54_322)).unwrap();
        assert_eq!(write(&Place::new(&own, None)), (54_321, 54_322), "who has the folder");
        let elsewhere = Place::new(&packaged, Some(own.join("state/users.json").to_str().unwrap()));
        assert_eq!(write(&elsewhere), (54_321, 54_322), "the folder the file is in, not that of node.yaml");
        assert_eq!(whose(&own.join("state")), (54_321, 54_322), "and the folder made for it");
        for dir in [packaged, own] {
            fs::remove_dir_all(&dir).unwrap();
        }
    }
}
