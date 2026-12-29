//! What the engine knows about each driver without building one: the table a new driver is added to.
//!
//! The drivers are crates of their own and this crate cannot see them, but a configuration is checked, imported and shown
//! without building a driver, also when this build was compiled without it. Everything that code has to know is one row of
//! [`DRIVERS`], and it asks the row ([`driver_info`]): **no code outside a driver's crate compares a driver's name.** A new
//! fact is a new column, with a value for every row, and not a `match` somewhere else.
//!
//! The tests of `opentag-drivers` hold every row against the driver itself: its planner, its catalogue entry and its row
//! cannot disagree.
//!
//! Which drivers may **write** is not a column, on purpose: [`WRITE_DRIVERS`](super::grants::WRITE_DRIVERS) is a gate of
//! its own that is opened for one driver at a time (RFC 0002, D-590).

use serde_json::{Map, Value as Json};

use super::models::DType;
use crate::pyfmt::py_repr_str;

/// How a driver reaches its device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    /// Over the network at `host:port`: port 0 cannot work.
    Network,
    /// Over the network, at an endpoint a parameter may name instead of `host:port`, so port 0 is no fault.
    NamedEndpoint,
    /// On a serial line, or over the network (to a gateway to one, or to the device itself): `params.transport` says which.
    Serial(SerialLink),
    /// Nothing to reach: the values are computed.
    Simulated,
}

/// The serial side of a driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SerialLink {
    /// The `params.transport` values it can run on, besides `unmapped`.
    pub transports: &'static [&'static str],
    /// The transport the system tags report for a device that sets none.
    pub unset_transport: &'static str,
    /// The parameters all devices of one line must agree on besides the line settings, each with its default.
    pub line_params: &'static [(&'static str, &'static str)],
    /// Port 0 is a fault unless `params.transport` is `serial` or `unmapped`. The drivers that had a serial line first take it.
    pub needs_port_on_network: bool,
}

/// The connections its devices take, and how many the other side has for us (D-776). Over UDP ([`DriverInfo::over_udp`]) there
/// are none to run out of. `check` warns with it; nothing is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connections {
    /// One for each device (one for each line, on a serial line). No limit is known that holds for every product.
    OnePerDevice,
    /// One for each device, and the maker names a limit.
    AtMost {
        most: u16,
        /// The parameter that says the device is of the kind the limit is about; `None`: all are.
        when: Option<&'static str>,
        /// What has the limit, as the subject of "takes 16".
        what: &'static str,
    },
}

/// How a driver's tags are arrays (D-471).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrays {
    /// The address may end in `[n]` or `[rows][cols]`, and the tag's `array` field means the same.
    Suffix,
    /// The tag's `array` field alone: a bracket in an address is the address's own business.
    Field,
    /// There are none. The text is why, and what to do instead (D-507); it follows "reads single values only: ", so it has no
    /// capital letter and no full stop.
    SingleValues(&'static str),
}

/// How KEPServerEX writes the dimensions of an array in an address of this protocol (D-508), with an example of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KepArrays {
    /// `400001 [10]`, `D100[2][5]`: every bracket at the end is a dimension, after a space or not.
    Attached(&'static str),
    /// `Tag[0] [2,3]`: a bracket in the address is an element, so the dimensions are the brackets after a space.
    Spaced(&'static str),
    /// A bracket is an element, and the length of the array is in no address. The text is what the import report says.
    Element(&'static str),
}

/// Whether a driver talks over UDP, where there is no connection to wait for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Udp {
    Never,
    Always,
    /// This parameter says `udp` or `tcp`; the second text is what it is when it is not set.
    Param(&'static str, &'static str),
}

/// One driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverInfo {
    /// The configuration's `driver:` name.
    pub name: &'static str,
    pub link: Link,
    pub udp: Udp,
    pub connections: Connections,
    /// The port a new device starts with; `None` when the protocol has no usual one.
    pub default_port: Option<u16>,
    pub arrays: Arrays,
    /// `None`: KEPServerEX has no such addresses for this driver.
    pub kep_arrays: Option<KepArrays>,
    /// The dtypes it reads besides those that every driver reads (D-470).
    pub dtypes: &'static [DType],
    /// The addresses are Modicon references (`400001`): the area digit says what a tag is, and the next number is the next
    /// register.
    pub modicon_addresses: bool,
    /// The parameters that set the byte and word order. The field check names them when a value reads right in another order.
    pub order_params: &'static [&'static str],
    /// The parameters that name a file of the computer: over the API they are not changed (D-772).
    pub file_params: &'static [&'static str],
    /// It has `nonnormal_float`, which by default reads a NaN, an infinity and a denormal number as 0.
    pub zeroes_nonnormal_floats: bool,
}

impl DriverInfo {
    /// `host:port` is where the driver connects with this `params.transport`, so a port of 0 cannot work.
    pub fn needs_port(&self, transport: Option<&str>) -> bool {
        match &self.link {
            Link::Network => true,
            Link::Serial(line) => line.needs_port_on_network && !matches!(transport, Some("serial" | "unmapped")),
            Link::NamedEndpoint | Link::Simulated => false,
        }
    }

    /// A device with these parameters is reached over UDP.
    pub fn over_udp(&self, params: &Map<String, Json>) -> bool {
        match self.udp {
            Udp::Never => false,
            Udp::Always => true,
            Udp::Param(key, unset) => {
                let value = params.get(key).and_then(Json::as_str).unwrap_or(unset);
                value.trim().eq_ignore_ascii_case("udp")
            }
        }
    }

    pub fn serial(&self) -> Option<&SerialLink> {
        match &self.link {
            Link::Serial(s) => Some(s),
            _ => None,
        }
    }

    /// Whether it reads tags of `dtype` at some address.
    pub fn reads(&self, dtype: DType) -> bool {
        every_driver_reads(dtype) || self.dtypes.contains(&dtype)
    }

    pub fn reads_arrays(&self) -> bool {
        !matches!(self.arrays, Arrays::SingleValues(_))
    }
}

/// The dtypes that need no column: a driver without them would not be one.
pub fn every_driver_reads(dtype: DType) -> bool {
    !ALL_FIVE.contains(&dtype)
}

const BYTES: &[DType] = &[DType::Int8, DType::Uint8];
const BYTES_AND_DATE: &[DType] = &[DType::Int8, DType::Uint8, DType::Date];
const BCD: &[DType] = &[DType::Bcd16, DType::Bcd32];
const ALL_FIVE: &[DType] = &[DType::Int8, DType::Uint8, DType::Bcd16, DType::Bcd32, DType::Date];

/// Every driver. The order is the one messages, the JSON Schemas and `--version` list the names in: add at the end.
pub const DRIVERS: [DriverInfo; 16] = [
    DriverInfo {
        name: "modbus_tcp",
        link: Link::Network,
        udp: Udp::Never,
        connections: Connections::OnePerDevice,
        default_port: Some(502),
        arrays: Arrays::Suffix,
        kep_arrays: Some(KepArrays::Attached("400001 [10]")),
        dtypes: BCD,
        modicon_addresses: true,
        order_params: &["first_word_low", "byte_order_big", "first_dword_low"],
        file_params: &[],
        zeroes_nonnormal_floats: true,
    },
    DriverInfo {
        name: "ab_logix",
        link: Link::Network,
        udp: Udp::Never,
        connections: Connections::AtMost {
            // Rockwell, Micro800 "communication protocol support": 16 EtherNet/IP server connections
            most: 16,
            when: Some("micro800"),
            what: "a Micro800",
        },
        default_port: Some(44_818),
        arrays: Arrays::Field,
        kep_arrays: Some(KepArrays::Spaced("Recipe [8], Grid[0] [2,3]")),
        dtypes: ALL_FIVE,
        modicon_addresses: false,
        order_params: &[],
        file_params: &[],
        zeroes_nonnormal_floats: false,
    },
    DriverInfo {
        name: "ab_pccc",
        link: Link::Network,
        udp: Udp::Never,
        connections: Connections::OnePerDevice,
        default_port: Some(44_818),
        arrays: Arrays::Field,
        kep_arrays: Some(KepArrays::Attached("N7:0 [10]")),
        dtypes: BCD,
        modicon_addresses: false,
        order_params: &[],
        file_params: &[],
        zeroes_nonnormal_floats: false,
    },
    DriverInfo {
        name: "s7",
        link: Link::Network,
        udp: Udp::Never,
        connections: Connections::OnePerDevice,
        default_port: Some(102),
        arrays: Arrays::Suffix,
        kep_arrays: Some(KepArrays::Attached("DB1.DBW0 [5]")),
        dtypes: ALL_FIVE,
        modicon_addresses: false,
        order_params: &["byte_order_big"],
        file_params: &[],
        zeroes_nonnormal_floats: true,
    },
    DriverInfo {
        name: "melsec_mc",
        link: Link::Network,
        udp: Udp::Param("protocol", "tcp"),
        connections: Connections::OnePerDevice,
        default_port: None,
        arrays: Arrays::Suffix,
        kep_arrays: Some(KepArrays::Attached("D100 [10]")),
        dtypes: BCD,
        modicon_addresses: false,
        order_params: &["first_word_low"],
        file_params: &[],
        zeroes_nonnormal_floats: true,
    },
    DriverInfo {
        name: "opcua_client",
        link: Link::NamedEndpoint,
        udp: Udp::Never,
        connections: Connections::OnePerDevice,
        default_port: Some(4840),
        arrays: Arrays::Field,
        kep_arrays: Some(KepArrays::Spaced("ns=2;s=Line1.Values [10]")),
        dtypes: BYTES_AND_DATE,
        modicon_addresses: false,
        order_params: &[],
        file_params: &[],
        zeroes_nonnormal_floats: false,
    },
    DriverInfo {
        name: "modbus_rtu",
        link: Link::Serial(SerialLink {
            transports: &["tcp", "serial"],
            unset_transport: "tcp",
            line_params: &[],
            needs_port_on_network: false,
        }),
        udp: Udp::Never,
        connections: Connections::OnePerDevice,
        default_port: None,
        arrays: Arrays::Suffix,
        kep_arrays: Some(KepArrays::Attached("400001 [10]")),
        dtypes: BCD,
        modicon_addresses: true,
        order_params: &["first_word_low", "byte_order_big", "first_dword_low"],
        file_params: &[],
        zeroes_nonnormal_floats: true,
    },
    DriverInfo {
        name: "ab_df1",
        link: Link::Serial(SerialLink {
            transports: &["tcp", "serial"],
            unset_transport: "unmapped",
            line_params: &[("error_check", "crc")],
            needs_port_on_network: false,
        }),
        udp: Udp::Never,
        connections: Connections::OnePerDevice,
        default_port: None,
        arrays: Arrays::Field,
        kep_arrays: Some(KepArrays::Attached("N7:0 [10]")),
        dtypes: BCD,
        modicon_addresses: false,
        order_params: &[],
        file_params: &[],
        zeroes_nonnormal_floats: false,
    },
    DriverInfo {
        name: "simulator",
        link: Link::Simulated,
        udp: Udp::Never,
        connections: Connections::OnePerDevice,
        default_port: None,
        arrays: Arrays::Field,
        kep_arrays: None,
        dtypes: ALL_FIVE,
        modicon_addresses: false,
        order_params: &[],
        file_params: &[],
        zeroes_nonnormal_floats: false,
    },
    DriverInfo {
        name: "omron_fins",
        link: Link::Network,
        udp: Udp::Param("transport", "udp"),
        connections: Connections::OnePerDevice,
        default_port: Some(9600),
        arrays: Arrays::Suffix,
        kep_arrays: Some(KepArrays::Attached("D100 [10]")),
        dtypes: BCD,
        modicon_addresses: false,
        order_params: &["first_word_low"],
        file_params: &[],
        zeroes_nonnormal_floats: false,
    },
    DriverInfo {
        name: "dnp3",
        link: Link::Serial(SerialLink {
            transports: &["tcp", "serial", "udp"],
            unset_transport: "tcp",
            line_params: &[],
            needs_port_on_network: true,
        }),
        udp: Udp::Param("transport", "tcp"),
        connections: Connections::OnePerDevice,
        default_port: Some(20_000),
        arrays: Arrays::SingleValues(
            "a DNP3 point is read by its own index and the protocol has no array of points; make one tag per point \
             (AI:0, AI:1, ...), or put the tags in a tag group",
        ),
        kep_arrays: None,
        dtypes: BYTES_AND_DATE,
        modicon_addresses: false,
        order_params: &[],
        file_params: &[],
        zeroes_nonnormal_floats: false,
    },
    DriverInfo {
        name: "bacnet_ip",
        link: Link::Network,
        udp: Udp::Always,
        connections: Connections::OnePerDevice,
        default_port: Some(47_808),
        arrays: Arrays::Field,
        kep_arrays: Some(KepArrays::Element(
            "a bracket in a BACnet address is an element index and the length of a BACnet array is in no KEPServerEX \
             address: add the tag by hand with array [n]",
        )),
        dtypes: BYTES,
        modicon_addresses: false,
        order_params: &[],
        file_params: &[],
        zeroes_nonnormal_floats: false,
    },
    DriverInfo {
        name: "snmp",
        link: Link::Network,
        udp: Udp::Always,
        connections: Connections::OnePerDevice,
        default_port: Some(161),
        arrays: Arrays::SingleValues(
            "an SNMP value is one OID, and a table is columns of different types; make one tag per OID (a table \
             cell is the column OID plus the row index)",
        ),
        kep_arrays: None,
        dtypes: BYTES,
        modicon_addresses: false,
        order_params: &[],
        file_params: &[],
        zeroes_nonnormal_floats: false,
    },
    DriverInfo {
        name: "ads",
        link: Link::Network,
        udp: Udp::Never,
        connections: Connections::AtMost {
            // Beckhoff/ADS issue 201: the router closes the first connection when the same address opens a second
            most: 1,
            when: None,
            what: "a TwinCAT router, from one address,",
        },
        default_port: Some(48_898),
        arrays: Arrays::Field,
        kep_arrays: Some(KepArrays::Spaced("MAIN.aValues [10]")),
        dtypes: BYTES_AND_DATE,
        modicon_addresses: false,
        order_params: &[],
        file_params: &[],
        zeroes_nonnormal_floats: false,
    },
    DriverInfo {
        name: "iec104",
        link: Link::Network,
        udp: Udp::Never,
        connections: Connections::OnePerDevice,
        default_port: Some(2404),
        arrays: Arrays::SingleValues(
            "an IEC 60870-5-104 point is one information object with its own address; make one tag per \
             information object address",
        ),
        kep_arrays: None,
        dtypes: BYTES_AND_DATE,
        modicon_addresses: false,
        order_params: &[],
        file_params: &["ca_file", "certificate", "private_key"],
        zeroes_nonnormal_floats: false,
    },
    DriverInfo {
        name: "enip",
        link: Link::Network,
        udp: Udp::Never,
        connections: Connections::OnePerDevice,
        default_port: Some(44_818),
        arrays: Arrays::SingleValues(
            "an EtherNet/IP tag is one value at a byte offset of an assembly or an attribute; make one tag per value \
             (asm:100+0, asm:100+2, ...)",
        ),
        kep_arrays: None,
        dtypes: BYTES,
        modicon_addresses: false,
        order_params: &[],
        file_params: &[],
        zeroes_nonnormal_floats: false,
    },
];

/// The names a configuration may use, in the order of [`DRIVERS`].
pub const KNOWN_DRIVERS: [&str; DRIVERS.len()] = {
    let mut names = [""; DRIVERS.len()];
    let mut i = 0;
    while i < names.len() {
        names[i] = DRIVERS[i].name;
        i += 1;
    }
    names
};

/// The row of `name`; `None` for a name that is no driver.
pub fn driver_info(name: &str) -> Option<&'static DriverInfo> {
    static ROWS: &[DriverInfo] = &DRIVERS;
    ROWS.iter().find(|d| d.name == name)
}

/// The refusal of a device whose `driver` is no driver.
pub fn driver_name_error(value: &str) -> String {
    let quoted: Vec<String> = KNOWN_DRIVERS.iter().map(|d| py_repr_str(d)).collect();
    let (last, head) = quoted.split_last().expect("non-empty");
    format!("driver: Input should be {} or {} (got {})", head.join(", "), last, py_repr_str(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_has_one_row() {
        for d in &DRIVERS {
            assert_eq!(DRIVERS.iter().filter(|o| o.name == d.name).count(), 1, "{}", d.name);
            assert_eq!(driver_info(d.name), Some(d));
        }
        assert_eq!(driver_info("nope"), None);
        assert_eq!(KNOWN_DRIVERS[0], "modbus_tcp");
        assert_eq!(KNOWN_DRIVERS.len(), DRIVERS.len());
    }

    #[test]
    fn the_rows_are_consistent() {
        for d in &DRIVERS {
            assert!(!d.dtypes.iter().any(|t| every_driver_reads(*t)), "{}: {:?} says it twice", d.name, d.dtypes);
            if let Arrays::SingleValues(advice) = d.arrays {
                assert_eq!(d.kep_arrays, None, "{} reads no arrays, so there is nothing to import", d.name);
                assert!(advice.contains("one tag per"), "{}: say what to do instead", d.name);
                assert!(!advice.ends_with('.'), "{}: the advice is part of a sentence", d.name);
            }
            if let Some(s) = d.serial() {
                assert!(s.transports.contains(&"serial"), "{}", d.name);
            }
        }
    }

    #[test]
    fn an_unknown_name_is_refused_with_the_names_there_are() {
        let e = driver_name_error("modbus");
        assert!(e.starts_with("driver: Input should be 'modbus_tcp', 'ab_logix',"), "{e}");
        let last = DRIVERS.last().unwrap().name;
        assert!(e.ends_with(&format!(" or '{last}' (got 'modbus')")), "{e}");
    }
}
