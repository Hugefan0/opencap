//! A small Modbus slave: coils, discrete inputs, holding and input registers; FC01-06, 15, 16, 22. FC43 answers
//! "illegal function" (so a device identity is empty) until a test gives it one with [`ModbusSlave::set_identity`]. Behaviours let a test make it refuse or swallow writes.
//! [`ModbusSlave::start`] speaks Modbus TCP; [`ModbusSlave::start_rtu`] speaks RTU frames (unit, PDU, CRC) on a TCP
//! socket, as a serial-to-Ethernet gateway in transparent mode does, with the same registers and behaviours.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SlaveBehaviour {
    #[default]
    Normal,
    /// Every write is answered with this exception code (the value is not stored).
    RejectWrites(u8),
    /// Writes are stored and never answered (the client sees a timeout after sending).
    SwallowWriteReplies,
    /// Writes are stored, then the connection is closed without a reply.
    DropOnWrite,
    /// Writes are neither stored nor answered (the device never took the value).
    DiscardWrites,
    /// Writes are answered as if they were done, and not stored (a device that clamps or ignores them silently).
    AcknowledgeWithoutStoring,
}

#[derive(Default)]
struct State {
    coils: HashMap<u16, bool>,
    discrete: HashMap<u16, bool>,
    holding: HashMap<u16, u16>,
    input: HashMap<u16, u16>,
    behaviour: SlaveBehaviour,
    /// The basic device identification objects (id, text) FC43/14 answers with; none = "illegal function".
    identity: Vec<(u8, String)>,
    /// Every request: when it arrived and the unit id it asked for (a test gives each client its own unit id).
    log: Vec<(std::time::Instant, u8)>,
}

pub struct ModbusSlave {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
    task: JoinHandle<()>,
}

fn is_write(fc: u8) -> bool {
    matches!(fc, 5 | 6 | 15 | 16 | 22)
}

impl ModbusSlave {
    /// A Modbus TCP slave on a free loopback port.
    pub async fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let state = Arc::new(Mutex::new(State::default()));
        let st = state.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let st = st.clone();
                tokio::spawn(async move {
                    loop {
                        let mut head = [0u8; 7];
                        if sock.read_exact(&mut head).await.is_err() {
                            return;
                        }
                        let len = usize::from(u16::from_be_bytes([head[4], head[5]]));
                        let mut pdu = vec![0u8; len.saturating_sub(1)];
                        if sock.read_exact(&mut pdu).await.is_err() || pdu.is_empty() {
                            return;
                        }
                        let (reply, close) = {
                            let mut s = st.lock().unwrap_or_else(|e| e.into_inner());
                            s.log.push((std::time::Instant::now(), head[6]));
                            handle(&mut s, &pdu)
                        };
                        let Some(reply) = reply else {
                            if close {
                                return;
                            }
                            continue;
                        };
                        let mut out = Vec::with_capacity(7 + reply.len());
                        out.extend_from_slice(&head[..4]);
                        out.extend_from_slice(&((reply.len() + 1) as u16).to_be_bytes());
                        out.push(head[6]);
                        out.extend_from_slice(&reply);
                        if sock.write_all(&out).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        Ok(Self { addr, state, task })
    }

    /// A Modbus RTU slave on a free loopback port: RTU frames on a TCP socket. It answers the unit ids in `units` and
    /// stays silent for any other (as a serial bus does); a request for unit 0 (broadcast) is carried out and never
    /// answered; a frame whose CRC is wrong is dropped without a word.
    pub async fn start_rtu(units: &[u8]) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let state = Arc::new(Mutex::new(State::default()));
        let units: Arc<Vec<u8>> = Arc::new(units.to_vec());
        let st = state.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else { break };
                tokio::spawn(serve_rtu(sock, st.clone(), units.clone()));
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

    /// Every request so far: its time and unit id.
    pub fn requests(&self) -> Vec<(std::time::Instant, u8)> {
        self.with(|s| s.log.clone())
    }

    pub fn set_behaviour(&self, b: SlaveBehaviour) {
        self.with(|s| s.behaviour = b);
    }

    /// What FC43/14 (read device identification) answers: objects `(id, text)`, such as `(0, "vendor")`,
    /// `(1, "product code")`, `(2, "revision")`. Without it the slave answers "illegal function".
    pub fn set_identity(&self, objects: &[(u8, &str)]) {
        self.with(|s| s.identity = objects.iter().map(|(id, v)| (*id, (*v).to_string())).collect());
    }
    pub fn set_holding(&self, addr: u16, v: u16) {
        self.with(|s| s.holding.insert(addr, v));
    }
    pub fn holding(&self, addr: u16) -> u16 {
        self.with(|s| s.holding.get(&addr).copied().unwrap_or(0))
    }
    pub fn set_coil(&self, addr: u16, v: bool) {
        self.with(|s| s.coils.insert(addr, v));
    }
    pub fn coil(&self, addr: u16) -> bool {
        self.with(|s| s.coils.get(&addr).copied().unwrap_or(false))
    }
    pub fn set_discrete(&self, addr: u16, v: bool) {
        self.with(|s| s.discrete.insert(addr, v));
    }
    pub fn set_input(&self, addr: u16, v: u16) {
        self.with(|s| s.input.insert(addr, v));
    }
}

impl Drop for ModbusSlave {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// One RTU-over-TCP connection: whole frames are taken off the stream by their function code, checked by CRC and
/// answered with the registers shared by every connection.
async fn serve_rtu(mut sock: tokio::net::TcpStream, st: Arc<Mutex<State>>, units: Arc<Vec<u8>>) {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 256];
    loop {
        let n = match sock.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..n]);
        while buf.len() >= 2 {
            let need = crate::rtu::request_len(&buf);
            if buf.len() < need {
                break;
            }
            let frame: Vec<u8> = buf.drain(..need).collect();
            let (body, crc) = frame.split_at(need - 2);
            if u16::from_le_bytes([crc[0], crc[1]]) != crate::rtu::crc16(body) || body.len() < 2 {
                continue; // line noise: silence
            }
            let unit = body[0];
            let (reply, close) = {
                let mut s = st.lock().unwrap_or_else(|e| e.into_inner());
                s.log.push((std::time::Instant::now(), unit));
                if unit != 0 && !units.contains(&unit) {
                    (None, false) // nobody there: silence, like a serial bus
                } else {
                    let (reply, close) = handle(&mut s, &body[1..]);
                    // a broadcast is carried out and never answered
                    (if unit == 0 { None } else { reply }, close)
                }
            };
            match reply {
                None if close => return,
                None => {}
                Some(pdu) => {
                    let mut out = vec![unit];
                    out.extend_from_slice(&pdu);
                    if sock.write_all(&crate::rtu::with_crc(out)).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

impl State {
    /// A copy of the registers with the default behaviour, to compute the answer of a write that is not stored.
    fn scratch(&self) -> State {
        State {
            coils: self.coils.clone(),
            discrete: self.discrete.clone(),
            holding: self.holding.clone(),
            input: self.input.clone(),
            behaviour: SlaveBehaviour::Normal,
            identity: Vec::new(),
            log: Vec::new(),
        }
    }
}

fn exception(fc: u8, code: u8) -> Option<Vec<u8>> {
    Some(vec![fc | 0x80, code])
}

fn be(pdu: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([pdu[at], pdu[at + 1]])
}

/// The reply PDU (`None`: no reply) and whether to close the connection.
fn handle(s: &mut State, pdu: &[u8]) -> (Option<Vec<u8>>, bool) {
    let fc = pdu[0];
    if is_write(fc) {
        match s.behaviour {
            SlaveBehaviour::RejectWrites(code) => return (exception(fc, code), false),
            SlaveBehaviour::DiscardWrites => return (None, false),
            SlaveBehaviour::AcknowledgeWithoutStoring => return (handle(&mut s.scratch(), pdu).0, false),
            SlaveBehaviour::Normal | SlaveBehaviour::SwallowWriteReplies | SlaveBehaviour::DropOnWrite => {}
        }
    }
    let reply = match fc {
        1 | 2 if pdu.len() >= 5 => {
            let (a, n) = (be(pdu, 1), be(pdu, 3));
            let bits: Vec<bool> = (0..n)
                .map(|i| {
                    let map = if fc == 1 { &s.coils } else { &s.discrete };
                    map.get(&a.wrapping_add(i)).copied().unwrap_or(false)
                })
                .collect();
            let mut bytes = vec![0u8; usize::from(n).div_ceil(8)];
            for (i, b) in bits.iter().enumerate() {
                if *b {
                    bytes[i / 8] |= 1 << (i % 8);
                }
            }
            let mut r = vec![fc, bytes.len() as u8];
            r.extend(bytes);
            Some(r)
        }
        3 | 4 if pdu.len() >= 5 => {
            let (a, n) = (be(pdu, 1), be(pdu, 3));
            let mut r = vec![fc, (n * 2) as u8];
            for i in 0..n {
                let map = if fc == 3 { &s.holding } else { &s.input };
                r.extend(map.get(&a.wrapping_add(i)).copied().unwrap_or(0).to_be_bytes());
            }
            Some(r)
        }
        5 if pdu.len() >= 5 => {
            let (a, v) = (be(pdu, 1), be(pdu, 3));
            if v != 0x0000 && v != 0xFF00 {
                return (exception(fc, 3), false);
            }
            s.coils.insert(a, v == 0xFF00);
            Some(pdu[..5].to_vec())
        }
        6 if pdu.len() >= 5 => {
            s.holding.insert(be(pdu, 1), be(pdu, 3));
            Some(pdu[..5].to_vec())
        }
        15 if pdu.len() >= 6 => {
            let (a, n) = (be(pdu, 1), be(pdu, 3));
            for i in 0..n {
                let bit = pdu.get(6 + usize::from(i) / 8).is_some_and(|b| b >> (i % 8) & 1 == 1);
                s.coils.insert(a.wrapping_add(i), bit);
            }
            Some(pdu[..5].to_vec())
        }
        16 if pdu.len() >= 6 => {
            let (a, n) = (be(pdu, 1), be(pdu, 3));
            for i in 0..n {
                let at = 6 + usize::from(i) * 2;
                if at + 1 < pdu.len() {
                    s.holding.insert(a.wrapping_add(i), be(pdu, at));
                }
            }
            Some(pdu[..5].to_vec())
        }
        // read device identification, basic stream: conformity level 1, nothing more follows
        43 if pdu.len() >= 4 && pdu[1] == 0x0E && !s.identity.is_empty() => {
            let mut r = vec![fc, 0x0E, pdu[2], 0x01, 0x00, 0x00, s.identity.len() as u8];
            for (id, text) in &s.identity {
                r.extend([*id, text.len() as u8]);
                r.extend(text.as_bytes());
            }
            Some(r)
        }
        22 if pdu.len() >= 7 => {
            let (a, and, or) = (be(pdu, 1), be(pdu, 3), be(pdu, 5));
            let cur = s.holding.get(&a).copied().unwrap_or(0);
            s.holding.insert(a, (cur & and) | (or & !and));
            Some(pdu[..7].to_vec())
        }
        _ => exception(fc, 1),
    };
    if is_write(fc) {
        match s.behaviour {
            SlaveBehaviour::SwallowWriteReplies => return (None, false),
            SlaveBehaviour::DropOnWrite => return (None, true),
            _ => {}
        }
    }
    (reply, false)
}
