//! Read-only guard (ADR-0004 section 5, ADR-0008, CONTRIBUTING rule 1): the read path cannot build or send an MC write
//! or remote-control command. Mirrors the Python `check_read_only` tests. The write path (RFC 0002 phase 3, D-592) is one
//! module behind the `writes` feature with its own door on the connection; the checks below keep every write command out
//! of everything else, and the last two pin what that module may send.

use opencap_driver_melsec_mc::frame::{
    batch_read_words, check_read_only, read_cpu_model, request_command, READ_COMMANDS, WRITE_COMMANDS,
};
use opencap_driver_melsec_mc::McParams;

#[test]
fn every_buildable_request_is_a_read() {
    for plc_type in ["Q", "L", "QnA", "iQ-L", "iQ-R"] {
        let p = McParams { plc_type: plc_type.into(), ..McParams::default() };
        let frames =
            [batch_read_words(&p, 4, 0xA8, 0, 1), batch_read_words(&p, 4, 0x90, 16, 960), read_cpu_model(&p, 4)];
        for f in frames {
            let cmd = request_command(&f).expect("a 3E request");
            assert!(READ_COMMANDS.contains(&cmd), "{plc_type}: {cmd:?}");
            assert!(!WRITE_COMMANDS.contains(&cmd.0));
            assert_eq!(check_read_only(&f), None);
        }
    }
}

#[test]
fn a_write_or_control_frame_is_refused_for_every_subcommand() {
    let p = McParams::default();
    for cmd in WRITE_COMMANDS {
        for sub in [0x0000u16, 0x0001, 0x0002, 0x0003] {
            let mut f = read_cpu_model(&p, 4);
            f[11..13].copy_from_slice(&cmd.to_le_bytes());
            f[13..15].copy_from_slice(&sub.to_le_bytes());
            assert!(check_read_only(&f).is_some(), "{cmd:#06x}/{sub:#06x}");
        }
    }
    // device write, remote RUN, remote STOP are in the list
    for must in [0x1401u16, 0x1402, 0x1001, 0x1002] {
        assert!(WRITE_COMMANDS.contains(&must));
    }
}

#[test]
fn driver_sources_never_name_a_write_command() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "rs") {
            files += 1;
            // frame.rs names the codes once, in the refusal list; write.rs is the RFC 0002 write path, compiled only with
            // the `writes` feature (checked below)
            if path.file_name().is_some_and(|n| n == "frame.rs" || n == "write.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for needle in
                ["0x1401", "0x1402", "0x1001", "0x1002", "0x1003", "0x1005", "0x1006", "write_words", "batchwrite"]
            {
                assert!(!text.contains(needle), "{} mentions {needle:?}", path.display());
            }
        }
    }
    assert!(files >= 5);
}

/// The write path: one module, behind the feature, that sends only the batch write (1401, four subcommands), through its
/// own door; the door of the read path (`exchange`) refuses it.
#[test]
fn the_write_module_is_feature_gated_and_sends_only_the_batch_write() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let lib = std::fs::read_to_string(src.join("lib.rs")).unwrap().replace("\r\n", "\n");
    let at = lib.find("pub mod write;").expect("lib.rs declares the write module");
    assert!(
        lib[..at].trim_end().ends_with("#[cfg(feature = \"writes\")]"),
        "the write module must sit behind the writes feature"
    );
    let conn = std::fs::read_to_string(src.join("conn.rs")).unwrap().replace("\r\n", "\n");
    let door = conn.find("pub async fn exchange_write").expect("the write door");
    assert!(
        conn[..door].trim_end().ends_with("#[cfg(feature = \"writes\")]"),
        "the write door must sit behind the writes feature"
    );
    // the read door still has the read-only guard and no other way in
    let read_door = &conn[conn.find("pub async fn exchange(").unwrap()..door];
    assert!(read_door.contains("check_read_only(frame)"), "the read door lost its guard");
    let text = std::fs::read_to_string(src.join("write.rs")).unwrap().replace("\r\n", "\n");
    let code: String = text.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
    // the codes of every other write and control command are not named here
    for other in
        ["0x1402", "0x1403", "0x1406", "0x1001", "0x1002", "0x1003", "0x1005", "0x1006", "0x1630", "0x1631", "0x1617"]
    {
        assert!(!code.contains(other), "write.rs names {other}");
    }
    assert!(code.contains("0x1401"));
    assert!(code.contains("plan_write(frame.address()"), "a frame is built only from the approved frame's address");
    assert!(code.contains("exchange_write("), "writes go through the write door");
    assert!(!code.contains(".exchange("), "writes never use the read door");
}
