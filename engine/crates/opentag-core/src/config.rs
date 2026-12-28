//! Configuration: models, loader, topic naming.

pub mod alarm_edit;
pub mod alarms;
pub mod arrays;
pub mod audit;
pub mod browse;
pub mod cache;
mod change;
pub mod connection_edit;
pub mod derived;
mod derived_edit;
mod device_edit;
pub mod device_files;
pub mod device_limits;
pub mod diff;
pub mod dnp3_server;
pub mod drivers;
pub mod dtype_support;
mod file_dirs;
pub mod generate;
pub mod grant_edit;
pub mod grants;
pub mod group_edit;
pub mod groups;
pub mod history_tags;
pub mod iec104_server;
pub mod import_merge;
pub mod import_project;
pub mod import_stage;
pub mod init;
pub mod kep_arrays;
pub mod kep_csv;
pub mod kep_iec104;
pub mod kep_import;
pub mod kep_logger;
mod kep_medium;
pub mod list_edit;
pub mod loader;
pub mod logger;
pub mod logger_edit;
pub mod modbus_server;
pub mod models;
pub mod move_edit;
mod node_text;
pub mod opcua_edit;
pub mod outbox_layout;
pub mod outbox_sizing;
mod paths;
mod project_doc;
pub mod reader;
pub mod redundancy;
mod references;
pub mod restore;
pub mod roles;
pub mod scan_mode;
mod serialization;
pub mod settings_edit;
pub mod setup;
pub mod stations;
pub mod store;
pub mod stream_edit;
pub mod streams;
pub mod tag_edit;
pub mod timing;
pub mod ui_env;
pub mod writer;
pub mod writes;

pub use drivers::{driver_info, driver_name_error, DriverInfo, KNOWN_DRIVERS};
pub use loader::{is_v2, load_config, load_revision, read_config, ConfigError, LoadedConfig};
pub use models::*;
pub use paths::HostPort;
pub use roles::{Permission, Permissions, Role};
pub use scan_mode::ScanMode;
pub use serialization::SerializationMode;
pub use stations::{station_of, Right, Stations};

use unicode_normalization::UnicodeNormalization;

/// Version of the configuration schema (ADR-0003), `config_schema_version` in a support bundle.
pub const SCHEMA_VERSION: u32 = 1;

/// The documents of a configuration (ADR-0013), by the names they have in an export: the revision covers these.
pub const V2_FILES: [&str; 2] = [loader::PROJECT_FILE, loader::NODE_FILE];

/// The revision of a config directory, what `If-Match` of a change is compared with: that of the version in force in its
/// database ([`store`]), and the [`script_files`]. While the documents are files, the first 16 hex digits of SHA-256 over
/// them (`name NUL (0x01 bytes | 0x00) NUL` each, a missing file as 0x00), then the script files.
pub fn config_revision(dir: &std::path::Path) -> String {
    // read and hashed again only when something changed (D-655)
    let Ok(rev) = cache::revisions().get_or::<std::convert::Infallible>(dir, || Ok(revision_now(dir)));
    rev
}

/// The script files of a project (`scripts/**/*.js`, relative names with `/`, sorted): a stream's `shape.file` reads
/// one, so the revision covers them (a change to one is a pending change like an edit of `project.json`). At most 1000,
/// 8 levels deep.
pub fn script_files(dir: &std::path::Path) -> Vec<String> {
    fn walk(base: &std::path::Path, rel: &str, depth: usize, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(base.join(rel)) else { return };
        for e in rd.flatten() {
            if out.len() >= 1000 {
                return;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            let path = format!("{rel}/{name}");
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() && depth < 8 {
                walk(base, &path, depth + 1, out);
            } else if !t.is_dir() && name.ends_with(".js") {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, "scripts", 0, &mut out);
    out.sort();
    out
}

fn revision_now(dir: &std::path::Path) -> String {
    if store::is_there(dir) {
        // one that cannot be read has a revision that no change can name
        let current = store::current(dir).map_or_else(|_| "unreadable".into(), |v| v.revision().to_string());
        return with_scripts(dir, &current);
    }
    revision_of(dir, &read_files(dir))
}

/// What is in the files of [`V2_FILES`], while there is no database.
type Files = [std::io::Result<Vec<u8>>; 2];

fn read_files(dir: &std::path::Path) -> Files {
    V2_FILES.map(|name| std::fs::read(dir.join(name)))
}

/// The revision of `dir` with `files` in it.
fn revision_of(dir: &std::path::Path, files: &Files) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for (name, file) in V2_FILES.iter().zip(files) {
        add_file(&mut ctx, name, file.as_deref().ok());
    }
    // a project without script files has the revision it always had
    add_scripts(&mut ctx, dir, &script_files(dir));
    crate::text::hex(&ctx.finish().as_ref()[..8])
}

/// The revision of a project whose documents have the revision `documents`, with the script files that are there now.
pub(crate) fn with_scripts(dir: &std::path::Path, documents: &str) -> String {
    let scripts = script_files(dir);
    if scripts.is_empty() {
        return documents.to_string();
    }
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(documents.as_bytes());
    ctx.update(b"\0");
    add_scripts(&mut ctx, dir, &scripts);
    crate::text::hex(&ctx.finish().as_ref()[..8])
}

fn add_scripts(ctx: &mut ring::digest::Context, dir: &std::path::Path, names: &[String]) {
    for name in names {
        add_file(ctx, name, std::fs::read(dir.join(name)).ok().as_deref());
    }
}

fn add_file(ctx: &mut ring::digest::Context, name: &str, content: Option<&[u8]>) {
    ctx.update(name.as_bytes());
    ctx.update(b"\0");
    match content {
        Some(bytes) => {
            ctx.update(b"\x01");
            ctx.update(bytes);
        }
        None => ctx.update(b"\0"),
    }
    ctx.update(b"\0");
}

/// MQTT-safe topic level: lowercase ASCII, runs of anything but `[a-z0-9._-]` -> `_`
/// (NFKD, drop non-ASCII, lowercase, collapse, strip `_`). Never empty. Topics are made of it, so another rule would
/// move the topics that consumers subscribe to.
pub fn slug(s: &str) -> String {
    let ascii: String = s.nfkd().filter(char::is_ascii).collect::<String>().to_ascii_lowercase();
    let mut out = String::with_capacity(ascii.len());
    let mut in_run = false;
    for c in ascii.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-') {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push('_');
            in_run = true;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "_".into()
    } else {
        trimmed.into()
    }
}

/// `<prefix>/<slug(channel)>/<slug(device)>/data`; `prefix` is `mqtt.topic_prefix` of `node.yaml`
/// (default `opentag`, D-028), used verbatim.
pub fn default_topic(device: &Device, prefix: &str) -> String {
    format!("{prefix}/{}/{}/data", slug(&device.channel), slug(&device.name))
}

/// Device-id list for aggregate warnings: the first five, then `… (+N more)`.
pub fn ids_text(ids: &[String]) -> String {
    const LIMIT: usize = 5;
    let shown = ids.iter().take(LIMIT).cloned().collect::<Vec<_>>().join(", ");
    if ids.len() > LIMIT {
        format!("{shown}, … (+{} more)", ids.len() - LIMIT)
    } else {
        shown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_matches_python() {
        assert_eq!(slug("Site 001"), "site_001");
        assert_eq!(slug("E+H"), "e_h");
        assert_eq!(slug("8 PUMP"), "8_pump");
        assert_eq!(slug("  #+/  "), "_");
        assert_eq!(slug("Café Ünit"), "cafe_unit");
        assert_eq!(slug("$SYS"), "sys");
        assert_eq!(slug("a__b"), "a__b"); // '_' is kept, only other runs collapse
        assert_eq!(slug("a-.b"), "a-.b");
        assert_eq!(slug("x°y"), "xy"); // non-ASCII is dropped, not replaced
    }
}

#[cfg(test)]
mod revision_tests {
    use super::config_revision;

    #[test]
    fn the_revision_covers_the_project_and_the_node_file() {
        let dir = std::env::temp_dir().join(format!("opentag-rev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let none = config_revision(&dir);
        std::fs::write(dir.join("node.yaml"), "a: 1\n").unwrap();
        let node = config_revision(&dir);
        assert_ne!(node, none);
        std::fs::write(dir.join("project.json"), "").unwrap();
        assert_ne!(config_revision(&dir), node, "an empty file differs from a missing one");
        assert_eq!(config_revision(&dir), config_revision(&dir));
        std::fs::write(dir.join("devices.json"), "{}").unwrap();
        std::fs::write(dir.join("project.json"), "").unwrap();
        let with_old = config_revision(&dir);
        std::fs::remove_file(dir.join("devices.json")).unwrap();
        assert_eq!(config_revision(&dir), with_old, "an old file is not part of the revision");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
