//! A small MELSEC PLC for tests: the MC protocol, 3E binary frame, over TCP. It answers batch read in word units
//! (0401/0000, 0401/0002 for iQ-R), batch write in word units (1401/0000, 1401/0002) and in bit units (1401/0001,
//! 1401/0003) and read CPU model (0101/0000). Every request is parsed here from the frame layout of the MELSEC
//! communication protocol reference, independent of the driver under test, and a request whose data length does not
//! match what it announces is answered with end code 0xC061, as a PLC does. Anything else is end code 0xC059 (command
//! not supported). Behaviours let a test make it refuse, swallow or ignore writes. Loopback only.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// Device codes of bit devices (a point is one bit); every other code is a word device.
const BIT_CODES: [u8; 17] =
    [0x9C, 0xA2, 0x9D, 0xA3, 0xA0, 0xA1, 0x90, 0x91, 0x92, 0x93, 0x94, 0xC1, 0xC0, 0xC7, 0xC6, 0xC4, 0xC3];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum McBehaviour {
    #[default]
    Normal,
    /// Every write is answered with this end code (nothing is stored).
    RejectWrites(u16),
    /// Writes are stored and never answered (the client sees a timeout after sending).
    SwallowWriteReplies,
    /// Writes are stored, then the connection is closed without a reply.
    DropOnWrite,
    /// Writes are neither stored nor answered (the PLC never took the value).
    DiscardWrites,
    /// Writes are answered with end code 0 and not stored (a PLC that ignores them silently).
    AcknowledgeWithoutStoring,
}

#[derive(Default)]
struct State {
    words: HashMap<(u8, u32), u16>,
    bits: HashMap<(u8, u32), bool>,
    behaviour: McBehaviour,
    /// (command, subcommand) of every request, in order.
    log: Vec<(u16, u16)>,
    connections: usize,
}

pub struct McSim {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
    task: JoinHandle<()>,
}

impl McSim {
    pub async fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let state = Arc::new(Mutex::new(State::default()));
        let st = state.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else { break };
                st.lock().unwrap_or_else(|e| e.into_inner()).connections += 1;
                tokio::spawn(serve(sock, st.clone()));
            }
        });
        Ok(Self { addr, state, task })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn set_behaviour(&self, b: McBehaviour) {
        self.with(|s| s.behaviour = b);
    }

    /// The word of a word device (`0xA8` is D): what a read of that device number gives.
    pub fn word(&self, code: u8, number: u32) -> u16 {
        self.with(|s| s.words.get(&(code, number)).copied().unwrap_or(0))
    }

    pub fn set_word(&self, code: u8, number: u32, v: u16) {
        self.with(|s| s.words.insert((code, number), v));
    }

    /// One point of a bit device (`0x90` is M).
    pub fn bit(&self, code: u8, number: u32) -> bool {
        self.with(|s| s.bits.get(&(code, number)).copied().unwrap_or(false))
    }

    pub fn set_bit(&self, code: u8, number: u32, v: bool) {
        self.with(|s| s.bits.insert((code, number), v));
    }

    /// (command, subcommand) of every request so far.
    pub fn requests(&self) -> Vec<(u16, u16)> {
        self.with(|s| s.log.clone())
    }

    pub fn connections(&self) -> usize {
        self.with(|s| s.connections)
    }
}

impl Drop for McSim {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(mut sock: tokio::net::TcpStream, st: Arc<Mutex<State>>) {
    loop {
        let mut head = [0u8; 9];
        if sock.read_exact(&mut head).await.is_err() {
            return;
        }
        let len = usize::from(u16::from_le_bytes([head[7], head[8]]));
        let mut body = vec![0u8; len];
        if sock.read_exact(&mut body).await.is_err() {
            return;
        }
        let (reply, close) = {
            let mut s = st.lock().unwrap_or_else(|e| e.into_inner());
            handle(&mut s, &head, &body)
        };
        let Some((end, data)) = reply else {
            if close {
                return;
            }
            continue;
        };
        // reply: D0 00 | network, PC, module I/O (2), station as asked | length | end code | data
        let mut out = vec![0xD0, 0x00];
        out.extend_from_slice(&head[2..7]);
        out.extend_from_slice(&((data.len() + 2) as u16).to_le_bytes());
        out.extend_from_slice(&end.to_le_bytes());
        out.extend_from_slice(&data);
        if sock.write_all(&out).await.is_err() {
            return;
        }
    }
}

/// Is `command` a write (device write, remote control, memory writes)?
fn is_write(command: u16) -> bool {
    matches!(command, 0x1401 | 0x1402 | 0x1403 | 0x1406 | 0x1001 | 0x1002 | 0x1003 | 0x1005 | 0x1006)
}

type Answer = (Option<(u16, Vec<u8>)>, bool);

fn handle(s: &mut State, head: &[u8; 9], body: &[u8]) -> Answer {
    // body: monitoring timer (2), command (2), subcommand (2), data
    if head[..2] != [0x50, 0x00] || body.len() < 6 {
        return (Some((0xC059, Vec::new())), false);
    }
    let command = u16::from_le_bytes([body[2], body[3]]);
    let sub = u16::from_le_bytes([body[4], body[5]]);
    let data = &body[6..];
    s.log.push((command, sub));
    if is_write(command) {
        match s.behaviour {
            McBehaviour::RejectWrites(code) => return (Some((code, Vec::new())), false),
            McBehaviour::DiscardWrites => return (None, false),
            McBehaviour::AcknowledgeWithoutStoring => {
                let mut scratch = State { words: s.words.clone(), bits: s.bits.clone(), ..State::default() };
                return (Some(execute(&mut scratch, command, sub, data)), false);
            }
            McBehaviour::Normal | McBehaviour::SwallowWriteReplies | McBehaviour::DropOnWrite => {}
        }
    }
    let answer = execute(s, command, sub, data);
    if is_write(command) {
        match s.behaviour {
            McBehaviour::SwallowWriteReplies => return (None, false),
            McBehaviour::DropOnWrite => return (None, true),
            _ => {}
        }
    }
    (Some(answer), false)
}

/// The device a request names and the number of points: `(code, head, points, rest of the data)`; the layout depends
/// on the subcommand (bit 1 of it is the iQ-R / 4-byte-number form).
fn device(sub: u16, data: &[u8]) -> Option<(u8, u32, usize, &[u8])> {
    if sub & 2 == 0 {
        // head device number (3 bytes) | device code (1) | points (2)
        let d = data.get(..6)?;
        Some((
            d[3],
            u32::from_le_bytes([d[0], d[1], d[2], 0]),
            usize::from(u16::from_le_bytes([d[4], d[5]])),
            &data[6..],
        ))
    } else {
        // head device number (4 bytes) | device code (2) | points (2)
        let d = data.get(..8)?;
        Some((
            d[4],
            u32::from_le_bytes([d[0], d[1], d[2], d[3]]),
            usize::from(u16::from_le_bytes([d[6], d[7]])),
            &data[8..],
        ))
    }
}

fn execute(s: &mut State, command: u16, sub: u16, data: &[u8]) -> (u16, Vec<u8>) {
    const BAD_LENGTH: u16 = 0xC061;
    const BAD_CONTENT: u16 = 0xC05C;
    const NOT_SUPPORTED: u16 = 0xC059;
    match (command, sub) {
        (0x0101, 0) => (0, b"Q03UDVCPU       \x66\x03".to_vec()),
        (0x0401, 0 | 2) | (0x1401, 0 | 2) => {
            let Some((code, head, points, rest)) = device(sub, data) else { return (BAD_LENGTH, Vec::new()) };
            let bit_device = BIT_CODES.contains(&code);
            if bit_device && head % 16 != 0 {
                return (BAD_CONTENT, Vec::new()); // word access to a bit device starts on a 16-point boundary
            }
            if command == 0x0401 {
                if !rest.is_empty() {
                    return (BAD_LENGTH, Vec::new());
                }
                let mut out = Vec::with_capacity(points * 2);
                for i in 0..points as u32 {
                    out.extend_from_slice(&read_word(s, code, bit_device, head, i).to_le_bytes());
                }
                (0, out)
            } else {
                if rest.len() != points * 2 {
                    return (BAD_LENGTH, Vec::new());
                }
                for (i, w) in rest.chunks_exact(2).enumerate() {
                    write_word(s, code, bit_device, head, i as u32, u16::from_le_bytes([w[0], w[1]]));
                }
                (0, Vec::new())
            }
        }
        // batch write in bit units: one nibble per point, the first point in the high nibble
        (0x1401, 1 | 3) => {
            let Some((code, head, points, rest)) = device(sub, data) else { return (BAD_LENGTH, Vec::new()) };
            if !BIT_CODES.contains(&code) {
                return (BAD_CONTENT, Vec::new());
            }
            if rest.len() != points.div_ceil(2) {
                return (BAD_LENGTH, Vec::new());
            }
            for i in 0..points {
                let byte = rest[i / 2];
                let nibble = if i % 2 == 0 { byte >> 4 } else { byte & 0x0F };
                s.bits.insert((code, head + i as u32), nibble != 0);
            }
            (0, Vec::new())
        }
        _ => (NOT_SUPPORTED, Vec::new()),
    }
}

/// Word `i` after `head`: a word device holds its words; a bit device packs 16 points into a word, the first point in
/// the least significant bit.
fn read_word(s: &State, code: u8, bit_device: bool, head: u32, i: u32) -> u16 {
    if !bit_device {
        return s.words.get(&(code, head + i)).copied().unwrap_or(0);
    }
    (0..16u32)
        .filter(|b| s.bits.get(&(code, head + 16 * i + b)).copied().unwrap_or(false))
        .fold(0u16, |w, b| w | (1 << b))
}

fn write_word(s: &mut State, code: u8, bit_device: bool, head: u32, i: u32, w: u16) {
    if !bit_device {
        s.words.insert((code, head + i), w);
        return;
    }
    for b in 0..16u32 {
        s.bits.insert((code, head + 16 * i + b), w & (1 << b) != 0);
    }
}
