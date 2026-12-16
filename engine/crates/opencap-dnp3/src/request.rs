//! Application requests as an **outstation** receives them: the header, the function code and the object blocks.
//!
//! The master side ([`crate::app::Request`]) can build only three requests. This module is the opposite direction: it
//! reads *any* request a master sends, so that an outstation can recognise a write or a control and refuse it. Nothing
//! here acts on a request; it only says what was asked.
//!
//! A request fragment is `CONTROL FUNCTION` and then object blocks `GROUP VARIATION QUALIFIER [range] [objects]`. Objects
//! carry no length, so a block of an object whose size is not known cannot be skipped: [`parse_blocks`] then stops with
//! [`BlockError::UnknownObject`] and the caller answers with IIN2.1.

use std::fmt;

/// Application function codes of requests (IEEE 1815-2012 table 4-1).
pub mod function {
    pub const CONFIRM: u8 = 0;
    pub const READ: u8 = 1;
    pub const WRITE: u8 = 2;
    pub const SELECT: u8 = 3;
    pub const OPERATE: u8 = 4;
    pub const DIRECT_OPERATE: u8 = 5;
    pub const DIRECT_OPERATE_NR: u8 = 6;
    pub const IMMED_FREEZE: u8 = 7;
    pub const IMMED_FREEZE_NR: u8 = 8;
    pub const FREEZE_CLEAR: u8 = 9;
    pub const FREEZE_CLEAR_NR: u8 = 10;
    pub const FREEZE_AT_TIME: u8 = 11;
    pub const FREEZE_AT_TIME_NR: u8 = 12;
    pub const COLD_RESTART: u8 = 13;
    pub const WARM_RESTART: u8 = 14;
    pub const INITIALIZE_DATA: u8 = 15;
    pub const INITIALIZE_APPLICATION: u8 = 16;
    pub const START_APPLICATION: u8 = 17;
    pub const STOP_APPLICATION: u8 = 18;
    pub const SAVE_CONFIGURATION: u8 = 19;
    pub const ENABLE_UNSOLICITED: u8 = 20;
    pub const DISABLE_UNSOLICITED: u8 = 21;
    pub const ASSIGN_CLASS: u8 = 22;
    pub const DELAY_MEASURE: u8 = 23;
    pub const RECORD_CURRENT_TIME: u8 = 24;
    pub const OPEN_FILE: u8 = 25;
    pub const CLOSE_FILE: u8 = 26;
    pub const DELETE_FILE: u8 = 27;
    pub const GET_FILE_INFO: u8 = 28;
    pub const AUTHENTICATE_FILE: u8 = 29;
    pub const ABORT_FILE: u8 = 30;
    pub const ACTIVATE_CONFIG: u8 = 31;
    pub const AUTHENTICATION_REQUEST: u8 = 32;
    pub const AUTHENTICATION_REQUEST_NO_ACK: u8 = 33;

    /// The name of a function code, for logs and counters.
    pub fn name(code: u8) -> &'static str {
        match code {
            CONFIRM => "CONFIRM",
            READ => "READ",
            WRITE => "WRITE",
            SELECT => "SELECT",
            OPERATE => "OPERATE",
            DIRECT_OPERATE => "DIRECT_OPERATE",
            DIRECT_OPERATE_NR => "DIRECT_OPERATE_NR",
            IMMED_FREEZE => "IMMED_FREEZE",
            IMMED_FREEZE_NR => "IMMED_FREEZE_NR",
            FREEZE_CLEAR => "FREEZE_CLEAR",
            FREEZE_CLEAR_NR => "FREEZE_CLEAR_NR",
            FREEZE_AT_TIME => "FREEZE_AT_TIME",
            FREEZE_AT_TIME_NR => "FREEZE_AT_TIME_NR",
            COLD_RESTART => "COLD_RESTART",
            WARM_RESTART => "WARM_RESTART",
            INITIALIZE_DATA => "INITIALIZE_DATA",
            INITIALIZE_APPLICATION => "INITIALIZE_APPLICATION",
            START_APPLICATION => "START_APPLICATION",
            STOP_APPLICATION => "STOP_APPLICATION",
            SAVE_CONFIGURATION => "SAVE_CONFIGURATION",
            ENABLE_UNSOLICITED => "ENABLE_UNSOLICITED",
            DISABLE_UNSOLICITED => "DISABLE_UNSOLICITED",
            ASSIGN_CLASS => "ASSIGN_CLASS",
            DELAY_MEASURE => "DELAY_MEASURE",
            RECORD_CURRENT_TIME => "RECORD_CURRENT_TIME",
            OPEN_FILE => "OPEN_FILE",
            CLOSE_FILE => "CLOSE_FILE",
            DELETE_FILE => "DELETE_FILE",
            GET_FILE_INFO => "GET_FILE_INFO",
            AUTHENTICATE_FILE => "AUTHENTICATE_FILE",
            ABORT_FILE => "ABORT_FILE",
            ACTIVATE_CONFIG => "ACTIVATE_CONFIG",
            AUTHENTICATION_REQUEST => "AUTHENTICATION_REQUEST",
            AUTHENTICATION_REQUEST_NO_ACK => "AUTHENTICATION_REQUEST_NO_ACK",
            0x81 => "RESPONSE",
            0x82 => "UNSOLICITED_RESPONSE",
            0x83 => "AUTHENTICATION_RESPONSE",
            _ => "UNKNOWN",
        }
    }

    /// The functions of which the standard says the outstation sends no response ("NR"): it must stay silent.
    pub fn is_no_response(code: u8) -> bool {
        matches!(
            code,
            DIRECT_OPERATE_NR | IMMED_FREEZE_NR | FREEZE_CLEAR_NR | FREEZE_AT_TIME_NR | AUTHENTICATION_REQUEST_NO_ACK
        )
    }
}

/// The control octet and function code of a request fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestHeader {
    pub fir: bool,
    pub fin: bool,
    /// The master asks for a CONFIRM of the response.
    pub con: bool,
    /// Never set in a request; a fragment with it set is not a request.
    pub uns: bool,
    pub seq: u8,
    pub function: u8,
}

/// The header and the rest of the fragment (the object blocks); `None` when there are not two octets.
pub fn parse_header(fragment: &[u8]) -> Option<(RequestHeader, &[u8])> {
    let [control, function, rest @ ..] = fragment else { return None };
    Some((
        RequestHeader {
            fir: control & 0x80 != 0,
            fin: control & 0x40 != 0,
            con: control & 0x20 != 0,
            uns: control & 0x10 != 0,
            seq: control & 0x0F,
            function: *function,
        },
        rest,
    ))
}

/// Which points an object block names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Range {
    /// Qualifier 0x06: every point.
    All,
    /// Qualifiers 0x00, 0x01, 0x02: points `start..=stop`.
    StartStop { start: u32, stop: u32 },
    /// Qualifiers 0x07, 0x08, 0x09: this many objects (events: at most this many).
    Count(u32),
    /// Qualifiers 0x17, 0x28, 0x39: `count` objects, each with an index of `prefix` octets in front of it.
    Prefixed { prefix: usize, count: u32 },
}

/// One object header and the octets of its objects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block<'a> {
    pub group: u8,
    pub variation: u8,
    pub qualifier: u8,
    pub range: Range,
    /// The objects: nothing for a READ or an all-points block; for a prefixed block every index and object in turn.
    pub data: &'a [u8],
}

impl Block<'_> {
    /// `(index, object octets)` of a prefixed block whose objects are `size` octets (empty for any other block).
    pub fn indexed(&self, size: usize) -> Vec<(u32, &[u8])> {
        let Range::Prefixed { prefix, .. } = self.range else { return Vec::new() };
        self.data
            .chunks_exact(prefix + size)
            .map(|c| {
                let mut b = [0u8; 4];
                b[..prefix].copy_from_slice(&c[..prefix]);
                (u32::from_le_bytes(b), &c[prefix..])
            })
            .collect()
    }
}

/// How many octets one object of a (group, variation) has when a block carries them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Size {
    Fixed(usize),
    /// One bit per point, packed (g80v1 and the other bit objects).
    Bits,
}

/// The objects of a READ-like request carry no data.
pub fn no_data(_group: u8, _variation: u8) -> Option<Size> {
    Some(Size::Fixed(0))
}

/// The sizes of the objects a refused WRITE or control may carry: control relay output blocks, analog outputs, time and
/// date, internal indications, binary output bits and octet strings. `None` for any other object.
pub fn data_sizes(group: u8, variation: u8) -> Option<Size> {
    Some(match (group, variation) {
        (12, 1) | (12, 2) => Size::Fixed(11),
        (41, 1) | (41, 3) => Size::Fixed(5),
        (41, 2) => Size::Fixed(3),
        (41, 4) => Size::Fixed(9),
        (50, 1) | (50, 3) => Size::Fixed(6),
        (80, 1) | (10, 1) | (1, 1) => Size::Bits,
        (10, 2) | (1, 2) => Size::Fixed(1),
        (110 | 111, v @ 1..) => Size::Fixed(usize::from(v)),
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockError {
    /// The fragment ends inside a block.
    Truncated,
    /// A qualifier this parser does not decode (absolute addresses, object-size prefixes, free format).
    BadQualifier { group: u8, variation: u8, qualifier: u8 },
    /// A stop index below the start index.
    BadRange { group: u8, variation: u8 },
    /// An object whose size is not known, so what follows cannot be found.
    UnknownObject { group: u8, variation: u8 },
}

impl fmt::Display for BlockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            BlockError::Truncated => write!(f, "the request ends inside an object block"),
            BlockError::BadQualifier { group, variation, qualifier } => {
                write!(f, "object g{group}v{variation} with qualifier 0x{qualifier:02X} cannot be decoded")
            }
            BlockError::BadRange { group, variation } => {
                write!(f, "object g{group}v{variation} has a stop index below its start index")
            }
            BlockError::UnknownObject { group, variation } => {
                write!(f, "object g{group}v{variation} has no known size: the rest of the request cannot be found")
            }
        }
    }
}

impl std::error::Error for BlockError {}

fn take<'a>(data: &mut &'a [u8], n: usize) -> Result<&'a [u8], BlockError> {
    if data.len() < n {
        return Err(BlockError::Truncated);
    }
    let (head, tail) = data.split_at(n);
    *data = tail;
    Ok(head)
}

fn number(data: &mut &[u8], n: usize) -> Result<u32, BlockError> {
    let mut b = [0u8; 4];
    b[..n].copy_from_slice(take(data, n)?);
    Ok(u32::from_le_bytes(b))
}

/// Cut the object blocks out of the rest of a request. `size` says how large the objects of a (group, variation) are:
/// [`no_data`] for a READ, [`data_sizes`] for a request that carries objects.
pub fn parse_blocks<'a>(
    mut data: &'a [u8],
    size: impl Fn(u8, u8) -> Option<Size>,
) -> Result<Vec<Block<'a>>, BlockError> {
    let mut blocks = Vec::new();
    while !data.is_empty() {
        let head = take(&mut data, 3)?;
        let (group, variation, qualifier) = (head[0], head[1], head[2]);
        let bad = BlockError::BadQualifier { group, variation, qualifier };
        let object = size(group, variation).ok_or(BlockError::UnknownObject { group, variation })?;
        let prefix = match qualifier >> 4 {
            0 => 0,
            1 => 1,
            2 => 2,
            3 => 4,
            _ => return Err(bad),
        };
        let code = qualifier & 0x0F;
        let (range, objects) = match (prefix, code) {
            (0, 0..=2) => {
                let width = 1usize << code;
                let (start, stop) = (number(&mut data, width)?, number(&mut data, width)?);
                if stop < start {
                    return Err(BlockError::BadRange { group, variation });
                }
                let points = u64::from(stop) - u64::from(start) + 1;
                (Range::StartStop { start, stop }, byte_len(points, object)?)
            }
            (0, 6) => (Range::All, 0),
            (_, 7..=9) => {
                let count = number(&mut data, 1usize << (code - 7))?;
                if prefix == 0 {
                    (Range::Count(count), byte_len(u64::from(count), object)?)
                } else {
                    // an index in front of every object; bit objects have none
                    let Size::Fixed(n) = object else { return Err(bad) };
                    let len = u64::from(count).checked_mul((prefix + n) as u64).ok_or(BlockError::Truncated)?;
                    (Range::Prefixed { prefix, count }, usize::try_from(len).map_err(|_| BlockError::Truncated)?)
                }
            }
            _ => return Err(bad),
        };
        let objects = take(&mut data, objects)?;
        blocks.push(Block { group, variation, qualifier, range, data: objects });
    }
    Ok(blocks)
}

/// Octets taken by `points` objects. Checked against the fragment by the caller's `take`, so a hostile count cannot make
/// anything large: it only fails as truncated.
fn byte_len(points: u64, size: Size) -> Result<usize, BlockError> {
    let n = match size {
        Size::Fixed(n) => points.checked_mul(n as u64).ok_or(BlockError::Truncated)?,
        Size::Bits => points.div_ceil(8),
    };
    usize::try_from(n).map_err(|_| BlockError::Truncated)
}
