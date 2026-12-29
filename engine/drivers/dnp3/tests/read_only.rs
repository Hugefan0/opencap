//! The read-only guard of the driver (ADR-0008, D-773). The driver has three transports and still one way out: every byte goes
//! through `wire.rs` with a link frame of `conn.rs`, and the user data of such a frame is a fragment of the codec's closed
//! `Request`, which can only read, confirm and enable unsolicited reporting.

use opentag_dnp3::app::{Classes, Request};
use opentag_testkit::guard::{self, count, file, named_in, Source};

fn sources() -> Vec<Source> {
    guard::sources(env!("CARGO_MANIFEST_DIR"))
}

const FORBIDDEN: [&str; 14] = [
    "Select",
    "Operate",
    "DirectOperate",
    "ControlRelay",
    "Crob",
    "CROB",
    "ColdRestart",
    "WarmRestart",
    "WriteTime",
    ".write(",
    "write_vectored",
    "write_buf",
    "send_command",
    "try_send_to",
];

#[test]
fn no_source_names_a_control() {
    guard::assert_never_named(&sources(), &FORBIDDEN, "the DNP3 master is read-only (ADR-0008)");
}

#[test]
fn only_wire_rs_has_a_socket_or_a_port_and_each_kind_is_written_once() {
    let files = sources();
    assert_eq!(count(&files, "write_all("), [("wire.rs", 1)], "one place writes to a stream");
    assert_eq!(count(&files, "send_to("), [("wire.rs", 1)], "one place sends datagrams");
    for name in ["connect_tcp", "bind_udp", "UdpSocket", "open_stream"] {
        assert_eq!(named_in(&files, name), ["wire.rs"], "only wire.rs has {name}");
    }
    // the other ways to a socket, D-781's helpers among them, are not used at all
    for name in ["TcpStream", "TcpSocket", "connect_udp"] {
        assert!(named_in(&files, name).is_empty(), "{name}");
    }
}

#[test]
fn what_goes_out_is_a_link_frame_with_a_fragment_of_the_closed_request_type() {
    let files = sources();
    assert_eq!(count(&files, "wire.send("), [("conn.rs", 1)], "one place hands frames to the wire");
    let conn = &file(&files, "conn.rs").code;
    assert_eq!(conn.matches("link::encode(").count(), 1, "one place builds link frames");
    assert_eq!(conn.matches("= segment(").count(), 1, "one place builds user data");
    assert!(conn.contains("= segment(&request.encode("), "and it is made of a `Request`");
    // closed: this does not compile when the codec can say more
    let classes = Classes { c1: true, c2: true, c3: true };
    for request in [Request::Read(vec![]), Request::Confirm { unsolicited: false }, Request::EnableUnsolicited(classes)]
    {
        let function = match &request {
            Request::Read(_) => 0x01,
            Request::Confirm { .. } => 0x00,
            Request::EnableUnsolicited(_) => 0x14,
        };
        assert_eq!(request.encode(0)[1], function);
    }
}
