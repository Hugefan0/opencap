//! Block planner and decoder (D-051).
//!
//! One block is one S7 "read var" request of contiguous bytes (or timers/counters) in one
//! area/DB, planned for `params.max_pdu`. If the CPU negotiates a smaller PDU, `read()` splits a
//! block that does not fit; `wire_requests()` counts that runtime split once the driver knows
//! the negotiated PDU (D-085).

use opentag_core::time::{Civil, Timestamp};
use std::any::Any;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use opentag_core::config::Tag;
use opentag_core::decode::{combine_bytes, element, latin1, shape, until_nul, DecodeError};
use opentag_core::driver::{Block, BlockRef, Plan};
use opentag_core::dtypes::{bcd_decode, date_value};
use opentag_core::pyfmt::py_repr_str;
use opentag_core::value::Value;

use crate::address::{parse_s7_address, AddrKey, Area, Kind, S7Address};
use crate::params::{S7Params, READ_OVERHEAD};

/// The PDU length the CPU negotiated, shared by a driver and the blocks it planned
/// (0 = not connected yet: the planned PDU is assumed).
pub type SharedPdu = Arc<AtomicUsize>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S7Item {
    pub names: Vec<String>,
    /// Byte offset of the item in the block's data.
    pub offset: usize,
    pub addr: S7Address,
}

#[derive(Debug, Clone)]
pub struct S7Block {
    pub area: Area,
    pub db: u128,
    /// Byte offset, or first timer/counter.
    pub start: usize,
    /// Bytes, or timers/counters.
    pub count: usize,
    pub items: Vec<S7Item>,
    pub tags: Vec<String>,
    /// The PDU the block was planned for.
    pub planned_pdu: usize,
    pub negotiated: SharedPdu,
}

impl S7Block {
    pub fn unit(&self) -> &'static str {
        match self.area {
            Area::T => "timer",
            Area::C => "counter",
            _ => "byte",
        }
    }

    /// Bytes per request unit.
    pub fn unit_bytes(&self) -> usize {
        if self.area.is_tc() {
            2
        } else {
            1
        }
    }

    pub fn nbytes(&self) -> usize {
        self.count * self.unit_bytes()
    }

    /// Request units per read var request for a PDU of `pdu` bytes.
    pub fn chunk(&self, pdu: usize) -> usize {
        (pdu.saturating_sub(READ_OVERHEAD) / self.unit_bytes()).max(1)
    }

    /// The `(start, count)` requests that read the block with a PDU of `pdu` bytes.
    pub fn parts(&self, pdu: usize) -> Vec<(usize, usize)> {
        let chunk = self.chunk(pdu);
        let (mut start, mut left) = (self.start, self.count);
        let mut out = Vec::new();
        while left > 0 {
            let n = left.min(chunk);
            out.push((start, n));
            start += n;
            left -= n;
        }
        out
    }
}

impl Block for S7Block {
    fn tags(&self) -> &[String] {
        &self.tags
    }

    fn describe(&self) -> String {
        let name = if self.area == Area::Db { format!("DB{}", self.db) } else { self.area.as_str().to_string() };
        let last = self.start + self.count - 1;
        let at = if last == self.start { self.start.to_string() } else { format!("{}..{last}", self.start) };
        let noun = format!("{}{}", self.unit(), if self.count != 1 { "s" } else { "" });
        format!("{name} {at} ({} {noun})", self.count)
    }

    /// Read var requests this block costs: one, or more when the CPU negotiated a PDU smaller
    /// than the one the block was planned for.
    fn wire_requests(&self) -> usize {
        let negotiated = self.negotiated.load(Ordering::Relaxed);
        let pdu = if negotiated == 0 { self.planned_pdu } else { negotiated };
        self.parts(pdu).len().max(1)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Merge parsed tags into wire blocks. Returns `(blocks, invalid)`. Per (area, DB), greedy over
/// items sorted by start: an item joins the open block when it starts at most `max_gap` bytes
/// after the block end and the block stays within `max_pdu - 18` bytes (timers/counters: 2
/// bytes each). Sorted and independent of input order.
pub fn plan_blocks(
    parsed: &[(String, S7Address)],
    p: &S7Params,
    negotiated: &SharedPdu,
) -> (Vec<S7Block>, BTreeMap<String, String>) {
    let span_bytes = p.max_span() as u128;
    let mut invalid = BTreeMap::new();
    let mut names_by_key: BTreeMap<AddrKey, Vec<String>> = BTreeMap::new();
    let mut addr_by_key: BTreeMap<AddrKey, &S7Address> = BTreeMap::new();
    for (name, a) in parsed {
        if a.nbytes() > span_bytes {
            invalid.insert(
                name.clone(),
                format!(
                    "s7 address {} ({}): needs {} bytes in one request, more than the {span_bytes} a PDU of {} bytes carries (max_pdu={})",
                    py_repr_str(&a.text),
                    a.dtype.as_str(),
                    a.nbytes(),
                    p.max_pdu,
                    p.max_pdu
                ),
            );
            continue;
        }
        names_by_key.entry(a.key()).or_default().push(name.clone());
        addr_by_key.entry(a.key()).or_insert(a);
    }

    let mut groups: BTreeMap<(Area, u128), Vec<&S7Address>> = BTreeMap::new();
    for a in addr_by_key.values() {
        groups.entry((a.area, a.db)).or_default().push(a);
    }

    let mut blocks = Vec::new();
    for ((area, db), mut addrs) in groups {
        let tc = area.is_tc();
        let span = if tc { span_bytes / 2 } else { span_bytes };
        let gap = if tc { p.max_gap as u128 / 2 } else { p.max_gap as u128 };
        addrs.sort_by_key(|a| (a.start, a.end(), a.key()));
        let mut run: Vec<&S7Address> = Vec::new();
        let mut end: u128 = 0;
        let close = |run: &mut Vec<&S7Address>, end: u128, blocks: &mut Vec<S7Block>| {
            let start = run[0].start;
            let unit_bytes = if tc { 2 } else { 1 };
            let items: Vec<S7Item> = run
                .iter()
                .map(|a| {
                    let mut names = names_by_key[&a.key()].clone();
                    names.sort();
                    S7Item { names, offset: ((a.start - start) as usize) * unit_bytes, addr: (*a).clone() }
                })
                .collect();
            let mut tags: Vec<String> = items.iter().flat_map(|it| it.names.iter().cloned()).collect();
            tags.sort();
            blocks.push(S7Block {
                area,
                db,
                start: start as usize,
                count: (end - start) as usize,
                items,
                tags,
                planned_pdu: p.max_pdu,
                negotiated: negotiated.clone(),
            });
            run.clear();
        };
        for a in addrs {
            if !run.is_empty() && a.start.saturating_sub(end) <= gap && end.max(a.end()) - run[0].start <= span {
                end = end.max(a.end());
                run.push(a);
                continue;
            }
            if !run.is_empty() {
                close(&mut run, end, &mut blocks);
            }
            end = a.end();
            run.push(a);
        }
        if !run.is_empty() {
            close(&mut run, end, &mut blocks);
        }
    }
    (blocks, invalid)
}

/// Pure planning of a device's tags: disabled tags are skipped, addresses that do not parse or fit
/// no request go to `invalid` with the reason.
pub fn plan_tags<'a>(p: &S7Params, negotiated: &SharedPdu, tags: impl IntoIterator<Item = &'a Tag>) -> Plan {
    let mut parsed: Vec<(String, S7Address)> = Vec::new();
    let mut invalid: BTreeMap<String, String> = BTreeMap::new();
    for tag in tags {
        if !tag.enabled {
            continue;
        }
        match parse_s7_address(&tag.address, tag.dtype, p) {
            Ok(a) => parsed.push((tag.name.clone(), a)),
            Err(reason) => {
                invalid.insert(tag.name.clone(), reason);
            }
        }
    }
    let (blocks, too_big) = plan_blocks(&parsed, p, negotiated);
    invalid.extend(too_big);
    Plan { blocks: blocks.into_iter().map(|b| Arc::new(b) as BlockRef).collect(), invalid }
}

// --- decoder ---------------------------------------------------------------------------------

/// A counter: four BCD digits. The reason names the lowest digit that is none, as the `s7/decode` vectors have it.
fn counter(word: u16) -> Result<Value, String> {
    bcd_decode(word.into(), 4).map(Value::from_u64).map_err(|_| {
        let digit = (0..4).map(|n| (word >> (4 * n)) & 0xF).find(|d| *d > 9).unwrap_or_default();
        format!("0x{word:04X} is not BCD (digit {digit:X})")
    })
}

const S5TIME_BASE_MS: [u32; 4] = [10, 100, 1000, 10_000];

/// S5TIME (bits 12-13 time base, bits 0-11 three BCD digits) to milliseconds.
pub fn s5time_to_ms(word: u16) -> Result<u32, String> {
    let v = bcd_decode(u64::from(word & 0x0FFF), 3).map_err(|_| format!("S5TIME 0x{word:04X}: digits are not BCD"))?;
    Ok(v as u32 * S5TIME_BASE_MS[usize::from((word >> 12) & 0x3)])
}

/// Decode one block's bytes into the value of each tag, or why it has none. No scaling.
pub fn decode_block(block: &S7Block, buf: &[u8], p: &S7Params) -> BTreeMap<String, Result<Value, DecodeError>> {
    let mut out = BTreeMap::new();
    for item in &block.items {
        let value =
            decode_item(item, buf, p).map_err(|e| e.at(format_args!("{} ({})", item.addr.text, item.addr.dtype)));
        for name in &item.names {
            out.insert(name.clone(), value.clone());
        }
    }
    out
}

fn decode_item(item: &S7Item, buf: &[u8], p: &S7Params) -> Result<Value, DecodeError> {
    let a = &item.addr;
    let (lo, hi) = (item.offset, item.offset + a.nbytes() as usize);
    if buf.len() < hi {
        return Err(format!("short reply: need bytes up to {} of the block, got {}", hi - 1, buf.len()).into());
    }
    let chunk = &buf[lo..hi];
    let word = || u16::from_be_bytes([chunk[0], chunk[1]]);
    match a.kind {
        Kind::Bit => return Ok(Value::Bool((chunk[0] >> a.bit.unwrap_or(0)) & 1 == 1)),
        Kind::RawString => return Ok(Value::Str(latin1(until_nul(chunk)))),
        Kind::String => {
            let length = usize::from(chunk[1]).min(a.str_len.unwrap_or(0) as usize);
            return Ok(Value::Str(latin1(until_nul(&chunk[2..(2 + length).min(chunk.len())]))));
        }
        // S5TIME, BCD and the dates are in the PLC's own format: `byte_order_big` does not apply
        Kind::Timer => return Ok(Value::Int(s5time_to_ms(word())?.into())),
        Kind::Counter => return Ok(counter(word())?),
        Kind::Dt => return Ok(date_value(p.zone.local_to_utc(date_and_time(chunk)?).0)),
        Kind::Date => return Ok(date_value(s7_date(word())?.as_utc())),
        Kind::Dtl => return Ok(date_value(p.zone.local_to_utc(dtl(chunk)?).0)),
        _ => {}
    }
    let bits_of = |bytes: &[u8]| combine_bytes(bytes, !p.byte_order_big);
    if let Some(bit) = a.bit {
        return Ok(Value::Bool((bits_of(chunk) >> bit) & 1 == 1));
    }
    // a byte read as a wider integer is still a byte: the width is the address's, not the dtype's
    let number = |bytes: &[u8]| element(bits_of(bytes), 8 * a.size as u32, a.dtype, p.nonnormal_float);
    Ok(shape(chunk.chunks(a.size as usize).map(number).collect::<Result<_, _>>()?, &a.dims))
}

fn bcd_byte(b: u8, what: &str) -> Result<u8, String> {
    bcd_decode(u64::from(b), 2).map(|v| v as u8).map_err(|_| format!("DATE_AND_TIME {what} 0x{b:02X} is not BCD"))
}

/// DATE_AND_TIME: eight BCD bytes, year (90 to 99 is 1990 to 1999, 00 to 89 is 2000 to 2089), month, day, hour, minute,
/// second, then three digits of milliseconds and one digit for the day of the week (not used). The PLC's local time.
pub fn date_and_time(b: &[u8]) -> Result<Civil, String> {
    let year = i32::from(bcd_byte(b[0], "year")?);
    let year = if year >= 90 { 1900 + year } else { 2000 + year };
    let (month, day) = (bcd_byte(b[1], "month")?, bcd_byte(b[2], "day")?);
    let (hour, minute, second) = (bcd_byte(b[3], "hour")?, bcd_byte(b[4], "minute")?, bcd_byte(b[5], "second")?);
    let ms = u32::from(bcd_byte(b[6], "milliseconds")?) * 10 + u32::from(b[7] >> 4);
    if b[7] >> 4 > 9 {
        return Err(format!("DATE_AND_TIME milliseconds 0x{:02X} is not BCD", b[7]));
    }
    Civil::new((year, month, day), (hour, minute, second), ms * 1_000_000).ok_or_else(|| {
        format!(
            "DATE_AND_TIME {year}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{ms:03} is not a date and time"
        )
    })
}

/// DATE: days since 1990-01-01, as midnight of that day (a calendar date has no zone: it is not shifted).
pub fn s7_date(days: u16) -> Result<Civil, String> {
    let first = Timestamp::utc(1990, 1, 1, 0, 0, 0).expect("a date");
    Ok((first + opentag_core::time::days(days.into())).civil())
}

/// DTL: year (16 bits), month, day, weekday, hour, minute, second, nanoseconds (32 bits). The PLC's local time.
pub fn dtl(b: &[u8]) -> Result<Civil, String> {
    let year = u16::from_be_bytes([b[0], b[1]]);
    let nanos = u32::from_be_bytes([b[8], b[9], b[10], b[11]]);
    Civil::new((year.into(), b[2], b[3]), (b[5], b[6], b[7]), nanos).filter(|_| nanos < 1_000_000_000).ok_or_else(
        || {
            format!(
                "DTL {year}-{:02}-{:02} {:02}:{:02}:{:02} (+{nanos} ns) is not a date and time",
                b[2], b[3], b[5], b[6], b[7]
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentag_core::config::DType;

    fn plan(p: &S7Params, tags: &[Tag]) -> Plan {
        plan_tags(p, &SharedPdu::default(), tags)
    }

    fn block(plan: &Plan, i: usize) -> &S7Block {
        plan.blocks[i].as_any().downcast_ref::<S7Block>().unwrap()
    }

    #[test]
    fn merging_and_describe() {
        let tags = [
            Tag::new("a", "DB1,REAL0", DType::Float32),
            Tag::new("b", "DB1,REAL8", DType::Float32),
            Tag::new("c", "DB1,REAL100", DType::Float32),
            Tag::new("m", "M10.3", DType::Bool),
            Tag::new("t", "T1", DType::Uint32),
        ];
        let p = plan(&S7Params::default(), &tags);
        let d: Vec<String> = p.blocks.iter().map(|b| b.describe()).collect();
        assert_eq!(d, ["DB1 0..11 (12 bytes)", "DB1 100..103 (4 bytes)", "M 10 (1 byte)", "T 1 (1 timer)"]);
    }

    #[test]
    fn a_tag_larger_than_the_pdu_is_invalid() {
        let tags = [Tag::new("big", "DB1,B0.470", DType::String)];
        let p = plan(&S7Params::default(), &tags);
        assert!(p.blocks.is_empty());
        assert!(
            p.invalid["big"].contains("needs 470 bytes in one request, more than the 462 a PDU of 480 bytes carries")
        );
    }

    #[test]
    fn wire_requests_follow_the_negotiated_pdu() {
        let pdu = SharedPdu::default();
        let tags = [Tag::new("a", "DB1,REAL0[200]", DType::Float32)];
        let p = S7Params { max_pdu: 960, ..S7Params::default() };
        let plan = plan_tags(&p, &pdu, &tags);
        let b = block(&plan, 0);
        assert_eq!(b.wire_requests(), 1); // 800 bytes fit one 960-byte PDU
        pdu.store(480, Ordering::Relaxed);
        assert_eq!(b.wire_requests(), 2); // 462 + 338
        assert_eq!(b.parts(480), vec![(0, 462), (462, 338)]);
        pdu.store(240, Ordering::Relaxed);
        assert_eq!(b.wire_requests(), 4);
    }

    #[test]
    fn values() {
        let p = S7Params::default();
        let tags = [
            Tag::new("r", "DB1,REAL0", DType::Float32),
            Tag::new("i", "DB1,INT4", DType::Int16),
            Tag::new("b", "DB1,X6.5", DType::Bool),
            Tag::new("s", "DB1,STRING8.6", DType::String),
        ];
        let plan = plan(&p, &tags);
        let b = block(&plan, 0);
        let mut buf = vec![0u8; 16];
        buf[..4].copy_from_slice(&12.5f32.to_be_bytes());
        buf[4..6].copy_from_slice(&(-2i16).to_be_bytes());
        buf[6] = 1 << 5;
        buf[8..13].copy_from_slice(&[6, 3, b'a', b'b', b'c']);
        let out = decode_block(b, &buf, &p);
        assert_eq!(out["r"], Ok(Value::Float(12.5)));
        assert_eq!(out["i"], Ok(Value::Int(-2)));
        assert_eq!(out["b"], Ok(Value::Bool(true)));
        assert_eq!(out["s"], Ok(Value::Str("abc".into())));
        let short = decode_block(b, &buf[..3], &p);
        assert!(short["r"]
            .as_ref()
            .unwrap_err()
            .reason
            .contains("short reply: need bytes up to 3 of the block, got 3"));
    }

    fn one(address: &str, dtype: DType, bytes: &[u8], p: &S7Params) -> Result<Value, String> {
        let plan = plan(p, &[Tag::new("x", address, dtype)]);
        assert!(plan.invalid.is_empty(), "{:?}", plan.invalid);
        decode_block(block(&plan, 0), bytes, p)["x"].clone().map_err(|e| e.reason)
    }

    #[test]
    fn bytes_read_as_int8_and_uint8() {
        let p = S7Params::default();
        assert_eq!(one("DB1,B0", DType::Uint8, &[0xFF], &p), Ok(Value::Int(255)));
        assert_eq!(one("DB1,B0", DType::Int8, &[0xFF], &p), Ok(Value::Int(-1)));
        assert_eq!(one("DB1,C0", DType::Int8, &[0x80], &p), Ok(Value::Int(-128)));
        assert_eq!(one("MB0", DType::Int8, &[0x7F], &p), Ok(Value::Int(127)));
        assert_eq!(
            one("DB1,B0[3]", DType::Int8, &[1, 0xFE, 3], &p),
            Ok(Value::List(vec![Value::Int(1), Value::Int(-2), Value::Int(3)]))
        );
    }

    #[test]
    fn words_read_as_bcd_and_a_bad_digit_is_an_error() {
        let p = S7Params::default();
        assert_eq!(one("MW0", DType::Bcd16, &[0x12, 0x34], &p), Ok(Value::Int(1234)));
        assert_eq!(one("DB1,W0", DType::Bcd16, &[0x99, 0x99], &p), Ok(Value::Int(9999)));
        assert_eq!(one("DB1,D0", DType::Bcd32, &[0x12, 0x34, 0x56, 0x78], &p), Ok(Value::Int(12_345_678)));
        assert_eq!(one("DB1,D0", DType::Bcd32, &[0, 0, 0, 0], &p), Ok(Value::Int(0)));
        let little = S7Params { byte_order_big: false, ..S7Params::default() };
        assert_eq!(one("MW0", DType::Bcd16, &[0x34, 0x12], &little), Ok(Value::Int(1234)));
        let e = one("MW0", DType::Bcd16, &[0x1A, 0x34], &p).unwrap_err();
        assert!(e.contains("0x1A34 is not BCD") && e.starts_with("MW0 (bcd16):"), "{e}");
        assert!(one("DB1,D0", DType::Bcd32, &[0x12, 0x34, 0x5F, 0x78], &p).unwrap_err().contains("is not BCD"));
    }

    #[test]
    fn the_three_date_types() {
        let p = S7Params::default();
        let text = |v: Result<Value, String>| match v {
            Ok(Value::Str(s)) => s,
            other => panic!("{other:?}"),
        };
        // DATE_AND_TIME 2026-11-16 10:15:30.123, a Monday (2)
        let dt = [0x26, 0x11, 0x16, 0x10, 0x15, 0x30, 0x12, 0x32];
        assert_eq!(text(one("DB1,DT0", DType::Date, &dt, &p)), "2026-11-16T10:15:30.123Z");
        // the year byte: 90 to 99 are the 1990s
        let old = [0x99, 0x12, 0x31, 0x23, 0x59, 0x59, 0x99, 0x95];
        assert_eq!(text(one("DB1,DT0", DType::Date, &old, &p)), "1999-12-31T23:59:59.999Z");
        let epoch = [0x90, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x02];
        assert_eq!(text(one("DB1,DT0", DType::Date, &epoch, &p)), "1990-01-01T00:00:00.000Z");
        let last = [0x89, 0x12, 0x31, 0x23, 0x59, 0x59, 0x99, 0x95];
        assert_eq!(text(one("DB1,DT0", DType::Date, &last, &p)), "2089-12-31T23:59:59.999Z");
        // the PLC's clock is local: device_timezone makes it UTC
        let mut params = serde_json::Map::new();
        params.insert("device_timezone".into(), serde_json::json!("+05:30"));
        let ist = S7Params::from_map(&params).unwrap();
        assert_eq!(text(one("DB1,DT0", DType::Date, &dt, &ist)), "2026-11-16T04:45:30.123Z");
        // not BCD, and BCD that is no date
        let e = one("DB1,DT0", DType::Date, &[0x26, 0x1A, 0x16, 0x10, 0x15, 0x30, 0x12, 0x32], &p).unwrap_err();
        assert!(e.contains("DATE_AND_TIME month 0x1A is not BCD"), "{e}");
        let e = one("DB1,DT0", DType::Date, &[0x26, 0x13, 0x16, 0x10, 0x15, 0x30, 0x12, 0x32], &p).unwrap_err();
        assert!(e.contains("is not a date and time"), "{e}");
        assert!(one("DB1,DT0", DType::Date, &[0x26, 0x11, 0x16, 0x10, 0x15, 0x30, 0x12, 0xA2], &p).is_err());
        // DATE: days since 1990-01-01
        assert_eq!(text(one("DB1,DATE0", DType::Date, &[0, 0], &p)), "1990-01-01T00:00:00.000Z");
        assert_eq!(text(one("DB1,DATE0", DType::Date, &13_468u16.to_be_bytes(), &p)), "2026-11-16T00:00:00.000Z");
        assert_eq!(text(one("DB1,DATE0", DType::Date, &[0xFF, 0xFF], &p)), "2169-06-06T00:00:00.000Z");
        assert_eq!(text(one("DB1,DATE0", DType::Date, &13_468u16.to_be_bytes(), &ist)), "2026-11-16T00:00:00.000Z");
        // DTL 2026-11-16 10:15:30.5
        let mut dtl = vec![0x07, 0xEA, 11, 16, 2, 10, 15, 30];
        dtl.extend(500_000_000u32.to_be_bytes());
        assert_eq!(text(one("DB1,DTL0", DType::Date, &dtl, &p)), "2026-11-16T10:15:30.500Z");
        assert_eq!(text(one("DB1,DTL0", DType::Date, &dtl, &ist)), "2026-11-16T04:45:30.500Z");
        dtl[2] = 13;
        assert!(one("DB1,DTL0", DType::Date, &dtl, &p).unwrap_err().contains("is not a date and time"));
    }

    #[test]
    fn timers_and_counters() {
        assert_eq!(s5time_to_ms(0x1123), Ok(12300)); // base 100 ms, 123
    }
}
