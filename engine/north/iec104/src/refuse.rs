//! The control-direction ASDUs a master may send and this server **never** executes (ADR-0008, ADR-0017): the process
//! commands (single, double, regulating step, set points of the three kinds, bitstring, each with and without
//! CP56Time2a), clock synchronisation, test, reset process, delay acquisition, parameters and file transfer. Each is
//! answered with a negative confirmation (the request's own octets with cause 7 and the P/N bit, or cause 9 for a
//! deactivation, or cause 45 for any other cause) and goes nowhere else: the answer is built from the request, the
//! tag store and the drivers are not reached.
//!
//! Only the three the server answers (general interrogation, counter interrogation, read) are not here.

use opencap_iec104::asdu::cot;

/// `(type id, name)` of every control-direction type that is refused.
pub const REFUSED: [(u8, &str); 31] = [
    (45, "C_SC_NA_1"),
    (46, "C_DC_NA_1"),
    (47, "C_RC_NA_1"),
    (48, "C_SE_NA_1"),
    (49, "C_SE_NB_1"),
    (50, "C_SE_NC_1"),
    (51, "C_BO_NA_1"),
    (58, "C_SC_TA_1"),
    (59, "C_DC_TA_1"),
    (60, "C_RC_TA_1"),
    (61, "C_SE_TA_1"),
    (62, "C_SE_TB_1"),
    (63, "C_SE_TC_1"),
    (64, "C_BO_TA_1"),
    (103, "C_CS_NA_1"),
    (104, "C_TS_NA_1"),
    (105, "C_RP_NA_1"),
    (106, "C_CD_NA_1"),
    (107, "C_TS_TA_1"),
    (110, "P_ME_NA_1"),
    (111, "P_ME_NB_1"),
    (112, "P_ME_NC_1"),
    (113, "P_AC_NA_1"),
    (120, "F_FR_NA_1"),
    (121, "F_SR_NA_1"),
    (122, "F_SC_NA_1"),
    (123, "F_LS_NA_1"),
    (124, "F_AF_NA_1"),
    (125, "F_SG_NA_1"),
    (126, "F_DR_TA_1"),
    (127, "F_SC_NB_1"),
    // 52 to 57, 65 to 99, 108, 109, 114 to 119 and 128 up are reserved or private: unknown type (cause 44)
];

/// The name of a refused type; `None` for a type this server does not know at all (cause 44).
pub fn name(type_id: u8) -> Option<&'static str> {
    REFUSED.iter().find(|(id, _)| *id == type_id).map(|(_, n)| *n)
}

/// The cause of the negative answer to a request of a refused type: an activation is confirmed negatively, a
/// deactivation too, any other cause is not understood.
pub fn answer_cause(request_cause: u8) -> u8 {
    match request_cause {
        cot::ACTIVATION => cot::ACTIVATION_CON,
        cot::DEACTIVATION => cot::DEACTIVATION_CON,
        _ => cot::UNKNOWN_CAUSE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_standard_numbers() {
        assert_eq!(name(45), Some("C_SC_NA_1"));
        assert_eq!(name(50), Some("C_SE_NC_1"));
        assert_eq!(name(103), Some("C_CS_NA_1"));
        assert_eq!(name(105), Some("C_RP_NA_1"));
        assert_eq!(name(127), Some("F_SC_NB_1"));
        assert_eq!(REFUSED.len(), 31);
        for open in [0u8, 1, 13, 36, 52, 57, 65, 99, 100, 101, 102, 108, 109, 114, 119, 128, 200] {
            assert_eq!(name(open), None, "{open}");
        }
    }

    #[test]
    fn the_cause_of_the_answer() {
        assert_eq!(answer_cause(6), 7);
        assert_eq!(answer_cause(8), 9);
        for c in (0..=63).filter(|c| *c != 6 && *c != 8) {
            assert_eq!(answer_cause(c), 45, "{c}");
        }
    }
}
