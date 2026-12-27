//! A write grant (RFC 0002 §4) exists only because a person made it: an engineer in `project.json`, or an admin through the route of
//! the grant (`config/grant_edit.rs`, D-757), which stores what was sent (§14.2: no wildcard grants, no grants created by an import).
//! No production code builds or sets a `TagWrite` or a `DeviceWrites`: the importers of the configuration API, the project editor, a
//! driver or a north plugin that did would be creating grants. The one place that parses them is `config/grants.rs` (serde), and the
//! one place that sets a field of that name is a test.

use opentag_testkit::guard::{self, Source};

#[test]
fn no_production_code_creates_a_write_grant() {
    let mut files: Vec<Source> = ["crates", "drivers", "north"].into_iter().flat_map(guard::sources_in).collect();
    assert!(files.iter().any(|f| f.name.ends_with("/config/kep_import.rs")), "the importers are not among them");
    // the schema itself
    files.retain(|f| f.name != "crates/opentag-core/src/config/grants.rs");
    // `writes: Some(write_service)` is the option of the API that carries the pipeline, not a grant
    files.iter_mut().for_each(|f| f.code = f.code.replace("writes: Some(write_service)", ""));
    guard::assert_never_named(
        &files,
        &["write: Some(", "writes: Some(", "TagWrite {", "DeviceWrites {", ".write = Some", ".writes = Some"],
        "a grant may only come from a person (RFC 0002 §14.2)",
    );
}
