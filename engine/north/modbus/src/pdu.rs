//! One Modbus request PDU to one response PDU. Pure: the values come from a [`TagSource`], nothing is written anywhere.
//!
//! Functions answered: 01 read coils, 02 read discrete inputs, 03 read holding registers, 04 read input registers.
//! Everything else, the writes 05, 06, 15, 16, 22 and 23 included, is exception 01.

use opencap_core::config::modbus_server::{ModbusTable, OnBadQuality};
use opencap_core::store::TagStoreReader;
use opencap_core::value::TagValue;

use crate::map::{encode, encode_bit, overlapping, Tables};

pub const ILLEGAL_FUNCTION: u8 = 0x01;
pub const ILLEGAL_DATA_ADDRESS: u8 = 0x02;
pub const ILLEGAL_DATA_VALUE: u8 = 0x03;
pub const SERVER_DEVICE_FAILURE: u8 = 0x04;
/// "Gateway target device failed to respond": the answer to a unit id this server does not serve.
pub const GATEWAY_TARGET_FAILED: u8 = 0x0B;

pub const MAX_REGISTERS: u16 = 125;
pub const MAX_BITS: u16 = 2000;

/// Where a read gets a tag's value.
pub trait TagSource: Send + Sync {
    fn get(&self, device: &str, tag: &str) -> Option<TagValue>;
}

impl TagSource for TagStoreReader {
    fn get(&self, device: &str, tag: &str) -> Option<TagValue> {
        TagStoreReader::get(self, device, tag)
    }
}

/// The name of an exception code, for the status.
pub fn exception_name(code: u8) -> &'static str {
    match code {
        ILLEGAL_FUNCTION => "illegal function",
        ILLEGAL_DATA_ADDRESS => "illegal data address",
        ILLEGAL_DATA_VALUE => "illegal data value",
        SERVER_DEVICE_FAILURE => "server device failure",
        GATEWAY_TARGET_FAILED => "gateway target device failed to respond",
        _ => "other",
    }
}

/// Function codes that ask to change something: write single and multiple coils and registers, write file record, mask
/// write and read/write multiple registers. A request with one of them is refused (exception 01) and counted as a command
/// that was refused; any other function code that is not 01 to 04 is refused too, but is not counted as a command.
pub fn is_write_function(function: u8) -> bool {
    matches!(function, 0x05 | 0x06 | 0x0F | 0x10 | 0x15 | 0x16 | 0x17)
}

pub fn exception(function: u8, code: u8) -> Vec<u8> {
    vec![function | 0x80, code]
}

#[derive(Debug, Clone)]
pub struct Handler {
    pub tables: Tables,
    pub on_bad_quality: OnBadQuality,
    pub fill_gaps: bool,
}

impl Handler {
    pub fn respond(&self, src: &dyn TagSource, pdu: &[u8]) -> Vec<u8> {
        let Some((&function, data)) = pdu.split_first() else {
            return exception(0, ILLEGAL_FUNCTION);
        };
        let table = match function {
            0x01 => ModbusTable::Coils,
            0x02 => ModbusTable::Discrete,
            0x03 => ModbusTable::Holding,
            0x04 => ModbusTable::Input,
            _ => return exception(function, ILLEGAL_FUNCTION),
        };
        if data.len() != 4 {
            return exception(function, ILLEGAL_DATA_VALUE);
        }
        let start = u32::from(u16::from_be_bytes([data[0], data[1]]));
        let qty = u16::from_be_bytes([data[2], data[3]]);
        let limit = if table.is_bits() { MAX_BITS } else { MAX_REGISTERS };
        if qty == 0 || qty > limit {
            return exception(function, ILLEGAL_DATA_VALUE);
        }
        let end = start + u32::from(qty) - 1;
        if end > 65535 {
            return exception(function, ILLEGAL_DATA_ADDRESS);
        }
        let result = if table.is_bits() {
            self.read_bits(src, table, start, end).map(|bits| pack_bits(&bits))
        } else {
            self.read_words(src, table, start, end).map(|words| words.iter().flat_map(|w| w.to_be_bytes()).collect())
        };
        match result {
            Ok(bytes) => {
                let mut out = Vec::with_capacity(2 + bytes.len());
                out.push(function);
                out.push(bytes.len() as u8);
                out.extend(bytes);
                out
            }
            Err(code) => exception(function, code),
        }
    }

    /// Exception 02 when the range holds no tag at all, or a gap and `fill_gaps` is off.
    fn check_coverage(&self, table: &[crate::map::Resolved], start: u32, end: u32) -> Result<(), u8> {
        let mut next = start;
        let mut any = false;
        for r in overlapping(table, start, end) {
            any = true;
            if r.address > next && !self.fill_gaps {
                return Err(ILLEGAL_DATA_ADDRESS);
            }
            next = next.max(r.last() + 1);
        }
        if !any || (next <= end && !self.fill_gaps) {
            return Err(ILLEGAL_DATA_ADDRESS);
        }
        Ok(())
    }

    fn read_words(&self, src: &dyn TagSource, table: ModbusTable, start: u32, end: u32) -> Result<Vec<u16>, u8> {
        let entries = self.tables.table(table);
        self.check_coverage(entries, start, end)?;
        let mut out = vec![0u16; (end - start + 1) as usize];
        for r in overlapping(entries, start, end) {
            let words = src.get(&r.device, &r.tag).and_then(|tv| encode(r.kind, r.word_order, &tv));
            let Some(words) = words else {
                match self.on_bad_quality {
                    OnBadQuality::Exception => return Err(SERVER_DEVICE_FAILURE),
                    OnBadQuality::Zero => continue,
                }
            };
            for (i, w) in words.iter().enumerate() {
                let a = r.address + i as u32;
                if (start..=end).contains(&a) {
                    out[(a - start) as usize] = *w;
                }
            }
        }
        Ok(out)
    }

    fn read_bits(&self, src: &dyn TagSource, table: ModbusTable, start: u32, end: u32) -> Result<Vec<bool>, u8> {
        let entries = self.tables.table(table);
        self.check_coverage(entries, start, end)?;
        let mut out = vec![false; (end - start + 1) as usize];
        for r in overlapping(entries, start, end) {
            match src.get(&r.device, &r.tag).and_then(|tv| encode_bit(&tv)) {
                Some(b) => out[(r.address - start) as usize] = b,
                None => match self.on_bad_quality {
                    OnBadQuality::Exception => return Err(SERVER_DEVICE_FAILURE),
                    OnBadQuality::Zero => {}
                },
            }
        }
        Ok(out)
    }
}

/// Bit 0 of the first byte is the first coil.
fn pack_bits(bits: &[bool]) -> Vec<u8> {
    let mut out = vec![0u8; bits.len().div_ceil(8)];
    for (i, b) in bits.iter().enumerate() {
        if *b {
            out[i / 8] |= 1 << (i % 8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use opencap_core::config::modbus_server::{ModbusType, WordOrder};
    use opencap_core::value::{now_utc, Quality, Value};

    use super::*;
    use crate::map::Resolved;

    struct Src(HashMap<String, TagValue>);
    impl TagSource for Src {
        fn get(&self, device: &str, tag: &str) -> Option<TagValue> {
            self.0.get(&format!("{device}/{tag}")).cloned()
        }
    }
    fn good(v: Value) -> TagValue {
        TagValue::new(Some(v), Quality::Good, Some(now_utc()))
    }
    fn r(table: ModbusTable, address: u32, kind: ModbusType, order: WordOrder, tag: &str) -> Resolved {
        Resolved { table, address, kind, word_order: order, device: "D".into(), tag: tag.into() }
    }
    fn handler(entries: Vec<Resolved>, on_bad: OnBadQuality, fill: bool) -> Handler {
        let mut entries = entries;
        entries.sort_by_key(|e| e.address);
        let mut t = crate::map::Tables::default();
        for e in entries {
            t.push_for_test(e);
        }
        Handler { tables: t, on_bad_quality: on_bad, fill_gaps: fill }
    }
    fn src(items: &[(&str, TagValue)]) -> Src {
        Src(items.iter().map(|(k, v)| (format!("D/{k}"), v.clone())).collect())
    }
    fn read(h: &Handler, s: &Src, fc: u8, start: u16, qty: u16) -> Vec<u8> {
        let mut pdu = vec![fc];
        pdu.extend(start.to_be_bytes());
        pdu.extend(qty.to_be_bytes());
        h.respond(s, &pdu)
    }

    #[test]
    fn registers_hold_big_endian_words_and_a_float_in_either_word_order() {
        let h = handler(
            vec![
                r(ModbusTable::Holding, 0, ModbusType::Uint16, WordOrder::Big, "A"),
                r(ModbusTable::Holding, 1, ModbusType::Float32, WordOrder::Big, "F"),
                r(ModbusTable::Holding, 3, ModbusType::Float32, WordOrder::Little, "G"),
                r(ModbusTable::Holding, 5, ModbusType::Int32, WordOrder::Big, "I"),
            ],
            OnBadQuality::Exception,
            false,
        );
        let s = src(&[
            ("A", good(Value::Int(0x1234))),
            ("F", good(Value::Float(1.5))),
            ("G", good(Value::Float(1.5))),
            ("I", good(Value::Int(-2))),
        ]);
        // 1.5f32 = 0x3FC00000
        assert_eq!(
            read(&h, &s, 3, 0, 7),
            vec![3, 14, 0x12, 0x34, 0x3F, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x3F, 0xC0, 0xFF, 0xFF, 0xFF, 0xFE]
        );
    }

    #[test]
    fn a_read_may_start_inside_a_wide_value() {
        let h = handler(
            vec![r(ModbusTable::Input, 10, ModbusType::Float64, WordOrder::Big, "D")],
            OnBadQuality::Exception,
            false,
        );
        let s = src(&[("D", good(Value::Float(1.0)))]); // 0x3FF0 0000 0000 0000
        assert_eq!(read(&h, &s, 4, 11, 2), vec![4, 4, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(read(&h, &s, 4, 10, 1), vec![4, 2, 0x3F, 0xF0]);
    }

    #[test]
    fn coils_and_discrete_inputs_pack_the_first_bit_lowest() {
        let tags: Vec<_> =
            (0..10).map(|i| r(ModbusTable::Coils, i, ModbusType::Bool, WordOrder::Big, &format!("B{i}"))).collect();
        let h = handler(tags, OnBadQuality::Exception, false);
        let items: Vec<(String, TagValue)> =
            (0..10).map(|i| (format!("B{i}"), good(Value::Bool(i == 0 || i == 2 || i == 9)))).collect();
        let s = Src(items.into_iter().map(|(k, v)| (format!("D/{k}"), v)).collect());
        assert_eq!(read(&h, &s, 1, 0, 10), vec![1, 2, 0b0000_0101, 0b0000_0010]);
        assert_eq!(read(&h, &s, 2, 0, 1), exception(2, ILLEGAL_DATA_ADDRESS), "the discrete table is empty");
    }

    #[test]
    fn every_write_and_every_other_function_is_exception_01() {
        let h = handler(
            vec![r(ModbusTable::Holding, 0, ModbusType::Uint16, WordOrder::Big, "A")],
            OnBadQuality::Exception,
            false,
        );
        let s = src(&[("A", good(Value::Int(1)))]);
        for fc in [0x05u8, 0x06, 0x0F, 0x10, 0x16, 0x17, 0x07, 0x08, 0x0B, 0x11, 0x2B, 0x7F] {
            assert_eq!(h.respond(&s, &[fc, 0, 0, 0, 1]), exception(fc, ILLEGAL_FUNCTION), "function {fc:#x}");
        }
        assert_eq!(h.respond(&s, &[]), exception(0, ILLEGAL_FUNCTION));
    }

    #[test]
    fn unmapped_addresses_and_gaps_are_exception_02_unless_filled() {
        let entries = vec![
            r(ModbusTable::Holding, 0, ModbusType::Uint16, WordOrder::Big, "A"),
            r(ModbusTable::Holding, 4, ModbusType::Uint16, WordOrder::Big, "B"),
        ];
        let s = src(&[("A", good(Value::Int(7))), ("B", good(Value::Int(9)))]);
        let strict = handler(entries.clone(), OnBadQuality::Exception, false);
        assert_eq!(read(&strict, &s, 3, 0, 5), exception(3, ILLEGAL_DATA_ADDRESS));
        assert_eq!(read(&strict, &s, 3, 100, 1), exception(3, ILLEGAL_DATA_ADDRESS));
        assert_eq!(read(&strict, &s, 3, 0, 1), vec![3, 2, 0, 7]);
        let fill = handler(entries, OnBadQuality::Exception, true);
        assert_eq!(read(&fill, &s, 3, 0, 5), vec![3, 10, 0, 7, 0, 0, 0, 0, 0, 0, 0, 9]);
        assert_eq!(
            read(&fill, &s, 3, 100, 1),
            exception(3, ILLEGAL_DATA_ADDRESS),
            "a read that touches no tag is still 02"
        );
    }

    #[test]
    fn counts_and_addresses_are_checked() {
        let h = handler(
            vec![r(ModbusTable::Holding, 0, ModbusType::Uint16, WordOrder::Big, "A")],
            OnBadQuality::Exception,
            true,
        );
        let s = src(&[("A", good(Value::Int(1)))]);
        assert_eq!(read(&h, &s, 3, 0, 0), exception(3, ILLEGAL_DATA_VALUE));
        assert_eq!(read(&h, &s, 3, 0, 126), exception(3, ILLEGAL_DATA_VALUE));
        assert_eq!(read(&h, &s, 1, 0, 2001), exception(1, ILLEGAL_DATA_VALUE));
        assert_eq!(read(&h, &s, 3, 65535, 2), exception(3, ILLEGAL_DATA_ADDRESS));
        assert_eq!(h.respond(&s, &[3, 0, 0, 0]), exception(3, ILLEGAL_DATA_VALUE), "short request");
        assert_eq!(h.respond(&s, &[3, 0, 0, 0, 1, 9]), exception(3, ILLEGAL_DATA_VALUE), "long request");
        assert_eq!(read(&h, &s, 3, 0, 125).len(), 2 + 250);
    }

    #[test]
    fn a_value_that_is_not_good_is_exception_04_or_zero() {
        let entries = vec![
            r(ModbusTable::Holding, 0, ModbusType::Uint16, WordOrder::Big, "A"),
            r(ModbusTable::Holding, 1, ModbusType::Uint16, WordOrder::Big, "B"),
        ];
        let bad = TagValue::new(Some(Value::Int(5)), Quality::Stale, Some(now_utc()));
        let s = src(&[("A", good(Value::Int(7))), ("B", bad)]);
        let h = handler(entries.clone(), OnBadQuality::Exception, false);
        assert_eq!(read(&h, &s, 3, 0, 2), exception(3, SERVER_DEVICE_FAILURE));
        assert_eq!(read(&h, &s, 3, 0, 1), vec![3, 2, 0, 7], "a read that does not touch the bad tag is fine");
        let z = handler(entries, OnBadQuality::Zero, false);
        assert_eq!(read(&z, &s, 3, 0, 2), vec![3, 4, 0, 7, 0, 0]);
        // a tag the store does not know is not good either
        assert_eq!(read(&h, &src(&[]), 3, 0, 1), exception(3, SERVER_DEVICE_FAILURE));
    }

    #[test]
    fn values_that_do_not_fit_the_type_are_not_served() {
        let tv = |v| good(v);
        let enc = |k, v| encode(k, WordOrder::Big, &tv(v));
        assert_eq!(enc(ModbusType::Uint16, Value::Int(65535)), Some(vec![0xFFFF]));
        assert_eq!(enc(ModbusType::Uint16, Value::Int(65536)), None);
        assert_eq!(enc(ModbusType::Uint16, Value::Int(-1)), None);
        assert_eq!(enc(ModbusType::Int16, Value::Int(-32768)), Some(vec![0x8000]));
        assert_eq!(
            enc(ModbusType::Int16, Value::Float(12.6)),
            Some(vec![13]),
            "a float is rounded for an integer type"
        );
        assert_eq!(enc(ModbusType::Uint64, Value::UInt(u64::MAX)), Some(vec![0xFFFF; 4]));
        assert_eq!(enc(ModbusType::Int32, Value::Str("7".into())), None);
        assert_eq!(enc(ModbusType::Float32, Value::Float(1.0e300)), None);
        assert_eq!(enc(ModbusType::Float32, Value::Bool(true)), Some(vec![0x3F80, 0x0000]));
        assert!(enc(ModbusType::Float32, Value::Float(f64::NAN)).is_some());
        assert_eq!(encode_bit(&tv(Value::Int(3))), Some(true));
        assert_eq!(encode_bit(&tv(Value::Str("on".into()))), None);
        let none = TagValue::bad(Quality::BadComm, None);
        assert_eq!(encode(ModbusType::Uint16, WordOrder::Big, &none), None);
    }
}
