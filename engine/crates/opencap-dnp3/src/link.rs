//! Link layer: `05 64 LEN CONTROL DEST SRC CRC`, then user data in blocks of 16 bytes, each followed by its CRC.
//! LEN counts CONTROL, DEST, SRC and the user data (not the CRCs), so it runs from 5 to 255.

use std::fmt;

use crate::crc::crc16;

pub const MAX_USER_DATA: usize = 250;
const BLOCK: usize = 16;
const HEADER: usize = 10;

/// Direction: set in frames from the master.
pub const DIR: u8 = 0x80;
/// Primary message (starts a transaction); clear in a reply.
pub const PRM: u8 = 0x40;
/// Frame count bit of confirmed user data.
pub const FCB: u8 = 0x20;
/// Frame count valid: the primary frame's FCB is to be checked (a secondary frame has DFC here).
pub const FCV: u8 = 0x10;
const FUNCTION: u8 = 0x0F;

/// Function codes of primary messages (`PRM` set).
pub mod primary {
    pub const RESET_LINK_STATES: u8 = 0;
    pub const TEST_LINK_STATES: u8 = 2;
    pub const CONFIRMED_USER_DATA: u8 = 3;
    pub const UNCONFIRMED_USER_DATA: u8 = 4;
    pub const REQUEST_LINK_STATUS: u8 = 9;
}

/// Function codes of replies (`PRM` clear).
pub mod secondary {
    pub const ACK: u8 = 0;
    pub const NACK: u8 = 1;
    pub const LINK_STATUS: u8 = 11;
    pub const NOT_SUPPORTED: u8 = 15;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub control: u8,
    pub dest: u16,
    pub src: u16,
    pub data: Vec<u8>,
}

impl Frame {
    pub fn function(&self) -> u8 {
        self.control & FUNCTION
    }

    pub fn is_primary(&self) -> bool {
        self.control & PRM != 0
    }

    pub fn from_master(&self) -> bool {
        self.control & DIR != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
    /// More than [`MAX_USER_DATA`] bytes in one frame.
    TooLong,
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkError::TooLong => write!(f, "a link frame holds at most {MAX_USER_DATA} bytes of user data"),
        }
    }
}

impl std::error::Error for LinkError {}

pub fn encode(frame: &Frame) -> Result<Vec<u8>, LinkError> {
    if frame.data.len() > MAX_USER_DATA {
        return Err(LinkError::TooLong);
    }
    let mut out = Vec::with_capacity(wire_len(frame.data.len()));
    out.extend_from_slice(&[0x05, 0x64, 5 + frame.data.len() as u8, frame.control]);
    out.extend_from_slice(&frame.dest.to_le_bytes());
    out.extend_from_slice(&frame.src.to_le_bytes());
    let crc = crc16(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    for block in frame.data.chunks(BLOCK) {
        out.extend_from_slice(block);
        out.extend_from_slice(&crc16(block).to_le_bytes());
    }
    Ok(out)
}

/// What an outstation puts on the link: frames with DIR clear, addressed to a master.
pub mod outstation {
    use super::{primary, Frame, PRM};

    /// Application data as UNCONFIRMED_USER_DATA (a response needs no link acknowledgement over TCP).
    pub fn user_data(master: u16, outstation: u16, data: Vec<u8>) -> Frame {
        Frame { control: PRM | primary::UNCONFIRMED_USER_DATA, dest: master, src: outstation, data }
    }

    /// A secondary frame without data: ACK, NACK, LINK_STATUS or NOT_SUPPORTED (see [`secondary`]).
    pub fn reply(master: u16, outstation: u16, function: u8) -> Frame {
        Frame { control: function & 0x0F, dest: master, src: outstation, data: Vec::new() }
    }
}

/// Bytes on the wire of a frame with `user` bytes of user data.
fn wire_len(user: usize) -> usize {
    HEADER + user + 2 * user.div_ceil(BLOCK)
}

/// Takes frames out of a byte stream however it is cut. Bytes that are not a frame (noise, a wrong CRC) are
/// skipped one at a time until the next start sequence, and counted in [`Decoder::errors`].
#[derive(Debug, Default)]
pub struct Decoder {
    buf: Vec<u8>,
    errors: u64,
}

enum Step {
    Frame(Frame, usize),
    Bad,
    More,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Frames refused since the decoder was made (a header or data block with a wrong CRC, a length below 5).
    pub fn errors(&self) -> u64 {
        self.errors
    }

    pub fn next_frame(&mut self) -> Option<Frame> {
        loop {
            let start = self.find_start();
            self.buf.drain(..start);
            match self.parse() {
                Step::Frame(frame, used) => {
                    self.buf.drain(..used);
                    return Some(frame);
                }
                Step::Bad => {
                    self.errors += 1;
                    self.buf.drain(..1);
                }
                Step::More => return None,
            }
        }
    }

    /// Offset of the first `05 64` (or of a trailing `05` that may become one).
    fn find_start(&self) -> usize {
        let b = &self.buf;
        for i in 0..b.len() {
            if b[i] == 0x05 && (i + 1 == b.len() || b[i + 1] == 0x64) {
                return i;
            }
        }
        b.len()
    }

    fn parse(&self) -> Step {
        let b = &self.buf;
        if b.len() < HEADER {
            return Step::More;
        }
        if crc16(&b[..8]) != u16::from_le_bytes([b[8], b[9]]) || b[2] < 5 {
            return Step::Bad;
        }
        let user = usize::from(b[2] - 5);
        let total = wire_len(user);
        if b.len() < total {
            return Step::More;
        }
        let mut data = Vec::with_capacity(user);
        for block in b[HEADER..total].chunks(BLOCK + 2) {
            let (bytes, crc) = block.split_at(block.len() - 2);
            if crc16(bytes) != u16::from_le_bytes([crc[0], crc[1]]) {
                return Step::Bad;
            }
            data.extend_from_slice(bytes);
        }
        let frame = Frame {
            control: b[3],
            dest: u16::from_le_bytes([b[4], b[5]]),
            src: u16::from_le_bytes([b[6], b[7]]),
            data,
        };
        Step::Frame(frame, total)
    }
}
