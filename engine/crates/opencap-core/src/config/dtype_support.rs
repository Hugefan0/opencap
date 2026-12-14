//! Which driver reads which of the dtypes D-470 added (`int8`, `uint8`, `bcd16`, `bcd32`, `date`), for the code that
//! chooses a dtype without a driver at hand: the KEPServerEX importers.
//!
//! The drivers themselves decide per tag in `plan()` (a `bcd16` on an S7 bit is refused there); this table only says
//! whether a driver reads the type at *some* address. `opencap-drivers/tests/dtype_matrix.rs` plans a tag of each type
//! with every driver and fails when the table and a driver disagree.

use super::models::DType;

/// Whether `driver` reads tags of `dtype` at all. The ten older dtypes are not this table's business: `true`.
pub fn driver_reads(driver: &str, dtype: DType) -> bool {
    match dtype {
        // a byte in the device's memory, or a value that says its own type and is checked against the range
        DType::Int8 | DType::Uint8 => matches!(
            driver,
            "s7" | "ab_logix"
                | "opcua_client"
                | "ads"
                | "bacnet_ip"
                | "snmp"
                | "dnp3"
                | "iec104"
                | "enip"
                | "simulator"
        ),
        // the word-based protocols: BCD is a way to read a 16 or 32 bit word
        DType::Bcd16 | DType::Bcd32 => matches!(
            driver,
            "modbus_tcp"
                | "modbus_rtu"
                | "s7"
                | "ab_logix"
                | "ab_pccc"
                | "ab_df1"
                | "melsec_mc"
                | "omron_fins"
                | "simulator"
        ),
        // the protocols with a time type of their own
        DType::Date => matches!(driver, "s7" | "ab_logix" | "opcua_client" | "ads" | "dnp3" | "iec104" | "simulator"),
        _ => true,
    }
}

/// What an import says about a tag whose KEPServerEX type has no exact dtype on the target driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KepTypeNote {
    /// Char or Byte on a driver without 8-bit reads: imported as the 16-bit dtype, to be verified.
    Widened,
    /// BCD, LBCD or Date on a driver that does not read it: imported with its real dtype and `enabled: false`.
    NotRead,
}

/// The dtype of a KEPServerEX data type code (`servermain.TAG_DATA_TYPE`) for a device of `driver`, and what to report.
/// `None`: not a scalar type code opencap knows.
pub fn kep_code_dtype(code: i64, driver: &str) -> Option<(DType, Option<KepTypeNote>)> {
    let exact = |d: DType| (d, None);
    let or_widen =
        |d: DType, wide: DType| if driver_reads(driver, d) { (d, None) } else { (wide, Some(KepTypeNote::Widened)) };
    let or_disable = |d: DType| (d, (!driver_reads(driver, d)).then_some(KepTypeNote::NotRead));
    Some(match code {
        0 => exact(DType::String),
        1 => exact(DType::Bool),
        2 => or_widen(DType::Int8, DType::Int16),
        3 => or_widen(DType::Uint8, DType::Uint16),
        4 => exact(DType::Int16),
        5 => exact(DType::Uint16),
        6 => exact(DType::Int32),
        7 => exact(DType::Uint32),
        8 => exact(DType::Float32),
        9 => exact(DType::Float64),
        10 => or_disable(DType::Bcd16),
        11 => or_disable(DType::Bcd32),
        12 => or_disable(DType::Date),
        13 => exact(DType::Int64),
        14 => exact(DType::Uint64),
        _ => return None,
    })
}

/// The KEPServerEX name of a type code that can carry a note (`Char`, `Byte`, `BCD`, `LBCD`, `Date`).
pub fn kep_note_type_name(code: i64) -> &'static str {
    match code {
        2 => "Char",
        3 => "Byte",
        10 => "BCD",
        11 => "LBCD",
        12 => "Date",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kepserverex_type_maps_to_what_the_driver_reads() {
        use KepTypeNote::{NotRead, Widened};
        // S7 reads all five
        for (code, d) in
            [(2, DType::Int8), (3, DType::Uint8), (10, DType::Bcd16), (11, DType::Bcd32), (12, DType::Date)]
        {
            assert_eq!(kep_code_dtype(code, "s7"), Some((d, None)), "code {code}");
        }
        // Modbus has 16-bit registers: BCD and LBCD are read, Char and Byte widen, Date is kept but not read
        assert_eq!(kep_code_dtype(2, "modbus_tcp"), Some((DType::Int16, Some(Widened))));
        assert_eq!(kep_code_dtype(3, "modbus_tcp"), Some((DType::Uint16, Some(Widened))));
        assert_eq!(kep_code_dtype(10, "modbus_tcp"), Some((DType::Bcd16, None)));
        assert_eq!(kep_code_dtype(12, "modbus_tcp"), Some((DType::Date, Some(NotRead))));
        // OPC UA has no BCD
        assert_eq!(kep_code_dtype(11, "opcua_client"), Some((DType::Bcd32, Some(NotRead))));
        assert_eq!(kep_code_dtype(12, "opcua_client"), Some((DType::Date, None)));
        assert_eq!(kep_code_dtype(4, "anything"), Some((DType::Int16, None)));
        assert_eq!(kep_code_dtype(99, "s7"), None);
        assert_eq!(kep_code_dtype(-1, "s7"), None);
    }
}
