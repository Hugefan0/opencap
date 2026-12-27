//! Read-only guard (ADR-0004 section 5, ADR-0008, CONTRIBUTING rule 1): the read path cannot build or send a write var,
//! PLC control, stop, download or upload PDU. The write path (RFC 0002 phase 3, D-758) is one module behind the `writes`
//! feature with its own door on the connection; the last test pins what that module may send.

use opentag_driver_s7::proto::{
    check_read_only, read_szl, read_szl_followup, read_var, setup_communication, ReadItem, REFUSED_JOB_FUNCTIONS,
    WL_BYTE,
};
use opentag_testkit::guard::{self, file};

#[test]
fn every_buildable_request_is_a_read() {
    let item = ReadItem { area: 0x84, db: 7, start: 100, word_len: WL_BYTE, count: 4 };
    let pdus = [
        setup_communication(1, 960),
        read_var(2, &[item]),
        read_var(3, &[item, item, item]),
        read_szl(4, 0x001C, 0),
        read_szl(5, 0x0424, 0),
        read_szl_followup(6, 1),
    ];
    for pdu in pdus {
        assert_eq!(check_read_only(&pdu), None);
        assert!(!REFUSED_JOB_FUNCTIONS.contains(&pdu[10]) || pdu[1] == 0x07);
    }
}

#[test]
fn write_var_plc_control_and_block_services_are_refused() {
    let item = ReadItem { area: 0x84, db: 7, start: 100, word_len: WL_BYTE, count: 4 };
    // write var (0x05), request download .. end upload (0x1A..0x1F), PLC control (0x28), stop (0x29)
    for f in REFUSED_JOB_FUNCTIONS {
        let mut pdu = read_var(1, &[item]);
        pdu[10] = f;
        let why = check_read_only(&pdu).unwrap_or_else(|| panic!("{f:#04x} passed the guard"));
        assert!(why.contains("refused"), "{why}");
    }
    assert!(
        REFUSED_JOB_FUNCTIONS.contains(&0x05)
            && REFUSED_JOB_FUNCTIONS.contains(&0x28)
            && REFUSED_JOB_FUNCTIONS.contains(&0x29)
    );
    // another USERDATA group (block functions, 3; cyclic data, 2; time functions, 7) or subfunction
    for group in [0x42u8, 0x43, 0x47, 0x41] {
        let mut pdu = read_szl(1, 0x001C, 0);
        pdu[15] = group;
        assert!(check_read_only(&pdu).is_some(), "{group:#04x}");
    }
    // something that is not an S7 job at all
    assert!(check_read_only(&[0u8; 20]).is_some());
    assert!(check_read_only(&[0x32, 0x01]).is_some());
}

/// PLC control, stop, and the block services: nothing in this driver names them, with or without the feature.
const NEVER: [&str; 6] = ["plc_control", "plc_stop", "download", "upload", "0x28", "0x29"];

#[test]
fn the_read_path_never_names_a_write() {
    let mut files = guard::read_path(env!("CARGO_MANIFEST_DIR"));
    // its door has the guard, and the door of the write path is not there
    assert!(file(&files, "conn.rs").item("pub async fn request(").contains("check_read_only(pdu)"));
    // proto.rs names the refused function codes once, in the refusal list; errors.rs is a table of error texts
    files.retain(|f| f.name != "proto.rs" && f.name != "errors.rs");
    let rule = "without the feature `writes` the S7 driver is read-only (ADR-0008)";
    guard::assert_never_named(&files, &["write_var", "build_write", "request_write", "as_writer"], rule);
    guard::assert_never_named(&files, &NEVER, rule);
}

/// The write path: one module, behind the feature, that sends only write var, through its own door; the door of the read
/// path (`request`) refuses it.
#[test]
fn the_write_module_is_feature_gated_and_sends_only_write_var() {
    let files = guard::write_path(env!("CARGO_MANIFEST_DIR"));
    assert_eq!(files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["write.rs"]);
    let rule = "the write module sends write var, through its own door";
    guard::assert_never_named(&files, &[".request(", "0x1A", "0x1B", "0x1D", "0x1E"], rule);
    guard::assert_never_named(&files, &NEVER, rule);
    let write = &file(&files, "write.rs").code;
    assert!(write.contains("FN_WRITE_VAR: u8 = 0x05"));
    assert!(write.contains("plan_write(frame.address()"), "a PDU is built only from the approved frame's address");
    assert!(write.contains("request_write("), "writes go through the write door");
}
