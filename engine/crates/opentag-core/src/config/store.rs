//! Where the configuration of a node is kept: `opentag.db`, an SQLite file in its config directory (ADR-0024).
//!
//! It holds two documents, the project and the node's settings, which go by the names they have in an export
//! ([`PROJECT_FILE`] and [`NODE_FILE`]), and every version of them that was saved, with who saved it and why.
//!
//! **Objects.** A device, a channel, the rest of the project and the settings are objects, each kept under the SHA-256 of
//! its text. A channel names its devices by their hashes, the project its channels, and a root the project and the settings.
//! So a change of one tag writes one device, one channel, the project and a root, however large the plant; two versions
//! share what they have in common; and an object that was changed in the file by something else no longer fits its name:
//! it is refused ([`StoreError::Altered`]) and never runs.
//!
//! **Before there is a database** the documents are read from the files of those names. [`move_in`] takes them in, which the
//! engine does when it starts and a change does when it is the first one. A node whose config directory cannot be written
//! (a read-only volume of a container) goes on with its files, and nothing can be changed there, as before.

mod partial;
mod typed;

pub use partial::{loads, Partial};
pub use typed::{in_force, InForce};

use std::borrow::Cow;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use opentag_shared::owner::Owner;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value as Json};

use super::audit::Actor;
use super::loader::{NODE_FILE, PROJECT_FILE};
use super::project_doc;
use crate::text::hex;
use crate::time::{Digits, Timestamp};

pub const DB_FILE: &str = "opentag.db";
/// What the name of a document gets when it was taken into the database.
pub const MOVED_IN: &str = ".imported";
/// `PRAGMA application_id`: "OTag".
const APPLICATION: i32 = 0x4F54_6167;
const FORMAT: i32 = 1;
/// How long one process waits for another that is writing.
const BUSY: Duration = Duration::from_secs(5);
/// How many versions are kept. The oldest go when there are [`SLACK`] more.
pub const KEEP: i64 = 500;
const SLACK: i64 = 50;
/// The digits of a hash that are kept as its name: 160 bits.
const NAME: usize = 40;

#[derive(Debug)]
pub enum StoreError {
    /// There is neither a database nor a file with this document.
    NotFound,
    /// The content of `opentag.db` is not what OpenTag wrote.
    Altered(String),
    /// Somebody saved another version since the one a change was made of.
    Stale,
    /// A document that cannot be kept, and why.
    Document(String),
    /// It cannot be opened, read or written.
    Io(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("there is no configuration here"),
            Self::Altered(what) => write!(
                f,
                "{DB_FILE} was changed by something other than OpenTag, or is damaged ({what}). What is in it is not used. \
                 `opentag-engine config repair` goes back to the newest version that is whole"
            ),
            Self::Stale => f.write_str("the configuration was changed by somebody else in this moment"),
            Self::Document(why) => f.write_str(why),
            Self::Io(why) => write!(f, "{DB_FILE}: {why}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
        match e.sqlite_error_code() {
            Some(DatabaseCorrupt | NotADatabase) => Self::Altered(e.to_string()),
            _ => Self::Io(e.to_string()),
        }
    }
}

impl From<StoreError> for io::Error {
    fn from(e: StoreError) -> Self {
        let kind = match &e {
            StoreError::NotFound => io::ErrorKind::NotFound,
            StoreError::Altered(_) | StoreError::Document(_) => io::ErrorKind::InvalidData,
            StoreError::Stale | StoreError::Io(_) => io::ErrorKind::Other,
        };
        Self::new(kind, e.to_string())
    }
}

impl From<fmt::Error> for StoreError {
    fn from(e: fmt::Error) -> Self {
        Self::Io(e.to_string())
    }
}

type Result<T> = std::result::Result<T, StoreError>;

/// Who made a version, and what they did.
#[derive(Debug, Clone)]
pub struct Note<'a> {
    pub actor: &'a Actor,
    pub action: &'a str,
    pub target: &'a str,
}

/// A version as the history lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub id: i64,
    pub time: String,
    pub who: String,
    pub role: String,
    pub via: String,
    pub action: String,
    pub target: String,
    root: String,
}

impl Version {
    /// Versions with the same content have the same revision (the script files are not part of a version).
    pub fn revision(&self) -> &str {
        short(&self.root)
    }
}

/// The first 16 digits of a hash: what the API calls a revision.
fn short(hash: &str) -> &str {
    hash.get(..16).unwrap_or(hash)
}

/// The database of a config directory.
pub fn file(dir: &Path) -> PathBuf {
    dir.join(DB_FILE)
}

/// Is the configuration of `dir` in a database?
pub fn is_there(dir: &Path) -> bool {
    file(dir).is_file()
}

fn is_half_written(e: &rusqlite::Error) -> bool {
    let code = e.sqlite_error().map(|e| e.extended_code);
    code == Some(rusqlite::ffi::SQLITE_READONLY_ROLLBACK)
}

fn open(path: &Path, writes: bool) -> Result<Connection> {
    let access = if writes { OpenFlags::SQLITE_OPEN_READ_WRITE } else { OpenFlags::SQLITE_OPEN_READ_ONLY };
    let db = Connection::open_with_flags(path, access | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(BUSY)?;
    let application = || db.query_row("PRAGMA application_id", [], |row| row.get::<_, i32>(0));
    let application = match application() {
        // whoever wrote last was cut off in the middle, and only somebody who may write takes back what is half written
        Err(e) if is_half_written(&e) && !writes => {
            drop(open(path, true)?);
            application()?
        }
        answer => answer?,
    };
    let format: i32 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if application != APPLICATION {
        return Err(StoreError::Altered("it is another program's database".into()));
    }
    if format != FORMAT {
        return Err(StoreError::Io(format!(
            "it was written by another version of OpenTag (its format is {format}, this one has {FORMAT})"
        )));
    }
    if writes {
        // one file and nothing beside it once a change is done: a `-wal` that root left behind would lock the service out
        db.pragma_update(None, "synchronous", "FULL")?;
    }
    Ok(db)
}

/// The version in force.
pub fn current(dir: &Path) -> Result<Version> {
    if !is_there(dir) {
        return Err(StoreError::NotFound);
    }
    newest(&open(&file(dir), false)?)
}

const COLUMNS: &str = "id, time, who, role, via, action, target, root";

fn version_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<Version> {
    Ok(Version {
        id: row.get(0)?,
        time: row.get(1)?,
        who: row.get(2)?,
        role: row.get(3)?,
        via: row.get(4)?,
        action: row.get(5)?,
        target: row.get(6)?,
        root: row.get(7)?,
    })
}

fn newest(db: &Connection) -> Result<Version> {
    let sql = format!("SELECT {COLUMNS} FROM version ORDER BY id DESC LIMIT 1");
    db.query_row(&sql, [], version_of).optional()?.ok_or_else(|| StoreError::Altered("it has no version".into()))
}

/// The versions before `before` (all when `None`), newest first, at most `limit`.
pub fn versions(dir: &Path, before: Option<i64>, limit: usize) -> Result<Vec<Version>> {
    if !is_there(dir) {
        return Ok(Vec::new());
    }
    let db = open(&file(dir), false)?;
    let mut rows = db.prepare(&format!("SELECT {COLUMNS} FROM version WHERE id < ?1 ORDER BY id DESC LIMIT ?2"))?;
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let found = rows.query_map(params![before.unwrap_or(i64::MAX), limit], version_of)?;
    Ok(found.collect::<rusqlite::Result<_>>()?)
}

/// The two documents of a version.
#[derive(Debug, Clone, PartialEq)]
pub struct Documents {
    pub project: Option<Json>,
    pub node: Option<String>,
}

impl Documents {
    /// `(name, text)` of each, as an export has them.
    pub fn texts(self) -> Vec<(&'static str, String)> {
        let project = self.project.map(|doc| (PROJECT_FILE, project_doc::text(doc)));
        project.into_iter().chain(self.node.map(|text| (NODE_FILE, text))).collect()
    }
}

/// The documents of the version `id`; `NotFound` when there is no such version (any more).
pub fn documents(dir: &Path, id: i64) -> Result<(Version, Documents)> {
    if !is_there(dir) {
        return Err(StoreError::NotFound);
    }
    let db = open(&file(dir), false)?;
    let sql = format!("SELECT {COLUMNS} FROM version WHERE id = ?1");
    let version = db.query_row(&sql, [id], version_of).optional()?.ok_or(StoreError::NotFound)?;
    let documents = Objects(&db).documents(&version.root)?;
    Ok((version, documents))
}

/// The project of `dir` as a document: from the database, or from the file while there is none.
pub fn project(dir: &Path) -> Result<Json> {
    if !is_there(dir) {
        return project_from_text(&file_text(dir, PROJECT_FILE)?);
    }
    let db = open(&file(dir), false)?;
    let objects = Objects(&db);
    let root = objects.root(&newest(&db)?.root)?;
    objects.project(&root.project.ok_or(StoreError::NotFound)?)
}

/// [`project`] without its channels.
pub fn project_sections(dir: &Path) -> Result<Json> {
    let mut doc = if is_there(dir) {
        let db = open(&file(dir), false)?;
        let objects = Objects(&db);
        objects.json(&objects.root(&newest(&db)?.root)?.project.ok_or(StoreError::NotFound)?)?
    } else {
        project(dir)?
    };
    if let Some(doc) = doc.as_object_mut() {
        doc.shift_remove("channels");
    }
    Ok(doc)
}

/// The settings of the node as they are written.
pub fn node_text(dir: &Path) -> Result<String> {
    if !is_there(dir) {
        return file_text(dir, NODE_FILE);
    }
    let db = open(&file(dir), false)?;
    let objects = Objects(&db);
    let root = objects.root(&newest(&db)?.root)?;
    objects.get(&root.node.ok_or(StoreError::NotFound)?)
}

/// The document `name` as the text an export has.
pub fn text(dir: &Path, name: &str) -> Result<String> {
    match name {
        PROJECT_FILE if is_there(dir) => project(dir).map(project_doc::text),
        NODE_FILE => node_text(dir),
        _ => file_text(dir, name),
    }
}

/// [`text`] written into `out`, without holding all of it, or of the project, at once.
pub fn write_text(dir: &Path, name: &str, out: &mut impl fmt::Write) -> Result<()> {
    if !is_there(dir) || name != PROJECT_FILE {
        return Ok(out.write_str(&text(dir, name)?)?);
    }
    let mut db = open(&file(dir), false)?;
    let db = db.transaction()?; // nothing is cleaned away while it is read
    let objects = Objects(&db);
    let project = objects.root(&newest(&db)?.root)?.project.ok_or(StoreError::NotFound)?;
    project_doc::write(out, &objects.json(&project)?, &objects)
}

/// Is there a document `name`?
pub fn has(dir: &Path, name: &str) -> bool {
    if !is_there(dir) {
        return dir.join(name).exists();
    }
    // a database that cannot be read has its documents: whoever reads them is told what is wrong with it
    let root = open(&file(dir), false).and_then(|db| Objects(&db).root(&newest(&db)?.root));
    root.map_or(true, |root| if name == PROJECT_FILE { root.project.is_some() } else { root.node.is_some() })
}

fn file_text(dir: &Path, name: &str) -> Result<String> {
    text_in(name, fs::read(dir.join(name)))
}

/// The text in what was `read` of the file `name`.
pub(super) fn text_in(name: &str, read: io::Result<Vec<u8>>) -> Result<String> {
    let raw = read.map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => StoreError::NotFound,
        _ => StoreError::Io(format!("cannot read {name}: {e}")),
    })?;
    let text = String::from_utf8(raw).map_err(|_| StoreError::Document(format!("{name}: it is not UTF-8 text")))?;
    Ok(text.strip_prefix('\u{feff}').map(str::to_string).unwrap_or(text))
}

pub(super) fn project_from_text(text: &str) -> Result<Json> {
    let doc: Json =
        serde_json::from_str(text).map_err(|e| StoreError::Document(format!("{PROJECT_FILE}: invalid JSON: {e}")))?;
    if doc.is_object() {
        Ok(doc)
    } else {
        Err(StoreError::Document(format!("{PROJECT_FILE} is not an object")))
    }
}

// ------------------------------------------------------------------------------------------------ the objects

struct Root {
    project: Option<String>,
    node: Option<String>,
}

impl Root {
    fn body(&self) -> String {
        json!({"project": self.project, "node": self.node}).to_string()
    }
}

/// The hash an object is kept under.
fn name_of(body: &str) -> String {
    let mut name = hex(ring::digest::digest(&ring::digest::SHA256, body.as_bytes()).as_ref());
    name.truncate(NAME);
    name
}

fn hashes(list: &Json) -> Result<Vec<&str>> {
    let hash = |v: &'_ Json| v.as_str().map(|_| ());
    let list = list.as_array().filter(|list| list.iter().all(|v| hash(v).is_some()));
    Ok(list.ok_or_else(|| StoreError::Altered("a list of objects".into()))?.iter().filter_map(Json::as_str).collect())
}

struct Objects<'a>(&'a Connection);

/// A project names its channels, and a channel its devices.
impl project_doc::Parts for Objects<'_> {
    type Error = StoreError;
    fn part<'a>(&self, value: &'a Json) -> Result<Cow<'a, Json>> {
        let name = value.as_str().ok_or_else(|| StoreError::Altered("a list of objects".into()))?;
        self.json(name).map(Cow::Owned)
    }
}

impl Objects<'_> {
    fn get(&self, name: &str) -> Result<String> {
        let mut found = self.0.prepare_cached("SELECT body FROM object WHERE name = ?1")?;
        let body: Option<String> = found.query_row([name], |row| row.get(0)).optional()?;
        let body = body.ok_or_else(|| StoreError::Altered(format!("the object {} is missing", short(name))))?;
        if name_of(&body) != name {
            return Err(StoreError::Altered(format!("the object {} is another one", short(name))));
        }
        Ok(body)
    }

    fn json(&self, name: &str) -> Result<Json> {
        // its hash is right, so it is what was written
        serde_json::from_str(&self.get(name)?).map_err(|e| StoreError::Altered(e.to_string()))
    }

    fn root(&self, name: &str) -> Result<Root> {
        let body = self.json(name)?;
        let of = |key: &str| body[key].as_str().map(str::to_string);
        Ok(Root { project: of("project"), node: of("node") })
    }

    fn project(&self, name: &str) -> Result<Json> {
        let mut doc = self.json(name)?;
        if let Some(channels) = doc.get_mut("channels") {
            let mut whole = Vec::new();
            for channel in hashes(channels)? {
                let mut channel = self.json(channel)?;
                if let Some(devices) = channel.get_mut("devices") {
                    let found = hashes(devices)?.into_iter().map(|device| self.json(device));
                    *devices = Json::Array(found.collect::<Result<_>>()?);
                }
                whole.push(channel);
            }
            *channels = Json::Array(whole);
        }
        Ok(doc)
    }

    fn documents(&self, root: &str) -> Result<Documents> {
        let root = self.root(root)?;
        Ok(Documents {
            project: root.project.map(|name| self.project(&name)).transpose()?,
            node: root.node.map(|name| self.get(&name)).transpose()?,
        })
    }

    fn has(&self, name: &str) -> Result<bool> {
        Ok(self.0.prepare_cached("SELECT 1 FROM object WHERE name = ?1")?.exists([name])?)
    }

    fn put(&self, body: &str) -> Result<String> {
        let name = name_of(body);
        let mut new = self.0.prepare_cached("INSERT OR IGNORE INTO object (name, body) VALUES (?1, ?2)")?;
        new.execute([name.as_str(), body])?;
        Ok(name)
    }

    /// Keep the project; the objects that are there already stay as they are.
    fn put_project(&self, mut doc: Json) -> Result<String> {
        let shape = |what: &str| StoreError::Document(format!("{PROJECT_FILE}: {what} must be a list"));
        if let Some(channels) = doc.get_mut("channels") {
            for channel in channels.as_array_mut().ok_or_else(|| shape("channels"))? {
                if let Some(devices) = channel.get_mut("devices") {
                    for device in devices.as_array_mut().ok_or_else(|| shape("devices of a channel"))? {
                        match device.as_str() {
                            // a device that was not looked at stands there as the name of its object
                            Some(name) if self.has(name)? => {}
                            Some(_) => return Err(StoreError::Document(format!("{PROJECT_FILE}: a device is a text"))),
                            None => *device = Json::String(self.put(&device.to_string())?),
                        }
                    }
                }
                *channel = Json::String(self.put(&channel.to_string())?);
            }
        }
        self.put(&doc.to_string())
    }
}

// ------------------------------------------------------------------------------------------------ saving

/// The new content of a document.
pub enum Document<'a> {
    Project(Json),
    Node(&'a str),
}

/// A version that was saved, for whoever has to take it back.
#[must_use]
pub struct Saved {
    dir: PathBuf,
    /// `None`: the content was the same, so there is no new version.
    id: Option<i64>,
    pub revision: String,
}

impl Saved {
    pub fn is_new(&self) -> bool {
        self.id.is_some()
    }

    /// Take the version back, unless another one was made of it by now.
    pub fn undo(&self) -> Result<()> {
        let Some(id) = self.id else { return Ok(()) };
        let mut db = open(&file(&self.dir), true)?;
        let change = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if newest(&change)?.id != id {
            return Err(StoreError::Stale);
        }
        change.execute("DELETE FROM version WHERE id = ?1", [id])?;
        Ok(change.commit()?)
    }
}

/// Save new documents as one version; those not named stay as they are. All of it is in force and on the disk when this
/// returns, or nothing is. `on` is the version the change was made of: [`StoreError::Stale`] when it is no longer the newest.
pub fn save(dir: &Path, documents: Vec<Document<'_>>, on: Option<&Version>, note: &Note<'_>) -> Result<Saved> {
    if !is_there(dir) {
        move_in(dir)?;
    }
    let mut db = open(&file(dir), true)?;
    let change = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let before = newest(&change)?;
    if on.is_some_and(|on| on.id != before.id) {
        return Err(StoreError::Stale);
    }
    let objects = Objects(&change);
    let mut root = objects.root(&before.root)?;
    for document in documents {
        match document {
            Document::Project(doc) => root.project = Some(objects.put_project(doc)?),
            Document::Node(text) => root.node = Some(objects.put(text)?),
        }
    }
    let new = objects.put(&root.body())?;
    let revision = short(&new).to_string();
    if new == before.root {
        return Ok(Saved { dir: dir.into(), id: None, revision });
    }
    let id = add_version(&change, &new, note)?;
    if id % SLACK == 0 {
        forget_old(&change)?;
    }
    change.commit()?;
    Ok(Saved { dir: dir.into(), id: Some(id), revision })
}

fn add_version(db: &Connection, root: &str, note: &Note<'_>) -> Result<i64> {
    let time = Timestamp::now().rfc3339(Digits::Secs);
    let Actor { who, role, via } = note.actor;
    db.execute(
        "INSERT INTO version (time, who, role, via, action, target, root) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![time, who, role, via, note.action, note.target, root],
    )?;
    Ok(db.last_insert_rowid())
}

/// Drop the versions beyond [`KEEP`], and the objects that none of the others has.
fn forget_old(db: &Transaction<'_>) -> Result<()> {
    let gone = db.execute(
        "DELETE FROM version WHERE id <= (SELECT id FROM version ORDER BY id DESC LIMIT 1 OFFSET ?1)",
        [KEEP],
    )?;
    if gone == 0 {
        return Ok(());
    }
    // a channel and a project name others in their text; the tables of json_each are the lists in it
    db.execute_batch(
        "CREATE TEMP TABLE kept (name TEXT PRIMARY KEY) WITHOUT ROWID;
         INSERT OR IGNORE INTO kept SELECT root FROM version;
         INSERT OR IGNORE INTO kept SELECT value FROM object, json_each(object.body)
             WHERE object.name IN (SELECT root FROM version) AND value IS NOT NULL;
         CREATE TEMP TABLE channel (name TEXT PRIMARY KEY) WITHOUT ROWID;
         INSERT OR IGNORE INTO channel SELECT value FROM object, json_each(object.body, '$.channels')
             WHERE object.name IN (SELECT json_extract(body, '$.project') FROM object WHERE name IN (SELECT root FROM version));
         INSERT OR IGNORE INTO kept SELECT name FROM channel;
         INSERT OR IGNORE INTO kept SELECT value FROM object, json_each(object.body, '$.devices')
             WHERE object.name IN (SELECT name FROM channel);
         DELETE FROM object WHERE name NOT IN (SELECT name FROM kept);
         DROP TABLE kept; DROP TABLE channel;",
    )?;
    Ok(())
}

// ------------------------------------------------------------------------------------------------ the first version

/// Take `text` as the document `name` of `dir`, as `opentag-engine config import` does. It is only checked to be a document at
/// all: whoever calls this has checked that the node runs with it.
pub fn import(dir: &Path, name: &str, text: &str, actor: &Actor) -> Result<Saved> {
    let document = match name {
        PROJECT_FILE => Document::Project(project_from_text(text)?),
        NODE_FILE => Document::Node(text),
        _ => return Err(StoreError::Document(format!("{name} is neither {PROJECT_FILE} nor {NODE_FILE}"))),
    };
    save(dir, vec![document], None, &Note { actor, action: "config.import", target: name })
}

/// The user of the command line or of the engine when nobody with an account is behind a change.
pub fn system(via: &str) -> Actor {
    Actor { who: "opentag".into(), role: "admin".into(), via: via.into() }
}

/// Make the database of `dir` with the documents that are there as files (none is fine), and set the files aside as
/// `<name>.imported`. The names of the files that were taken in. Nothing is done when there is a database, except that a file that
/// a crash left in its place is set aside if it says what the database has.
///
/// The database gets its name when it is whole and was read back, so a crash leaves the files or the database in force and
/// never half of either.
pub fn move_in(dir: &Path) -> Result<Vec<&'static str>> {
    if is_there(dir) {
        let same = |name: &&str| match *name {
            PROJECT_FILE => file_text(dir, name).and_then(|text| project_from_text(&text)).ok() == project(dir).ok(),
            _ => file_text(dir, name).ok() == node_text(dir).ok(),
        };
        left_over(dir).into_iter().filter(same).for_each(|name| set_aside(dir, name));
        return Ok(Vec::new());
    }
    let read = |name| match file_text(dir, name) {
        Err(StoreError::NotFound) => Ok(None),
        text => text.map(Some),
    };
    let node = read(NODE_FILE)?;
    let project = read(PROJECT_FILE)?.map(|text| project_from_text(&text)).transpose()?;
    let documents = Documents { project, node };
    match make(dir, &documents, &Note { actor: &system("engine"), action: "config.move_in", target: "files" }) {
        Err(StoreError::Stale) => return Ok(Vec::new()), // another process did it in this moment
        made => made?,
    }
    let taken = [(PROJECT_FILE, documents.project.is_some()), (NODE_FILE, documents.node.is_some())];
    let taken: Vec<&str> = taken.into_iter().filter(|(_, is)| *is).map(|(name, _)| name).collect();
    for name in &taken {
        set_aside(dir, name);
    }
    Ok(taken)
}

fn set_aside(dir: &Path, name: &str) {
    let from = dir.join(name);
    let free = |to: &PathBuf| !to.exists();
    let names = std::iter::once(String::new()).chain((2..100).map(|n| format!(".{n}")));
    let to = names.map(|n| dir.join(format!("{name}{MOVED_IN}{n}"))).find(free);
    let to = to.unwrap_or_else(|| dir.join(format!("{name}{MOVED_IN}")));
    if let Err(e) = fs::rename(&from, &to) {
        tracing::warn!(file = %from.display(), error = %e, "config.file_not_set_aside");
    }
}

/// The files of the documents that are still beside the database, where nothing reads them.
pub fn left_over(dir: &Path) -> Vec<&'static str> {
    if !is_there(dir) {
        return Vec::new();
    }
    [PROJECT_FILE, NODE_FILE].into_iter().filter(|name| dir.join(name).exists()).collect()
}

/// A new database with `documents` as its first version.
pub fn make(dir: &Path, documents: &Documents, note: &Note<'_>) -> Result<()> {
    let io = |e: io::Error| StoreError::Io(e.to_string());
    fs::create_dir_all(dir).map_err(io)?;
    let new = dir.join(format!(".{DB_FILE}.{}.new", std::process::id()));
    let made = (|| {
        let _ = fs::remove_file(&new);
        // the mode and the owner first: SQLite keeps those of the file it is given, for its journal too
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let empty = options.open(&new).map_err(io)?;
        if let Some(owner) = owner_for(dir) {
            owner.give(&empty).map_err(io)?;
        }
        drop(empty);
        let mut db = Connection::open_with_flags(&new, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let first = db.transaction()?;
        first.execute_batch(&format!(
            "PRAGMA application_id = {APPLICATION};
             PRAGMA user_version = {FORMAT};
             CREATE TABLE object (name TEXT PRIMARY KEY, body TEXT NOT NULL) WITHOUT ROWID;
             CREATE TABLE version (id INTEGER PRIMARY KEY AUTOINCREMENT, time TEXT NOT NULL, who TEXT NOT NULL,
                 role TEXT NOT NULL, via TEXT NOT NULL, action TEXT NOT NULL, target TEXT NOT NULL, root TEXT NOT NULL);
             CREATE TABLE audited (version INTEGER NOT NULL);
             INSERT INTO audited VALUES (0);"
        ))?;
        let objects = Objects(&first);
        let root = Root {
            project: documents.project.clone().map(|doc| objects.put_project(doc)).transpose()?,
            node: documents.node.as_deref().map(|text| objects.put(text)).transpose()?,
        };
        let root = objects.put(&root.body())?;
        add_version(&first, &root, note)?;
        first.commit()?;
        drop(db);
        // what is in the file is what was given, before anything relies on it
        let db = open(&new, false)?;
        if Objects(&db).documents(&newest(&db)?.root)? != *documents {
            return Err(StoreError::Io("the documents were not kept as they are".into()));
        }
        drop(db);
        // not over one that another process has made in this moment
        fs::hard_link(&new, file(dir)).or_else(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => Err(StoreError::Stale),
            _ if file(dir).exists() => Err(StoreError::Stale),
            _ => fs::rename(&new, file(dir)).map_err(io), // a file system without links
        })?;
        if let Ok(folder) = fs::File::open(dir) {
            let _ = folder.sync_all(); // a no-op where a directory cannot be synced
        }
        Ok(())
    })();
    let _ = fs::remove_file(&new);
    made
}

/// Whose the database is when root makes it: who has the documents now, or else the folder.
fn owner_for(dir: &Path) -> Option<Owner> {
    let of = |path: &Path| Owner::of(path).filter(|owner| !owner.is_root());
    of(&dir.join(NODE_FILE)).or_else(|| of(&dir.join(PROJECT_FILE))).or_else(|| of(dir))
}

/// The versions that no running engine made, oldest first, which are not in the audit log yet.
pub fn not_audited(dir: &Path) -> Result<Vec<Version>> {
    if !is_there(dir) {
        return Ok(Vec::new());
    }
    let db = open(&file(dir), false)?;
    let sql = format!(
        "SELECT {COLUMNS} FROM version WHERE via IN ('cli', 'engine') AND id > (SELECT max(version) FROM audited) ORDER BY id"
    );
    let mut rows = db.prepare(&sql)?;
    let found = rows.query_map([], version_of)?;
    Ok(found.collect::<rusqlite::Result<_>>()?)
}

/// The versions up to `id` are in the audit log.
pub fn set_audited(dir: &Path, id: i64) -> Result<()> {
    open(&file(dir), true)?.execute("UPDATE audited SET version = ?1", [id])?;
    Ok(())
}

/// Go back to the newest version that is whole. The version it is, `None` when the newest one is.
pub fn repair(dir: &Path, actor: &Actor) -> Result<Option<Version>> {
    let mut db = open(&file(dir), true)?;
    let change = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let all: Vec<Version> = {
        let mut rows = change.prepare(&format!("SELECT {COLUMNS} FROM version ORDER BY id DESC"))?;
        let found = rows.query_map([], version_of)?;
        found.collect::<rusqlite::Result<_>>()?
    };
    let objects = Objects(&change);
    let whole = all.iter().find(|version| objects.documents(&version.root).is_ok());
    let whole = whole.ok_or_else(|| StoreError::Altered("no version in it is whole".into()))?.clone();
    if all.first().is_some_and(|newest| newest.id == whole.id) {
        return Ok(None);
    }
    add_version(&change, &whole.root, &Note { actor, action: "config.repair", target: &whole.id.to_string() })?;
    // an object that is not what it was must not stand in the way of the same content being saved again
    let bad: Vec<String> = {
        let mut rows = change.prepare("SELECT name, body FROM object")?;
        let found = rows.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        let found: Vec<(String, String)> = found.collect::<rusqlite::Result<_>>()?;
        found.into_iter().filter(|(name, body)| name_of(body) != *name).map(|(name, _)| name).collect()
    };
    for name in bad {
        change.execute("DELETE FROM object WHERE name = ?1", [name])?;
    }
    change.commit()?;
    Ok(Some(whole))
}

#[cfg(test)]
mod tests;
