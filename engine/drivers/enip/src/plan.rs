//! Turn tags into requests. Pure (no I/O): `check` and the tests plan without a device.
//!
//! One request reads a whole object (an assembly's data, one attribute, every attribute of an instance), so every tag of
//! one object is one request, whatever its offsets: the tags are slices of the reply. There is no merging of different
//! objects: CIP's Multiple Service Packet would carry several reads in one frame, but it is a service of its own and the
//! driver does not send it (ADR-0022).

use std::collections::BTreeMap;

use crate::address::{EnipAddress, ObjectKey, StringKind};
use crate::params::EnipParams;
use crate::value::{dtype_width, no_cip_form};

/// What a tag reads from a reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slice {
    pub tag: String,
    pub dtype: String,
    /// Where its bytes start in the reply data.
    pub at: usize,
    /// Bytes it needs at least (a string: the length bytes).
    pub len: usize,
    /// A bit of the byte at `at`, 0 to 7 (bool only).
    pub bit: Option<u8>,
    pub kind: Option<StringKind>,
}

/// One request and the tags that read from its reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Work {
    pub object: ObjectKey,
    pub slices: Vec<Slice>,
}

impl Work {
    pub fn tag_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.slices.iter().map(|s| s.tag.clone()).collect();
        v.sort();
        v
    }

    /// The bytes of the reply the tags need at least.
    pub fn needed(&self) -> usize {
        self.slices.iter().map(|s| s.at + s.len).max().unwrap_or(0)
    }

    pub fn describe(&self) -> String {
        let service = if self.object.all { "Get_Attributes_All" } else { "Get_Attribute_Single" };
        let n = self.slices.len();
        let plus = if self.slices.iter().any(|s| s.dtype == "string") { "+" } else { "" };
        format!(
            "{service} {} ({n} tag{}, {}{plus} bytes)",
            self.object.text(),
            if n == 1 { "" } else { "s" },
            self.needed()
        )
    }

    /// One request, one reply.
    pub fn wire_requests(&self) -> usize {
        1
    }
}

/// The slice a tag reads, or why it cannot read at this address with this dtype.
pub fn slice_for(tag: &str, address: &EnipAddress, dtype: &str, p: &EnipParams) -> Result<Slice, String> {
    let text = address.text();
    if let Some(why) = no_cip_form(dtype) {
        return Err(format!("{text}: {why}"));
    }
    let is_string = dtype == "string";
    if address.text_kind.is_some() && !is_string {
        return Err(format!("{text}: a text form (:short, :string, :ascii) is for dtype string, not {dtype}"));
    }
    if address.bit.is_some() && dtype != "bool" {
        return Err(format!("{text}: a bit (.n) is read as dtype bool, not {dtype}"));
    }
    let (at, bit) = match address.bit {
        Some(n) => (address.offset + usize::from(n / 8), Some(n % 8)),
        None => (address.offset, None),
    };
    let len = if is_string {
        match address.text_kind.unwrap_or(StringKind::Short) {
            StringKind::Short => 1,
            StringKind::String => 2,
            StringKind::Ascii => 1,
        }
    } else {
        match dtype_width(dtype) {
            Some(w) => w,
            None => return Err(format!("{text}: dtype {dtype} is not read by this driver")),
        }
    };
    if at + len > p.max_reply_bytes {
        return Err(format!(
            "{text}: bytes {at} to {} are past params.max_reply_bytes ({}); raise it if the device sends that much",
            at + len,
            p.max_reply_bytes
        ));
    }
    Ok(Slice { tag: tag.to_string(), dtype: dtype.to_string(), at, len, bit, kind: address.text_kind })
}

/// Group parsed tags by object. The result is in object order, the tags of one request in offset order.
pub fn plan_work(parsed: &[(String, EnipAddress, String)], p: &EnipParams) -> (Vec<Work>, BTreeMap<String, String>) {
    let mut invalid = BTreeMap::new();
    let mut by_object: BTreeMap<ObjectKey, Vec<Slice>> = BTreeMap::new();
    for (tag, address, dtype) in parsed {
        match slice_for(tag, address, dtype, p) {
            Ok(s) => by_object.entry(address.target.object()).or_default().push(s),
            Err(why) => {
                invalid.insert(tag.clone(), why);
            }
        }
    }
    let work = by_object
        .into_iter()
        .map(|(object, mut slices)| {
            slices.sort_by(|a, b| (a.at, &a.tag).cmp(&(b.at, &b.tag)));
            Work { object, slices }
        })
        .collect();
    (work, invalid)
}
