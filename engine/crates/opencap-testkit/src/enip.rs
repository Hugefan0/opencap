//! A small generic EtherNet/IP device (a drive or an I/O block's explicit messaging server over TCP on loopback) for tests:
//! assembly instances and attributes of any object that answer Get_Attribute_Single and Get_Attributes_All through
//! SendRRData (unconnected messaging), the Identity object (class 0x01 instance 1) and the faults a real device has:
//! refused attributes, requests never answered, delays, a closed connection, frames of the test's own making.
//!
//! It has **its own encapsulation and CIP parser**, written from ODVA's public description of the encapsulation protocol and
//! the CIP common services and not shared with the driver, so the two can disagree.
//!
//! The device cannot be changed from the network: every service but 0x0E and 0x01 is counted and refused with `service not
//! supported` (0x08), every encapsulation command but RegisterSession, UnregisterSession and SendRRData is counted and
//! refused with status 1. [`Counters`] and `services()` say what a client sent.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const CLASS_IDENTITY: u16 = 0x01;
pub const CLASS_ASSEMBLY: u16 = 0x04;
const SERVICE_GET_ALL: u8 = 0x01;
const SERVICE_GET_SINGLE: u8 = 0x0E;

#[derive(Debug, Clone)]
pub struct EnipOptions {
    pub vendor_id: u16,
    pub device_type: u16,
    pub product_code: u16,
    pub revision: (u8, u8),
    pub status: u16,
    pub serial: u32,
    pub product_name: String,
}

impl Default for EnipOptions {
    fn default() -> Self {
        Self {
            vendor_id: 1,
            device_type: 2,
            product_code: 43,
            revision: (3, 11),
            status: 0x0030,
            serial: 0x00C0_FFEE,
            product_name: "PowerFlex 525".into(),
        }
    }
}

/// What the device has seen.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counters {
    /// RegisterSession commands.
    pub sessions: u64,
    /// SendRRData commands.
    pub rr_data: u64,
    /// Get_Attribute_Single and Get_Attributes_All.
    pub reads: u64,
    /// Requests of any other service (the driver never sends one; the device refuses it).
    pub other_services: u64,
    /// Encapsulation commands other than 0x65, 0x66, 0x6F.
    pub other_commands: u64,
    /// SendRRData with a session handle the device did not give.
    pub bad_session: u64,
}

impl Counters {
    /// Everything that is not a read, a session or its end.
    pub fn not_reads(&self) -> u64 {
        self.other_services + self.other_commands
    }
}

struct State {
    attrs: BTreeMap<(u16, u32, u16), Vec<u8>>,
    /// A refusal for one attribute: the general status to answer.
    refused: BTreeMap<(u16, u32, u16), u8>,
    counters: Counters,
    by_service: BTreeMap<u8, u64>,
    by_command: BTreeMap<u16, u64>,
    /// Every read as `(service, class, instance, attribute)`; attribute 0 for Get_Attributes_All.
    reads: Vec<(u8, u16, u32, u16)>,
    next_session: u32,
    sessions: Vec<u32>,
    silent: bool,
    drop_next: usize,
}

pub struct EnipSim {
    state: Arc<Mutex<State>>,
    port: u16,
    delay_ms: Arc<AtomicU64>,
    epoch: tokio::sync::watch::Sender<u64>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for EnipSim {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn identity_attrs(o: &EnipOptions) -> Vec<(u16, Vec<u8>)> {
    let mut name = vec![o.product_name.len() as u8];
    name.extend_from_slice(o.product_name.as_bytes());
    vec![
        (1, o.vendor_id.to_le_bytes().to_vec()),
        (2, o.device_type.to_le_bytes().to_vec()),
        (3, o.product_code.to_le_bytes().to_vec()),
        (4, vec![o.revision.0, o.revision.1]),
        (5, o.status.to_le_bytes().to_vec()),
        (6, o.serial.to_le_bytes().to_vec()),
        (7, name),
    ]
}

/// Parse a CIP path of logical segments (8, 16 and 32 bit class, instance and attribute ids).
fn parse_path(p: &[u8]) -> Option<(u16, u32, Option<u16>)> {
    let (mut class, mut instance, mut attr) = (None, None, None);
    let mut i = 0;
    while i < p.len() {
        let seg = p[i];
        match seg {
            0x20 => {
                class = Some(u16::from(*p.get(i + 1)?));
                i += 2;
            }
            0x21 => {
                class = Some(u16::from_le_bytes([*p.get(i + 2)?, *p.get(i + 3)?]));
                i += 4;
            }
            0x24 => {
                instance = Some(u32::from(*p.get(i + 1)?));
                i += 2;
            }
            0x25 => {
                instance = Some(u32::from(u16::from_le_bytes([*p.get(i + 2)?, *p.get(i + 3)?])));
                i += 4;
            }
            0x26 => {
                instance = Some(u32::from_le_bytes(p.get(i + 2..i + 6)?.try_into().ok()?));
                i += 6;
            }
            0x30 => {
                attr = Some(u16::from(*p.get(i + 1)?));
                i += 2;
            }
            0x31 => {
                attr = Some(u16::from_le_bytes([*p.get(i + 2)?, *p.get(i + 3)?]));
                i += 4;
            }
            _ => return None,
        }
    }
    Some((class?, instance?, attr))
}

fn cip_reply(service: u8, status: u8, data: &[u8]) -> Vec<u8> {
    let mut r = vec![service | 0x80, 0, status, 0];
    r.extend_from_slice(data);
    r
}

fn encap(command: u16, session: u32, status: u32, context: [u8; 8], payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::new();
    f.extend_from_slice(&command.to_le_bytes());
    f.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    f.extend_from_slice(&session.to_le_bytes());
    f.extend_from_slice(&status.to_le_bytes());
    f.extend_from_slice(&context);
    f.extend_from_slice(&0u32.to_le_bytes());
    f.extend_from_slice(payload);
    f
}

/// SendRRData's payload around a CIP reply: interface handle, timeout, a null address item and the data item.
fn rr_payload(cip: &[u8]) -> Vec<u8> {
    let mut p = vec![0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0xB2, 0];
    p.extend_from_slice(&(cip.len() as u16).to_le_bytes());
    p.extend_from_slice(cip);
    p
}

impl State {
    /// The CIP reply to one request message.
    fn answer(&mut self, msg: &[u8]) -> Vec<u8> {
        let service = msg.first().copied().unwrap_or(0);
        *self.by_service.entry(service).or_default() += 1;
        if service != SERVICE_GET_SINGLE && service != SERVICE_GET_ALL {
            self.counters.other_services += 1;
            return cip_reply(service, 0x08, &[]);
        }
        let words = usize::from(msg.get(1).copied().unwrap_or(0));
        let Some((class, instance, attr)) = msg.get(2..2 + 2 * words).and_then(parse_path) else {
            return cip_reply(service, 0x04, &[]);
        };
        self.counters.reads += 1;
        self.reads.push((service, class, instance, attr.unwrap_or(0)));
        if service == SERVICE_GET_SINGLE {
            let Some(attr) = attr else { return cip_reply(service, 0x04, &[]) };
            if let Some(status) = self.refused.get(&(class, instance, attr)) {
                return cip_reply(service, *status, &[]);
            }
            return match self.attrs.get(&(class, instance, attr)) {
                Some(d) => cip_reply(service, 0, d),
                None => self.missing(service, class, instance),
            };
        }
        let all: Vec<u8> = self
            .attrs
            .range((class, instance, 0)..=(class, instance, u16::MAX))
            .flat_map(|(_, d)| d.iter().copied())
            .collect();
        if all.is_empty() {
            return self.missing(service, class, instance);
        }
        cip_reply(service, 0, &all)
    }

    /// No class (path destination unknown), no instance (object does not exist) or no attribute (not supported).
    fn missing(&self, service: u8, class: u16, instance: u32) -> Vec<u8> {
        if !self.attrs.keys().any(|(c, _, _)| *c == class) {
            return cip_reply(service, 0x05, &[]);
        }
        if !self.attrs.keys().any(|(c, i, _)| *c == class && *i == instance) {
            return cip_reply(service, 0x16, &[]);
        }
        cip_reply(service, 0x14, &[])
    }
}

impl EnipSim {
    pub async fn start(opts: EnipOptions) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let mut attrs = BTreeMap::new();
        for (a, d) in identity_attrs(&opts) {
            attrs.insert((CLASS_IDENTITY, 1, a), d);
        }
        let state = Arc::new(Mutex::new(State {
            attrs,
            refused: BTreeMap::new(),
            counters: Counters::default(),
            by_service: BTreeMap::new(),
            by_command: BTreeMap::new(),
            reads: Vec::new(),
            next_session: 0x0100_0001,
            sessions: Vec::new(),
            silent: false,
            drop_next: 0,
        }));
        let delay_ms = Arc::new(AtomicU64::new(0));
        let (epoch, _) = tokio::sync::watch::channel(0u64);
        let (st, dl, ep) = (state.clone(), delay_ms.clone(), epoch.clone());
        let task = tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else { break };
                tokio::spawn(serve(sock, st.clone(), dl.clone(), ep.subscribe()));
            }
        });
        Ok(Self { state, port, delay_ms, epoch, task })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.state.lock().expect("sim state"))
    }

    /// The data of an assembly instance (attribute 3).
    pub fn set_assembly(&self, instance: u32, data: &[u8]) {
        self.set_attribute(CLASS_ASSEMBLY, instance, 3, data);
    }

    /// An attribute of any object; its class and instance exist from now on.
    pub fn set_attribute(&self, class: u16, instance: u32, attribute: u16, data: &[u8]) {
        self.with(|s| {
            s.attrs.insert((class, instance, attribute), data.to_vec());
        });
    }

    pub fn remove_attribute(&self, class: u16, instance: u32, attribute: u16) {
        self.with(|s| {
            s.attrs.remove(&(class, instance, attribute));
        });
    }

    /// Answer Get_Attribute_Single for this attribute with a general status (for example 0x0F, privilege violation).
    pub fn refuse_attribute(&self, class: u16, instance: u32, attribute: u16, status: u8) {
        self.with(|s| {
            s.refused.insert((class, instance, attribute), status);
        });
    }

    /// Read requests but never answer them (a device that hangs).
    pub fn silence(&self, on: bool) {
        self.with(|s| s.silent = on);
    }

    /// Close the connection at the next request that comes `n` requests from now (0: the next one).
    pub fn drop_after(&self, n: usize) {
        self.with(|s| s.drop_next = n + 1);
    }

    /// Milliseconds every answer is held back.
    pub fn set_delay_ms(&self, ms: u64) {
        self.delay_ms.store(ms, Ordering::Relaxed);
    }

    /// Close every open connection.
    pub fn close_connections(&self) {
        self.epoch.send_modify(|e| *e += 1);
    }

    pub fn counters(&self) -> Counters {
        self.with(|s| s.counters.clone())
    }

    /// Every CIP service byte received, with how many.
    pub fn services(&self) -> BTreeMap<u8, u64> {
        self.with(|s| s.by_service.clone())
    }

    /// Every encapsulation command received, with how many.
    pub fn commands(&self) -> BTreeMap<u16, u64> {
        self.with(|s| s.by_command.clone())
    }

    /// Every read as `(service, class, instance, attribute)`, attribute 0 for Get_Attributes_All.
    pub fn reads(&self) -> Vec<(u8, u16, u32, u16)> {
        self.with(|s| s.reads.clone())
    }

    pub fn clear_log(&self) {
        self.with(|s| {
            s.reads.clear();
            s.counters = Counters::default();
            s.by_service.clear();
            s.by_command.clear();
        });
    }
}

async fn serve(
    mut sock: TcpStream,
    state: Arc<Mutex<State>>,
    delay_ms: Arc<AtomicU64>,
    mut epoch: tokio::sync::watch::Receiver<u64>,
) {
    loop {
        let mut head = [0u8; 24];
        tokio::select! {
            r = sock.read_exact(&mut head) => { if r.is_err() { return } }
            _ = epoch.changed() => return,
        }
        let command = u16::from_le_bytes([head[0], head[1]]);
        let len = usize::from(u16::from_le_bytes([head[2], head[3]]));
        let session = u32::from_le_bytes(head[4..8].try_into().expect("4 bytes"));
        let context: [u8; 8] = head[12..20].try_into().expect("8 bytes");
        let mut payload = vec![0u8; len];
        if sock.read_exact(&mut payload).await.is_err() {
            return;
        }
        let reply = {
            let mut s = state.lock().expect("sim state");
            *s.by_command.entry(command).or_default() += 1;
            if s.drop_next > 0 {
                s.drop_next -= 1;
                if s.drop_next == 0 {
                    return;
                }
            }
            match command {
                0x65 => {
                    s.counters.sessions += 1;
                    let id = s.next_session;
                    s.next_session += 1;
                    s.sessions.push(id);
                    Some(encap(0x65, id, 0, context, &[1, 0, 0, 0]))
                }
                0x66 => return,
                0x6F => {
                    s.counters.rr_data += 1;
                    if !s.sessions.contains(&session) {
                        s.counters.bad_session += 1;
                        Some(encap(0x6F, session, 0x64, context, &[]))
                    } else if s.silent {
                        None
                    } else {
                        // interface handle, timeout, item count, then the items
                        let mut at = 8;
                        let mut msg: Option<Vec<u8>> = None;
                        while at + 4 <= payload.len() {
                            let kind = u16::from_le_bytes([payload[at], payload[at + 1]]);
                            let l = usize::from(u16::from_le_bytes([payload[at + 2], payload[at + 3]]));
                            if kind == 0x00B2 {
                                msg = payload.get(at + 4..at + 4 + l).map(<[u8]>::to_vec);
                            }
                            at += 4 + l;
                        }
                        match msg {
                            Some(m) => {
                                let cip = s.answer(&m);
                                Some(encap(0x6F, session, 0, context, &rr_payload(&cip)))
                            }
                            None => Some(encap(0x6F, session, 0x03, context, &[])),
                        }
                    }
                }
                _ => {
                    s.counters.other_commands += 1;
                    Some(encap(command, session, 0x01, context, &[]))
                }
            }
        };
        let ms = delay_ms.load(Ordering::Relaxed);
        if ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        }
        if let Some(r) = reply {
            if sock.write_all(&r).await.is_err() {
                return;
            }
        }
    }
}
