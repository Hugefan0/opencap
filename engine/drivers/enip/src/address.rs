//! Tag addresses of the generic EtherNet/IP driver (D-519). Pure: no I/O.
//!
//! ```text
//! address := object [ "+" offset ] [ "." bit ] [ ":" text ]
//! object  := "asm:" instance                      assembly instance data (class 0x04, attribute 3): Get_Attribute_Single
//!          | "attr:" class "/" instance "/" attribute   (or bare "class/instance/attribute"): Get_Attribute_Single
//!          | "all:" class "/" instance            every attribute of an instance: Get_Attributes_All
//! ```
//!
//! Numbers are decimal or `0x` hexadecimal. `offset` is a byte offset into the data the device returns, `bit` a bit
//! number counted from the first bit of that byte (so `asm:100+2.3` and `asm:100.19` are the same bit), `text` the form
//! of a string (`short`: SHORT_STRING, a length byte; `string`: STRING, a 16-bit length; `ascii`: the bytes up to a NUL).
//! A CIP value is little-endian, always. There is no address form that writes, and a prefix that says so is refused.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Empty,
    /// A prefix that asks for a write or another service: this driver reads.
    ReadOnly,
    /// Not one of the forms.
    Form,
    /// A number that is not one.
    Number,
    /// A number outside what the field holds.
    Range,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Empty => "empty",
            Reason::ReadOnly => "read_only",
            Reason::Form => "form",
            Reason::Number => "number",
            Reason::Range => "range",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressError {
    pub reason: Reason,
    pub message: String,
}

fn err<T>(reason: Reason, message: impl Into<String>) -> Result<T, AddressError> {
    Err(AddressError { reason, message: message.into() })
}

/// The object a request asks: what the planner groups tags by. Ordered by class, instance, attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectKey {
    pub class: u16,
    pub instance: u32,
    /// 0 for Get_Attributes_All.
    pub attribute: u16,
    pub all: bool,
}

impl ObjectKey {
    pub fn text(&self) -> String {
        if self.all {
            format!("{:#04x}/{}", self.class, self.instance)
        } else {
            format!("{:#04x}/{}/{}", self.class, self.instance, self.attribute)
        }
    }
}

pub const CLASS_ASSEMBLY: u16 = 0x04;
pub const ASSEMBLY_DATA: u16 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Assembly { instance: u32 },
    Attribute { class: u16, instance: u32, attribute: u16 },
    All { class: u16, instance: u32 },
}

impl Target {
    pub fn object(&self) -> ObjectKey {
        match *self {
            Target::Assembly { instance } => {
                ObjectKey { class: CLASS_ASSEMBLY, instance, attribute: ASSEMBLY_DATA, all: false }
            }
            Target::Attribute { class, instance, attribute } => ObjectKey { class, instance, attribute, all: false },
            Target::All { class, instance } => ObjectKey { class, instance, attribute: 0, all: true },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StringKind {
    /// SHORT_STRING: one length byte, then the characters.
    Short,
    /// STRING: a 16-bit length, then the characters.
    String,
    /// The characters up to the first NUL (or the end of the data).
    Ascii,
}

impl StringKind {
    pub fn as_str(self) -> &'static str {
        match self {
            StringKind::Short => "short",
            StringKind::String => "string",
            StringKind::Ascii => "ascii",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnipAddress {
    pub target: Target,
    /// Byte offset into the data of the reply.
    pub offset: usize,
    /// Bit number from the first bit of the byte at `offset` (0 to 63).
    pub bit: Option<u8>,
    pub text_kind: Option<StringKind>,
}

pub const MAX_OFFSET: usize = 65_535;

impl EnipAddress {
    /// The text opencap writes back; it parses as the same address.
    pub fn text(&self) -> String {
        let mut out = match self.target {
            Target::Assembly { instance } => format!("asm:{instance}"),
            Target::Attribute { class, instance, attribute } => format!("attr:{class:#04x}/{instance}/{attribute}"),
            Target::All { class, instance } => format!("all:{class:#04x}/{instance}"),
        };
        if self.offset > 0 {
            out.push_str(&format!("+{}", self.offset));
        }
        if let Some(b) = self.bit {
            out.push_str(&format!(".{b}"));
        }
        if let Some(k) = self.text_kind {
            out.push(':');
            out.push_str(k.as_str());
        }
        out
    }
}

/// The prefixes that ask for something other than a read; each is refused by name so that the message says why.
const REFUSED_PREFIXES: [&str; 10] =
    ["write", "w", "set", "svc", "service", "reset", "start", "stop", "create", "delete"];

fn number(s: &str, what: &str) -> Result<u64, AddressError> {
    let (digits, radix) = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(h) => (h, 16),
        None => (s, 10),
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return err(Reason::Number, format!("{what} {s:?} is not a number (decimal or 0x hexadecimal)"));
    }
    u64::from_str_radix(digits, radix).or_else(|_| err(Reason::Range, format!("{what} {s} is too large")))
}

fn bounded(s: &str, what: &str, lo: u64, hi: u64) -> Result<u64, AddressError> {
    let n = number(s, what)?;
    if (lo..=hi).contains(&n) {
        Ok(n)
    } else {
        err(Reason::Range, format!("{what} {s} must be {lo} to {hi}"))
    }
}

fn parse_kind(s: &str) -> Result<StringKind, AddressError> {
    match s.to_ascii_lowercase().as_str() {
        "short" => Ok(StringKind::Short),
        "string" => Ok(StringKind::String),
        "ascii" => Ok(StringKind::Ascii),
        other => err(Reason::Form, format!("the text form {other:?} is not short, string or ascii")),
    }
}

pub fn parse_enip_address(input: &str) -> Result<EnipAddress, AddressError> {
    let compact: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return err(Reason::Empty, "the address is empty");
    }
    // the prefix, when there is one
    let (prefix, rest) = match compact.split_once(':') {
        Some((p, r)) if p.chars().all(|c| c.is_ascii_alphabetic()) => (p.to_ascii_lowercase(), r.to_string()),
        _ => (String::new(), compact.clone()),
    };
    if REFUSED_PREFIXES.contains(&prefix.as_str()) {
        return err(
            Reason::ReadOnly,
            format!("{prefix}: is not an address: this driver is read-only (ADR-0008) and sends only Get_Attribute_Single and Get_Attributes_All"),
        );
    }
    let kind = match prefix.as_str() {
        "asm" | "assembly" => Kind::Assembly,
        "attr" | "attribute" => Kind::Attribute,
        "all" => Kind::All,
        "" if rest.contains('/') => Kind::Attribute,
        _ => {
            return err(
                Reason::Form,
                format!("{input:?} is not an EtherNet/IP address: use asm:<instance>, attr:<class>/<instance>/<attribute> or all:<class>/<instance>"),
            )
        }
    };
    // an optional text form after the last colon
    let (rest, text_kind) = match rest.rsplit_once(':') {
        Some((r, k)) => (r.to_string(), Some(parse_kind(k)?)),
        None => (rest, None),
    };
    // the bit, then the offset
    let (rest, bit_text) = match rest.rsplit_once('.') {
        Some((r, b)) => (r.to_string(), Some(b.to_string())),
        None => (rest, None),
    };
    if bit_text.as_deref().is_some_and(|b| b.contains('+')) {
        return err(Reason::Form, "the offset (+n) comes before the bit (.n)");
    }
    let mut parts = rest.split('+');
    let main = parts.next().unwrap_or_default().to_string();
    let offset_text = parts.next();
    if parts.next().is_some() {
        return err(Reason::Form, "one byte offset (+n) at most");
    }
    let offset = match offset_text {
        Some(t) => bounded(t, "the byte offset", 0, MAX_OFFSET as u64)? as usize,
        None => 0,
    };
    let bit = match bit_text {
        Some(t) => Some(bounded(&t, "the bit", 0, 63)? as u8),
        None => None,
    };
    let target = match kind {
        Kind::Assembly => {
            Target::Assembly { instance: bounded(&main, "the assembly instance", 1, u64::from(u32::MAX))? as u32 }
        }
        Kind::Attribute => {
            let f: Vec<&str> = main.split('/').collect();
            let [c, i, a] = f.as_slice() else {
                return err(Reason::Form, "an attribute is class/instance/attribute, for example attr:0x01/1/7");
            };
            Target::Attribute {
                class: bounded(c, "the class", 1, 0xFFFF)? as u16,
                instance: bounded(i, "the instance", 0, u64::from(u32::MAX))? as u32,
                attribute: bounded(a, "the attribute", 1, 0xFFFF)? as u16,
            }
        }
        Kind::All => {
            let f: Vec<&str> = main.split('/').collect();
            let [c, i] = f.as_slice() else {
                return err(Reason::Form, "Get_Attributes_All is class/instance, for example all:0x01/1");
            };
            Target::All {
                class: bounded(c, "the class", 1, 0xFFFF)? as u16,
                instance: bounded(i, "the instance", 0, u64::from(u32::MAX))? as u32,
            }
        }
    };
    Ok(EnipAddress { target, offset, bit, text_kind })
}

enum Kind {
    Assembly,
    Attribute,
    All,
}
