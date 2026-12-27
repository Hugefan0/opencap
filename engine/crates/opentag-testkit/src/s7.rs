//! A small Siemens CPU for tests: S7comm over ISO-on-TCP. It answers the connection request, setup communication (at most a
//! PDU of 480 bytes), read var and write var for data blocks, M, I and Q (bytes, words, double words and single bits; one or
//! several items), and the SZL lists 001C (names), 0011 (order code) and 0424 (operating mode). Every request is parsed here
//! from the frame layout, independent of the driver under test. A write whose data does not belong to its item gets return
//! code 0x07, a data block that does not exist 0x0A; another job gets the header error 0x8104. Behaviours let a test make it
//! refuse, swallow or ignore writes. Loopback only.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::lock;

const MAX_PDU: u16 = 480;
/// Area codes on the wire.
const Q: u8 = 0x82;
const I: u8 = 0x81;
const M: u8 = 0x83;
const DB: u8 = 0x84;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum S7Behaviour {
    #[default]
    Normal,
    /// Every write gets this item return code (nothing is stored).
    RejectWrites(u8),
    /// Every write gets this error in the header of the answer, as a CPU without PUT/GET access does (0x8104).
    RejectHeader(u16),
    /// Writes are stored and never answered.
    SwallowWriteReplies,
    /// Writes are stored, then the connection is closed without an answer.
    DropOnWrite,
    /// Writes are neither stored nor answered.
    DiscardWrites,
    /// Writes are answered with success and not stored.
    AcknowledgeWithoutStoring,
    /// Writes are stored and answered as if they had been a read.
    WrongAnswer,
}

#[derive(Default)]
struct State {
    /// By area, data block (0 for M, I and Q) and byte.
    bytes: HashMap<(u8, u16, u32), u8>,
    missing: HashSet<u16>,
    behaviour: S7Behaviour,
    connections: usize,
}

pub struct S7Sim {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
    task: JoinHandle<()>,
}

impl S7Sim {
    pub async fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let state = Arc::new(Mutex::new(State::default()));
        let st = state.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else { break };
                lock(&st).connections += 1;
                tokio::spawn(serve(sock, st.clone()));
            }
        });
        Ok(Self { addr, state, task })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn set_behaviour(&self, b: S7Behaviour) {
        lock(&self.state).behaviour = b;
    }

    /// Data block `db` does not exist: what names it gets return code 0x0A.
    pub fn remove_db(&self, db: u16) {
        lock(&self.state).missing.insert(db);
    }

    /// `N` bytes of a data block, or of M with `db` 0. A byte nobody wrote is 0.
    pub fn bytes<const N: usize>(&self, db: u16, start: u32) -> [u8; N] {
        let s = lock(&self.state);
        std::array::from_fn(|i| s.byte(if db == 0 { M } else { DB }, db, start + i as u32))
    }

    pub fn set_bytes(&self, db: u16, start: u32, bytes: &[u8]) {
        let mut s = lock(&self.state);
        for (at, b) in (start..).zip(bytes) {
            s.bytes.insert((if db == 0 { M } else { DB }, db, at), *b);
        }
    }

    pub fn connections(&self) -> usize {
        lock(&self.state).connections
    }
}

impl Drop for S7Sim {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The payload of the next TPKT frame.
async fn next_frame(sock: &mut TcpStream) -> Option<Vec<u8>> {
    let mut head = [0u8; 4];
    sock.read_exact(&mut head).await.ok()?;
    let len = usize::from(u16::from_be_bytes([head[2], head[3]])).checked_sub(4)?;
    let mut body = vec![0u8; len];
    sock.read_exact(&mut body).await.ok()?;
    (head[0] == 3).then_some(body)
}

async fn serve(mut sock: TcpStream, st: Arc<Mutex<State>>) {
    let Some(request) = next_frame(&mut sock).await else { return };
    if request.get(1) != Some(&0xE0) || sock.write_all(&[3, 0, 0, 11, 6, 0xD0, 0, 1, 0, 9, 0]).await.is_err() {
        return;
    }
    while let Some(body) = next_frame(&mut sock).await {
        if body.len() < 3 + 10 || body[1] != 0xF0 {
            return; // a disconnect
        }
        let answer = lock(&st).answer(&body[3..]);
        match answer {
            Answer::Pdu(s7) => {
                let mut out = vec![3, 0];
                out.extend_from_slice(&((s7.len() + 7) as u16).to_be_bytes());
                out.extend_from_slice(&[2, 0xF0, 0x80]);
                out.extend_from_slice(&s7);
                if sock.write_all(&out).await.is_err() {
                    return;
                }
            }
            Answer::Nothing => {}
            Answer::Close => return,
        }
    }
}

enum Answer {
    Pdu(Vec<u8>),
    Nothing,
    Close,
}

/// What a request item names.
struct Item {
    bit: bool,
    count: u32,
    db: u16,
    area: u8,
    /// In bits.
    address: u32,
}

fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

impl Item {
    fn parse(b: &[u8]) -> Option<Self> {
        let width = match (b.get(..12)?, b[3]) {
            ([0x12, 0x0A, 0x10, ..], 0x01 | 0x02) => 1,
            ([0x12, 0x0A, 0x10, ..], 0x04) => 2,
            ([0x12, 0x0A, 0x10, ..], 0x06) => 4,
            _ => return None,
        };
        Some(Self {
            bit: b[3] == 0x01,
            count: u32::from(be16(&b[4..])) * width,
            db: be16(&b[6..]),
            area: b[8],
            address: u32::from_be_bytes([0, b[9], b[10], b[11]]),
        })
    }
}

fn ack(seq: [u8; 2], error: u16, params: &[u8], data: &[u8]) -> Answer {
    let mut f = vec![0x32, 3, 0, 0, seq[0], seq[1]];
    f.extend_from_slice(&(params.len() as u16).to_be_bytes());
    f.extend_from_slice(&(data.len() as u16).to_be_bytes());
    f.extend_from_slice(&error.to_be_bytes());
    f.extend_from_slice(params);
    f.extend_from_slice(data);
    Answer::Pdu(f)
}

impl State {
    fn byte(&self, area: u8, db: u16, at: u32) -> u8 {
        self.bytes.get(&(area, db, at)).copied().unwrap_or(0)
    }

    /// The return code of an item before anything is read or written.
    fn access(&self, item: &Item) -> u8 {
        match item.area {
            DB if item.db == 0 || self.missing.contains(&item.db) => 0x0A,
            DB | M | I | Q => 0xFF,
            _ => 0x06,
        }
    }

    fn answer(&mut self, pdu: &[u8]) -> Answer {
        let seq = [pdu[4], pdu[5]];
        let params_len = usize::from(be16(&pdu[6..]));
        let whole = pdu.len() == 10 + params_len + usize::from(be16(&pdu[8..]));
        if pdu[0] != 0x32 || !whole || params_len < 2 {
            return ack(seq, 0x8500, &[], &[]);
        }
        let (params, data) = pdu[10..].split_at(params_len);
        if pdu[1] == 7 {
            return szl(seq, data);
        }
        let items: Option<Vec<Item>> = params[2..].chunks(12).map(Item::parse).collect();
        match (pdu[1], params[0], items) {
            (1, 0xF0, _) if params.len() == 8 => {
                let pdu_len = be16(&params[6..]).min(MAX_PDU).to_be_bytes();
                ack(seq, 0, &[0xF0, 0, 0, 1, 0, 1, pdu_len[0], pdu_len[1]], &[])
            }
            (1, 0x04, Some(items)) if items.len() == usize::from(params[1]) => self.read(seq, &items),
            (1, 0x05, Some(items)) if items.len() == usize::from(params[1]) => self.write(seq, &items, data),
            _ => ack(seq, 0x8104, &[], &[]),
        }
    }

    fn read(&self, seq: [u8; 2], items: &[Item]) -> Answer {
        let mut data = Vec::new();
        for item in items {
            if data.len() % 2 == 1 {
                data.push(0);
            }
            let code = self.access(item);
            if code != 0xFF {
                data.extend_from_slice(&[code, 0, 0, 0]);
                continue;
            }
            let first = item.address / 8;
            if item.bit {
                let on = self.byte(item.area, item.db, first) >> (item.address % 8) & 1;
                data.extend_from_slice(&[0xFF, 0x03, 0, 1, on]);
                continue;
            }
            data.extend_from_slice(&[0xFF, 0x04]);
            data.extend_from_slice(&((item.count * 8) as u16).to_be_bytes());
            data.extend((first..first + item.count).map(|at| self.byte(item.area, item.db, at)));
        }
        if 14 + data.len() > usize::from(MAX_PDU) {
            return ack(seq, 0x8500, &[], &[]);
        }
        ack(seq, 0, &[0x04, items.len() as u8], &data)
    }

    fn write(&mut self, seq: [u8; 2], items: &[Item], mut data: &[u8]) -> Answer {
        let behaviour = self.behaviour;
        let n = items.len() as u8;
        match behaviour {
            S7Behaviour::RejectWrites(code) => return ack(seq, 0, &[0x05, n], &vec![code; items.len()]),
            S7Behaviour::RejectHeader(error) => return ack(seq, error, &[], &[]),
            S7Behaviour::DiscardWrites => return Answer::Nothing,
            _ => {}
        }
        let mut codes = Vec::new();
        for item in items {
            // return code (0) | transport size | length in bits | the bytes, padded to an even number before another item
            let (kind, bits) = match data {
                [_, kind, hi, lo, ..] => (*kind, u32::from(u16::from_be_bytes([*hi, *lo]))),
                _ => (0, 0),
            };
            let bytes = data.get(4..4 + bits.div_ceil(8) as usize).unwrap_or_default();
            data = data.get(4 + bytes.len() + bytes.len() % 2..).unwrap_or_default();
            let fits = if item.bit {
                item.count == 1 && kind == 0x03 && bits == 1
            } else {
                item.address % 8 == 0 && kind == 0x04 && bits == item.count * 8
            };
            let access = self.access(item);
            let code = if access == 0xFF && (!fits || bytes.is_empty()) { 0x07 } else { access };
            codes.push(code);
            if code != 0xFF || behaviour == S7Behaviour::AcknowledgeWithoutStoring {
                continue;
            }
            let first = item.address / 8;
            if item.bit {
                let mask = 1 << (item.address % 8);
                let old = self.byte(item.area, item.db, first);
                let new = if bytes[0] & 1 == 1 { old | mask } else { old & !mask };
                self.bytes.insert((item.area, item.db, first), new);
            } else {
                for (at, b) in (first..).zip(bytes) {
                    self.bytes.insert((item.area, item.db, at), *b);
                }
            }
        }
        match behaviour {
            S7Behaviour::SwallowWriteReplies => Answer::Nothing,
            S7Behaviour::DropOnWrite => Answer::Close,
            S7Behaviour::WrongAnswer => ack(seq, 0, &[0x04, n], &codes),
            _ => ack(seq, 0, &[0x05, n], &codes),
        }
    }
}

/// The SZL lists the driver reads for the identity: the names, the order code and the operating mode.
fn szl(seq: [u8; 2], request: &[u8]) -> Answer {
    let id = request.get(4..6).map_or(0, be16);
    let record = match id {
        0x001C => {
            let mut d = vec![0u8; 212];
            (d[1], d[3]) = (34, 1);
            d[6..12].copy_from_slice(b"SIM-AS");
            d[176..186].copy_from_slice(b"CPU 1511-1");
            d
        }
        0x0011 => {
            let mut d = vec![0u8; 32];
            (d[1], d[3], d[5]) = (28, 1, 1);
            d[6..26].copy_from_slice(b"6ES7 511-1AK02-0AB0 ");
            d[27..30].copy_from_slice(&[2, 9, 2]);
            d
        }
        _ => vec![0, 0, 0, 0, 0, 0, 0, 8],
    };
    let mut data = vec![0xFF, 0x09];
    data.extend_from_slice(&((record.len() + 4) as u16).to_be_bytes());
    data.extend_from_slice(&id.to_be_bytes());
    data.extend_from_slice(&[0, 0]);
    data.extend_from_slice(&record);
    let mut f = vec![0x32, 7, 0, 0, seq[0], seq[1], 0, 12];
    f.extend_from_slice(&(data.len() as u16).to_be_bytes());
    f.extend_from_slice(&[0, 1, 0x12, 8, 0x12, 0x84, 1, 1, 0, 0, 0, 0]);
    f.extend_from_slice(&data);
    Answer::Pdu(f)
}
