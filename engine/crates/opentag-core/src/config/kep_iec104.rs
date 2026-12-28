//! The tag addresses of the KEPServerEX "IEC 60870-5-104 Client" driver, as opentag's `iec104` driver writes them (#215, D-777).
//!
//! The syntax is that of PTC's manual "IEC 60870-5-104 Client Driver", edition of 2025, pages 18 to 23:
//! `TYPEID.IOA.SUB-TYPE[.OPTIONAL...]` for a point and `Command.<what>` for the station. The common address is the device's
//! and not part of it, so the result has none either: it means the first of `common_addresses`.
//!
//! What has no counterpart is said and not guessed: a wrong guess would read another thing with good quality. Whatever sends
//! something to the station has none, on purpose (ADR-0017).

/// What becomes of one address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kep104 {
    /// opentag's address. `default_type` is always KEPServerEX's code of the type a tag with the type "Default" has there.
    Reads { address: String, default_type: i64 },
    /// A command, a set point or an interrogation on demand: opentag never sends it.
    Sends { default_type: i64 },
    /// A thing of the point that opentag does not read, in words.
    NotRead { what: &'static str, default_type: i64 },
    /// Not the syntax of the manual (it may be opentag's own).
    Unknown,
}

impl Kep104 {
    /// The type of a tag with the type "Default", when the address says it.
    pub fn default_type(&self) -> Option<i64> {
        match self {
            Kep104::Reads { default_type, .. }
            | Kep104::Sends { default_type }
            | Kep104::NotRead { default_type, .. } => Some(*default_type),
            Kep104::Unknown => None,
        }
    }

    /// Whether the tag is imported disabled: its address asks for something that opentag knows and does not read.
    pub fn disabled(&self) -> bool {
        matches!(self, Kep104::Sends { .. } | Kep104::NotRead { .. })
    }

    /// What the report says of a tag that kept its address, after its name.
    pub fn says(&self) -> String {
        match self {
            Kep104::Reads { address, .. } => format!("read as {address}"),
            Kep104::Sends { .. } => "imported disabled, because the address is a command to the station and opentag never sends one".into(),
            Kep104::NotRead { what, .. } => format!("imported disabled, because opentag does not read {what}"),
            Kep104::Unknown => "kept with the address as it is, because it has not the form of KEPServerEX's manual; it reads bad_config unless it is opentag's own form (47.1001, 1001.SP)".into(),
        }
    }
}

const BOOLEAN: i64 = 1;
const CHAR: i64 = 2;
const BYTE: i64 = 3;
const SHORT: i64 = 4;
const WORD: i64 = 5;
const LONG: i64 = 6;
const DWORD: i64 = 7;
const FLOAT: i64 = 8;
const DATE: i64 = 12;

/// The largest information object address (three octets).
const MAX_IOA: u32 = 16_777_215;

pub fn convert(kep: &str) -> Kep104 {
    let upper = kep.trim().to_ascii_uppercase();
    let parts: Vec<&str> = upper.split('.').collect();
    let (kind, rest) = (parts[0], &parts[1..]);
    if kind == "COMMAND" {
        return Kep104::Sends { default_type: BOOLEAN };
    }
    let ioa = rest
        .first()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|n| (1..=MAX_IOA).contains(n));
    let Some(ioa) = ioa else { return Kep104::Unknown };
    // the manual's table of the control types, page 21
    let control = match kind {
        "C_SC" => Some(BOOLEAN),
        "C_DC" | "C_RC" => Some(CHAR),
        "C_SE_NV" | "C_SE_FV" => Some(FLOAT),
        "C_SE_SV" => Some(SHORT),
        "C_BO" => Some(DWORD),
        _ => None,
    };
    if let Some(default_type) = control {
        return Kep104::Sends { default_type };
    }
    // the manual's table of the monitor types, page 18
    let (family, value_type) = match kind {
        "M_SP" => ("SP", BOOLEAN),
        "M_DP" => ("DP", CHAR),
        "M_ST" => ("ST", CHAR),
        "M_BO" => ("BO", DWORD),
        "M_ME_NV" => ("NA", FLOAT),
        "M_ME_SV" => ("NB", SHORT),
        "M_ME_FV" => ("NC", FLOAT),
        "M_IT" => ("IT", LONG),
        _ => return Kep104::Unknown,
    };
    let reads =
        |attribute: &str, default_type| Kep104::Reads { address: format!("{ioa}.{family}{attribute}"), default_type };
    let not_read = |what, default_type| Kep104::NotRead { what, default_type };
    let counter = family == "IT";
    // "Current..." is the same without KEPServerEX's buffer of events, which opentag has not; a counter has none
    match rest[1..] {
        ["CURRENTVALUE" | "CURRENTTIMESTAMP" | "CURRENTQUALITYDESC" | "CURRENTCOT", ..] if counter => Kep104::Unknown,
        ["VALUE" | "CURRENTVALUE"] => reads("", value_type),
        ["VALUE" | "CURRENTVALUE", bit] if family == "BO" && bit.parse::<u8>().is_ok_and(|b| b < 32) => {
            not_read("one bit of a bit string", BOOLEAN)
        }
        ["TIMESTAMP" | "CURRENTTIMESTAMP"] => reads(".TIME", DATE),
        // the octet of a counter has its sequence number in it, and the manual does not say whether KEPServerEX shows it
        ["QUALITYDESC"] if counter => not_read("the quality octet of a counter", BYTE),
        ["QUALITYDESC" | "CURRENTQUALITYDESC"] => reads(".FLAGS", BYTE),
        ["COT" | "CURRENTCOT"] => not_read("the cause of transmission", WORD),
        ["TRANSIENT" | "CURRENTTRANSIENT"] if family == "ST" => not_read("the transient bit", BOOLEAN),
        ["SQ"] if counter => not_read("the sequence number of a counter", CHAR),
        _ => Kep104::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reads(kep: &str) -> (String, i64) {
        match convert(kep) {
            Kep104::Reads { address, default_type } => (address, default_type),
            other => panic!("{kep}: {other:?}"),
        }
    }

    #[test]
    fn every_monitor_type_of_the_manual_has_its_family_and_its_type() {
        for (kep, address, code) in [
            ("M_SP.100.Value", "100.SP", BOOLEAN),
            ("M_DP.200.VALUE", "200.DP", CHAR),
            ("M_ST.3.Value", "3.ST", CHAR),
            ("M_BO.4.CurrentValue", "4.BO", DWORD),
            ("M_ME_NV.5.Value", "5.NA", FLOAT),
            ("M_ME_SV.6.Value", "6.NB", SHORT),
            ("m_me_fv.700.currentvalue", "700.NC", FLOAT),
            ("M_IT.800.VALUE", "800.IT", LONG),
            ("M_DP.200.TIMESTAMP", "200.DP.TIME", DATE),
            ("M_IT.800.TIMESTAMP", "800.IT.TIME", DATE),
            ("M_ME_FV.700.CURRENTQUALITYDESC", "700.NC.FLAGS", BYTE),
            ("M_SP.16777215.Value", "16777215.SP", BOOLEAN),
        ] {
            assert_eq!(reads(kep), (address.to_string(), code), "{kep}");
        }
    }

    #[test]
    fn nothing_that_sends_something_to_the_station_gets_an_address() {
        for kep in [
            "C_SC.2100.DIRECTVALUE",
            "C_SC.2100.SELECTEXECUTEVALUE.PERSISTENT.TIMESTAMP",
            "C_DC.1.Select",
            "C_RC.1.Deselect",
            "C_SE_NV.1.DirectValue",
            "C_SE_SV.1.DirectValue",
            "C_SE_FV.1.DirectValue",
            "C_BO.1.DirectValue",
            "Command.GI",
            "Command.ResetCounters",
            "Command.TimeSync",
        ] {
            assert!(matches!(convert(kep), Kep104::Sends { .. }), "{kep}");
        }
    }

    #[test]
    fn what_opentag_does_not_read_is_named_and_the_rest_is_not_guessed() {
        for kep in ["M_BO.4.Value.0", "M_DP.200.COT", "M_ST.3.Transient", "M_IT.800.SQ", "M_IT.800.QUALITYDESC"] {
            assert!(matches!(convert(kep), Kep104::NotRead { .. }), "{kep}");
        }
        for kep in [
            "47.1001",
            "47.1001.M_ME_NC_1",
            "M_SP.0.Value",
            "M_SP.16777216.Value",
            "M_SP.100",
            "M_SP.100.Value.3",
            "M_BO.4.Value.32",
            "M_SP.100.Transient",
            "M_IT.800.CurrentValue",
            "M_ME.5.Value",
            "M_SP.+5.Value",
            "",
        ] {
            assert_eq!(convert(kep), Kep104::Unknown, "{kep}");
        }
    }
}
