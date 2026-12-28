//! The read-only guard of the driver (ADR-0008, ADR-0017, D-341). The codec's own guard (`opentag-iec104/tests/read_only.rs`)
//! shows that only C_IC_NA_1, C_CI_NA_1 (FRZ = 0) and C_RD_NA_1 can be framed. Here: no driver source names a command,
//! a set-point, a clock synchronisation, a reset or a parameter ASDU, an address with a write prefix is refused, and the
//! one place that writes to the socket is `conn.rs`, once, with a frame the APCI encoder made.

use opentag_core::config::DType;
use opentag_driver_iec104::{parse_address, Reason};
use opentag_testkit::guard::{self, count, file, named_in, Source};

fn sources() -> Vec<Source> {
    guard::sources(env!("CARGO_MANIFEST_DIR"))
}

const FORBIDDEN: [&str; 30] = [
    "C_SC_",
    "C_DC_",
    "C_RC_",
    "C_SE_",
    "C_BO_",
    "C_CS_",
    "C_RP_",
    "C_TS_",
    "C_CD_",
    "P_ME_",
    "P_AC_",
    "F_FR_",
    "F_SR_",
    "F_SC_",
    "F_SG_",
    "F_AF_",
    "F_SC_NA",
    "CommandKind",
    "SetPoint",
    "Setpoint",
    "ClockSync",
    "ResetProcess",
    "Select",
    "Execute",
    ".write(",
    "write_vectored",
    "write_buf",
    "send_command",
    "DoubleCommand",
    "SingleCommand",
];

#[test]
fn no_source_names_a_command() {
    guard::assert_never_named(&sources(), &FORBIDDEN, "the IEC 104 driver is read-only (ADR-0008)");
}

#[test]
fn the_socket_is_written_only_from_conn_rs_and_only_once() {
    let files = sources();
    assert_eq!(count(&files, "write_all("), [("conn.rs", 1)], "only conn.rs sends bytes, in one place");
    assert_eq!(named_in(&files, "connect_tcp"), ["conn.rs"], "only conn.rs has a socket");
    for name in ["TcpStream", "TcpSocket", "UdpSocket", "connect_udp", "bind_udp", "open_stream"] {
        assert!(named_in(&files, name).is_empty(), "{name}");
    }
    assert_eq!(named_in(&files, "encode_i("), ["conn.rs"], "only conn.rs builds I frames");
}

#[test]
fn what_conn_rs_frames_comes_from_the_closed_request_type() {
    let files = sources();
    let c = &file(&files, "conn.rs").code;
    // every I frame carries `request.asdu()` of a `Request` constructor of the codec
    assert_eq!(c.matches("encode_i(").count(), 1, "one place frames ASDUs");
    assert!(c.contains("self.send_asdu(&request.asdu())"));
    for ctor in ["Request::station_interrogation(", "Request::counter_interrogation("] {
        assert!(c.contains(ctor), "{ctor}");
    }
    // the U frames are link control only
    for f in c.split("encode_u(").skip(1) {
        let f = f.split(')').next().unwrap_or("");
        assert!(
            [
                "UFunction::StartDtAct",
                "UFunction::StopDtAct",
                "UFunction::TestFrAct",
                "UFunction::TestFrCon",
                "UFunction::StopDtCon"
            ]
            .contains(&f.trim()),
            "unexpected U frame {f}"
        );
    }
}

#[test]
fn a_write_prefix_is_refused_at_address_check() {
    for prefix in ["write", "set", "select", "cmd", "command", "execute", "operate", "sync", "clock", "reset", "freeze"]
    {
        for body in ["1.100", "47.1001.NC", "5.0"] {
            let e = parse_address(&format!("{prefix}:{body}"), DType::Float32, 1).unwrap_err();
            assert_eq!(e.reason, Reason::Write, "{prefix}:{body}");
        }
    }
}
