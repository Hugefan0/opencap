//! The read-only guard (ADR-0008, ADR-0022, D-520). EtherNet/IP has services that write (Set_Attribute_Single 0x10,
//! Set_Attributes_All 0x02, Reset 0x05, Start 0x06, Stop 0x07, Apply_Attributes 0x0D, Multiple Service Packet 0x0A that can
//! carry any of them) and connected messaging (Forward_Open 0x54) that starts a cyclic exchange with the device. This driver
//! must send none of them. Three layers:
//!
//! 1. the codec can encode only four requests; the frames it produces carry encapsulation command 0x65, 0x66 or 0x6F and, in
//!    a SendRRData, CIP service 0x0E or 0x01 with a path and no request data: checked over thousands of paths;
//! 2. no source file names a write, a service other than the two reads, a connection, or a second way to reach the socket;
//! 3. the simulator and the engine's end-to-end test count at the device what arrived (`tests/sim.rs`, `enip_e2e.rs`):
//!    any service but 0x0E and 0x01 fails them.

use std::path::Path;

use opencap_driver_enip::codec::{self, command, service, Request, HEADER_LEN};

fn sources() -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).expect("src") {
        let path = entry.expect("entry").path();
        if path.extension().is_some_and(|e| e == "rs") {
            out.push((
                path.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read_to_string(&path).unwrap(),
            ));
        }
    }
    assert!(out.len() >= 6, "the driver's sources were not found");
    out
}

/// The code of a source file: comments and strings blanked, so prose about Set_Attribute does not trip the guard and a
/// forbidden call hidden in a string is not mistaken for text. Everything from `#[cfg(test)]` on is dropped.
fn code(src: &str) -> String {
    let src = src.split("#[cfg(test)]").next().unwrap_or(src);
    let mut out = String::with_capacity(src.len());
    let mut chars = src.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '/' if chars.peek() == Some(&'/') => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '"' => {
                out.push('"');
                while let Some(n) = chars.next() {
                    match n {
                        '\\' => {
                            chars.next();
                        }
                        '"' => break,
                        _ => {}
                    }
                }
                out.push('"');
            }
            c => out.push(c),
        }
    }
    out
}

const FORBIDDEN: [&str; 16] = [
    "set_attribute",
    "setattribute",
    "set_attributes",
    "forward_open",
    "forwardopen",
    "multiple_service",
    "multipleservice",
    "apply_attributes",
    "unconnected_send",
    "send_unit_data",
    "sendunitdata",
    ".write(",
    "write_vectored",
    "start_service",
    "reset_service",
    "restore",
];

#[test]
fn no_source_names_a_write_a_connection_or_another_service() {
    for (name, src) in sources() {
        let text = code(&src).to_ascii_lowercase();
        for forbidden in FORBIDDEN {
            assert!(!text.contains(forbidden), "{name} names `{forbidden}`: the EtherNet/IP driver is read-only");
        }
    }
}

#[test]
fn the_socket_is_written_only_from_conn_rs_and_only_once() {
    let mut found = Vec::new();
    for (name, src) in sources() {
        let n = code(&src).matches("write_all(").count();
        if n > 0 {
            found.push((name, n));
        }
    }
    assert_eq!(found, [("conn.rs".to_string(), 1)], "only conn.rs sends bytes, in one place");
    let (_, conn) = sources().into_iter().find(|(n, _)| n == "conn.rs").unwrap();
    assert!(code(&conn).contains("write_all(frame)") && code(&conn).contains("encode_request("));
    for (name, src) in sources() {
        if name != "conn.rs" {
            assert!(!code(&src).contains("TcpStream"), "{name} uses a socket directly");
        }
    }
}

#[test]
fn the_request_enum_has_the_two_reads_and_the_session() {
    let (_, codec_src) = sources().into_iter().find(|(n, _)| n == "codec.rs").unwrap();
    let text = code(&codec_src);
    let start = text.find("pub enum Request {").expect("the Request enum");
    let body = &text[start..];
    let body = &body[..body.find("\n}").expect("end of the enum")];
    let variants: Vec<String> = body
        .lines()
        .skip(1)
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.trim_end_matches(',').split(['{', ' ']).next().unwrap().to_string())
        .collect();
    assert_eq!(
        variants,
        ["RegisterSession", "UnregisterSession", "GetAttributeSingle", "GetAttributesAll"],
        "a request that is not a session or a read was added to codec::Request"
    );
    assert_eq!(command::ALL, [0x65, 0x66, 0x6F]);
    assert_eq!(service::ALL, [0x01, 0x0E]);
}

/// The service constants are the two reads and nothing else (a new constant would be a new service).
#[test]
fn codec_defines_no_other_service_constant() {
    let (_, codec_src) = sources().into_iter().find(|(n, _)| n == "codec.rs").unwrap();
    let text = code(&codec_src);
    let start = text.find("pub mod service {").expect("the service module");
    let body = &text[start..text[start..].find("\n}").map(|i| start + i).expect("end")];
    let consts: Vec<&str> = body.lines().map(str::trim).filter(|l| l.starts_with("pub const")).collect();
    assert_eq!(consts.len(), 4, "{consts:?}"); // two services, ALL, REPLY_BIT
}

fn frames() -> Vec<(Request, Vec<u8>)> {
    let mut requests = vec![Request::RegisterSession, Request::UnregisterSession { session: 7 }];
    let mut x = 0x1234_5678u32;
    for _ in 0..4000 {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let (class, instance, attribute) = (x as u16, x.rotate_left(9), x.rotate_left(21) as u16);
        requests.push(Request::GetAttributeSingle { session: x, class, instance, attribute });
        requests.push(Request::GetAttributesAll { session: x, class, instance });
    }
    // the numbers where the path changes size
    for n in [0u32, 1, 0xFF, 0x100, 0xFFFF, 0x1_0000, u32::MAX] {
        requests.push(Request::GetAttributeSingle { session: 1, class: n as u16, instance: n, attribute: n as u16 });
        requests.push(Request::GetAttributesAll { session: 1, class: n as u16, instance: n });
    }
    requests.into_iter().map(|r| (r, codec::encode_request(&r, [0; 8]))).collect()
}

#[test]
fn every_frame_the_encoder_makes_is_a_session_command_or_one_of_two_read_services_without_data() {
    for (r, f) in frames() {
        let cmd = u16::from_le_bytes([f[0], f[1]]);
        assert!(command::ALL.contains(&cmd), "{r:?} was encoded as command {cmd:#x}");
        let len = usize::from(u16::from_le_bytes([f[2], f[3]]));
        assert_eq!(f.len(), HEADER_LEN + len, "{r:?}");
        match r {
            Request::RegisterSession => assert_eq!((cmd, len), (0x65, 4)),
            Request::UnregisterSession { .. } => assert_eq!((cmd, len), (0x66, 0)),
            Request::GetAttributeSingle { .. } | Request::GetAttributesAll { .. } => {
                assert_eq!(cmd, 0x6F);
                // interface handle, timeout, item count (2), null address item, unconnected data item
                let p = &f[HEADER_LEN..];
                assert_eq!(&p[6..8], [2, 0]);
                assert_eq!(&p[8..12], [0, 0, 0, 0], "the first item is the null address");
                assert_eq!(&p[12..14], [0xB2, 0x00], "the second item is unconnected data");
                let item_len = usize::from(u16::from_le_bytes([p[14], p[15]]));
                let msg = &p[16..];
                assert_eq!(msg.len(), item_len);
                let want = if matches!(r, Request::GetAttributeSingle { .. }) { 0x0E } else { 0x01 };
                assert_eq!(msg[0], want, "{r:?}");
                assert!(service::ALL.contains(&msg[0]));
                // service, path size in words, the path, and nothing after it: a read carries no data to the device
                let path_bytes = usize::from(msg[1]) * 2;
                assert_eq!(msg.len(), 2 + path_bytes, "{r:?} has bytes after its path");
                assert!(
                    msg[2..]
                        .chunks(2)
                        .all(|c| matches!(c[0], 0x20 | 0x21 | 0x24 | 0x25 | 0x26 | 0x30 | 0x31) || c.len() == 2),
                    "{r:?}"
                );
            }
        }
    }
}

#[test]
fn the_services_that_write_or_connect_never_appear_as_the_service_byte() {
    // the services a device offers that change it or open a connection
    let writes =
        [0x02u8, 0x04, 0x05, 0x06, 0x07, 0x09, 0x0A, 0x0D, 0x10, 0x11, 0x4B, 0x4C, 0x4D, 0x4E, 0x52, 0x54, 0x4F];
    for (r, f) in frames() {
        if matches!(r, Request::GetAttributeSingle { .. } | Request::GetAttributesAll { .. }) {
            let service_byte = f[HEADER_LEN + 16];
            assert!(!writes.contains(&service_byte), "{r:?}: service {service_byte:#x}");
        }
    }
}
