//! ADR-0008: what gives the values of a node to other systems cannot reach a PLC. A client that sends a write is refused by the
//! code of its protocol, and the tests of each server show that. The OPC UA server can hand one to the engine, which has the write
//! pipeline (RFC 0002 phase 2, D-821). This shows that the code in `north/` could do no more: no crate there,
//! and not `opentag-north` that they share, is built with a driver, the serial ports or libplctag, can switch the feature
//! `writes` on, or names what writes to the tag store or to a device. A new crate in `north/` is held to it from its first day.

use opentag_testkit::guard::{self, file, Packages};

fn north(packages: &Packages) -> Vec<&str> {
    let mut crates = packages.in_folder("north");
    assert!(crates.len() >= 8, "{crates:?}");
    crates.push("opentag-north");
    crates
}

#[test]
fn no_driver_serial_or_ffi_crate_is_in_the_build_of_a_north_crate() {
    let packages = Packages::read();
    for name in north(&packages) {
        let parts = packages.built_from(name);
        assert!(parts.contains("opentag-core"), "{name}: the walk went nowhere: {parts:?}");
        // the drivers and their table, and the test tools, which simulate PLCs and have a driver's codecs
        let mut found = parts;
        found.retain(|part| {
            part.starts_with("opentag-driver")
                || ["opentag-plctag-sys", "opentag-serial", "opentag-ab-server", "opentag-testkit"].contains(part)
        });
        assert!(
            found.is_empty(),
            "{name} must not be built with {found:?} (ADR-0008); a test may, as a dev-dependency"
        );
    }
}

/// The features there are, each with what it switches on. One that is not here fails the test, so that somebody looks at it
/// first: it must not switch a write path on. `odbc` links the system's ODBC driver manager for a destination of the data logger.
const FEATURES: [(&str, &str, &[&str]); 1] = [("opentag-datalogger", "odbc", &["dep:odbc-api"])];

#[test]
fn no_north_crate_can_switch_a_write_path_on() {
    let packages = Packages::read();
    for name in north(&packages) {
        assert!(!packages.asks_for(name).contains("writes"), "{name} asks for the feature `writes` (ADR-0008)");
        for (feature, on) in packages.features(name) {
            assert!(FEATURES.contains(&(name, feature, &on[..])), "{name}: is `{feature} = {on:?}` a way to write?");
        }
    }
}

#[test]
fn the_sources_name_nothing_with_which_a_tag_or_a_device_could_be_written() {
    let mut files = guard::sources(env!("CARGO_MANIFEST_DIR"));
    files.extend(guard::sources_in("north"));
    guard::assert_never_named(
        &files,
        &[
            "opentag_core::driver",
            "opentag_core::push",
            "opentag_core::writes",
            "driver::",
            "push::",
            "writes::",
            "grants::",
            "PushSink",
            "WriteService",
            "DemandReader",
            "opentag_driver",
            "opentag_plctag",
            "plc_tag",
            "opentag_serial",
        ],
        "what is in north/ reaches no PLC (ADR-0008)",
    );
    // The value of a derived tag is computed here and put into the store, as the value of a tag that no device has (RFC 0006
    // section 9). Everything else reads the store.
    files.retain(|f| f.name != "north/streams/src/derived.rs");
    for f in &mut files {
        f.code = f.code.replace("TagStoreReader", "").replace("METRICS.registry.register(", "");
    }
    guard::assert_never_named(
        &files,
        &["TagStore", "DeviceWriter", "update_indexed", "expire_indexed", ".register(", ".unregister("],
        "what is in north/ reads the tag store and does not write to it (ADR-0008)",
    );
}

/// What `opentag_north::server` gives the servers (Modbus TCP, IEC 60870-5-104, DNP3).
#[test]
fn the_only_thing_a_server_can_ask_for_is_one_value_by_name() {
    let files = guard::sources(env!("CARGO_MANIFEST_DIR"));
    let source = file(&files, "server.rs").item("pub trait TagSource");
    assert_eq!(source.matches("fn ").count(), 1, "{source}");
    assert!(source.contains("fn get(&self"), "{source}");
}
