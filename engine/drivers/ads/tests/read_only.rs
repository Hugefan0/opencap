//! The read-only guard (ADR-0008, ADR-0020, D-381, amended by D-497). ADS has Write, WriteControl and ReadWrite (also used
//! for symbol handles and the sum commands), which this driver must never send, and device notifications, of which it
//! sends exactly two: AddDeviceNotification (6) and DeleteDeviceNotification (7). They make and remove a subscription on
//! the router and change no variable of the PLC. Three layers:
//!
//! 1. the codec can encode only commands 1 (ReadDeviceInfo), 2 (Read), 4 (ReadState), 6 (AddDeviceNotification) and 7
//!    (DeleteDeviceNotification): the `Request` enum, the command ids and the frames it produces are checked, and so is
//!    what an AddDeviceNotification carries (the on-change mode, nothing that is a write);
//! 2. no source file names a write, a WriteControl, a ReadWrite, a symbol handle or a sum command, and the one place
//!    that writes to the socket is in `conn.rs`, once;
//! 3. the engine and driver tests count at the simulator and the independent peer what arrived (`tests/sim.rs`,
//!    `tests/push.rs`, `tests/peer.rs`, the engine's `ads_e2e.rs`): a command other than 1, 2, 4, 6 and 7 fails them.

use opentag_driver_ads::codec::{self, AmsAddr, NetId, Request};
use opentag_testkit::guard::{self, count, file, named_in, Source};

fn sources() -> Vec<Source> {
    guard::sources(env!("CARGO_MANIFEST_DIR"))
}

/// The commands that write, the index groups of the symbol handles and of the sum commands (0xF080 to 0xF086), and another way
/// to the socket than the one in `conn.rs`.
const FORBIDDEN: [&str; 20] = [
    "ReadWrite",
    "READ_WRITE",
    "WriteControl",
    "WRITE_CONTROL",
    "WriteCtrl",
    "Request::Write",
    "HNDBYNAME",
    "VALBYHND",
    "RELEASEHND",
    "SUMUP",
    "0xF003",
    "0xf003",
    "0xF005",
    "0xf005",
    "0xF006",
    "0xf006",
    "0xF08",
    "0xf08",
    ".write(",
    "write_vectored",
];

#[test]
fn no_source_names_a_write() {
    guard::assert_never_named(&sources(), &FORBIDDEN, "the ADS driver is read-only (ADR-0008)");
}

#[test]
fn the_socket_is_written_only_from_conn_rs_and_only_once() {
    let files = sources();
    assert_eq!(count(&files, "write_all("), [("conn.rs", 1)], "only conn.rs sends bytes, in one place");
    assert_eq!(named_in(&files, "connect_tcp"), ["conn.rs"], "only conn.rs has a socket");
    for name in ["TcpStream", "TcpSocket", "UdpSocket"] {
        assert!(named_in(&files, name).is_empty(), "{name}");
    }
    // and what it sends is an encoded request
    let conn = &file(&files, "conn.rs").code;
    assert!(conn.contains("write_all(&frame)") && conn.contains("encode_request("));
}

#[test]
fn the_request_enum_has_the_three_reads_and_the_two_notification_commands() {
    assert_eq!(
        file(&sources(), "codec.rs").variants("Request"),
        ["ReadDeviceInfo", "Read", "ReadState", "AddDeviceNotification", "DeleteDeviceNotification"],
        "a request that is not a read or one of the two notification commands was added to codec::Request"
    );
    assert_eq!(command_ids(), ALLOWED);
}

/// The command ids that can come out of the encoder.
fn command_ids() -> Vec<u16> {
    let files = sources();
    let arms = file(&files, "codec.rs").item("pub fn command_id").lines().filter_map(|l| l.split_once("=>"));
    arms.map(|(_, id)| id.trim().trim_end_matches(',').parse().expect("a number")).collect()
}

fn addr(port: u16) -> AmsAddr {
    AmsAddr { net_id: NetId([10, 0, 0, 1, 1, 1]), port }
}

const ALLOWED: [u16; 5] = [1, 2, 4, 6, 7];

#[test]
fn every_frame_the_encoder_makes_is_command_1_2_4_6_or_7() {
    let mut requests = vec![Request::ReadDeviceInfo, Request::ReadState];
    let mut x = 0x1234_5678u32;
    for _ in 0..2000 {
        // a small deterministic generator: any group, offset and length
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let (group, offset, length) = (x, x.rotate_left(11), x.rotate_left(22));
        requests.push(Request::Read { group, offset, length });
    }
    for edge in [0, 1, 0xF003, 0xF005, 0xF006, 0xF080, 0xF081, u32::MAX] {
        requests.push(Request::Read { group: edge, offset: edge, length: edge });
    }
    let mut y = 0x9E37_79B9u32;
    for _ in 0..2000 {
        y = y.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        requests.push(Request::AddDeviceNotification {
            group: y,
            offset: y.rotate_left(7),
            length: y.rotate_left(13),
            max_delay_ms: y.rotate_left(19),
            cycle_ms: y.rotate_left(25),
        });
        requests.push(Request::DeleteDeviceNotification { handle: y });
    }
    for r in requests {
        let frame = codec::encode_request(addr(851), addr(32905), 1, &r);
        let command = u16::from_le_bytes([frame[22], frame[23]]);
        assert!(ALLOWED.contains(&command), "{r:?} was encoded as command {command}");
        assert_eq!(command, r.command_id());
        let data_len = u32::from_le_bytes([frame[26], frame[27], frame[28], frame[29]]) as usize;
        assert_eq!(frame.len(), 38 + data_len);
        let want = match r {
            Request::Read { .. } => 12,
            Request::AddDeviceNotification { .. } => 40,
            Request::DeleteDeviceNotification { .. } => 4,
            _ => 0,
        };
        assert_eq!(data_len, want);
        // a client's request carries the request flag and no error
        assert_eq!(u16::from_le_bytes([frame[24], frame[25]]), 0x0004);
        assert_eq!(&frame[30..34], &[0, 0, 0, 0]);
        if let Request::AddDeviceNotification { .. } = r {
            // the transmission mode is "server on change" (4), and the 16 bytes at the end are reserved zeros: the
            // frame asks for a report of a place, it carries no value to put anywhere
            let data = &frame[38..];
            assert_eq!(u32::from_le_bytes([data[12], data[13], data[14], data[15]]), 4);
            assert!(data[24..].iter().all(|b| *b == 0));
        }
    }
}

#[test]
fn the_commands_that_can_change_a_plc_cannot_be_built() {
    // Write (3), WriteControl (5) and ReadWrite (9) are not among them, and neither is anything else (8 is what a device sends,
    // 10 and above are the other services of ADS)
    let ids = command_ids();
    for id in [3, 5, 8, 9, 10] {
        assert!(!ids.contains(&id), "the encoder can give command {id}");
    }
    // and no code outside the codec builds a frame
    assert_eq!(named_in(&sources(), "encode_request("), ["codec.rs", "conn.rs"]);
}
