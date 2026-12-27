//! A TCP proxy that parses the client-to-server direction and counts the requests it carries: Modbus TCP or Modbus RTU
//! frames by function code, EtherNet/IP CIP requests by service code, MELSEC MC 3E frames by command, or S7 PDUs by job function. Bytes are
//! forwarded as they came; counting never changes what the server sees.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::lock;

/// Function codes that only read (Modbus read coils, discrete inputs, holding, input registers, device identification).
pub const READ_FCS: [u8; 5] = [1, 2, 3, 4, 43];
/// What the proxy records for a MELSEC MC 3E request, one byte each: the batch read (0401), read CPU model (0101), the
/// batch write (1401), or [`MC_OTHER`] for any other command. The exact (command, subcommand) is in
/// [`CountingProxy::mc_commands`].
pub const MC_READ: u8 = 0x04;
pub const MC_CPU_MODEL: u8 = 0x01;
pub const MC_WRITE: u8 = 0x14;
pub const MC_OTHER: u8 = 0xFF;
/// What the proxy records for an S7 PDU: the function of a job (setup communication F0, read var 04, write var 05, and any
/// other as it is), [`S7_SZL`] for the read of a system status list, [`S7_OTHER`] for what is neither.
pub const S7_READ: u8 = 0x04;
pub const S7_WRITE: u8 = 0x05;
pub const S7_SETUP: u8 = 0xF0;
pub const S7_SZL: u8 = 0x44;
pub const S7_OTHER: u8 = 0xFF;
/// CIP services that only read: Get Attributes All, Get Attribute List, Multiple Service Packet (its members are
/// counted on their own), Get Attribute Single, Read Tag, Read Tag Fragmented, Get Instance Attribute List.
pub const READ_SERVICES: [u8; 7] = [0x01, 0x03, 0x0A, 0x0E, 0x4C, 0x52, 0x55];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Protocol {
    Modbus,
    ModbusRtu,
    Eip,
    Mc,
    S7,
}

pub struct CountingProxy {
    addr: SocketAddr,
    frames: Arc<Mutex<Vec<u8>>>,
    commands: Arc<Mutex<Vec<(u16, u16)>>>,
    protocol: Protocol,
    task: JoinHandle<()>,
}

/// Take every whole Modbus TCP frame off `pending`; the function codes.
fn modbus_frames(pending: &mut Vec<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    while pending.len() >= 8 {
        let len = usize::from(u16::from_be_bytes([pending[4], pending[5]]));
        if pending.len() < 6 + len {
            break;
        }
        out.push(pending[7]);
        pending.drain(..6 + len);
    }
    out
}

/// Take every whole Modbus RTU request off `pending`; the function codes. The CRC is not checked: a frame that is
/// corrupt on the wire is still a frame the engine sent.
fn rtu_frames(pending: &mut Vec<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    while pending.len() >= 2 {
        let need = crate::rtu::request_len(pending);
        if pending.len() < need {
            break;
        }
        out.push(pending[1]);
        pending.drain(..need);
    }
    out
}

/// Take every whole MC 3E request off `pending`: the class of each (see [`MC_READ`]) and its (command, subcommand).
fn mc_frames(pending: &mut Vec<u8>) -> Vec<(u8, (u16, u16))> {
    let mut out = Vec::new();
    while pending.len() >= 9 {
        let len = usize::from(u16::from_le_bytes([pending[7], pending[8]]));
        if pending.len() < 9 + len {
            break;
        }
        let frame: Vec<u8> = pending.drain(..9 + len).collect();
        let cmd = if frame.len() >= 15 {
            (u16::from_le_bytes([frame[11], frame[12]]), u16::from_le_bytes([frame[13], frame[14]]))
        } else {
            (0, 0)
        };
        let class = match cmd.0 {
            0x0401 => MC_READ,
            0x0101 => MC_CPU_MODEL,
            0x1401 => MC_WRITE,
            _ => MC_OTHER,
        };
        out.push((class, cmd));
    }
    out
}

/// Take every whole TPKT frame off `pending`: the class of each S7 PDU in them (see [`S7_READ`]). The connection request and
/// the disconnect are not S7 and are not counted.
fn s7_frames(pending: &mut Vec<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    while pending.len() >= 4 {
        let len = usize::from(u16::from_be_bytes([pending[2], pending[3]])).max(4);
        if pending.len() < len {
            break;
        }
        let frame: Vec<u8> = pending.drain(..len).collect();
        if matches!(frame.get(5), Some(0xE0 | 0x80)) {
            continue;
        }
        // TPKT (4), COTP data (3), then the PDU: its type at 1, and the function of a job at 10
        out.push(match (frame.get(8), frame.get(17)) {
            (Some(1), Some(function)) => *function,
            (Some(7), _) if frame.get(22).is_some_and(|g| g & 0x0F == 4) && frame.get(23) == Some(&1) => S7_SZL,
            _ => S7_OTHER,
        });
    }
    out
}

/// Take the first whole EtherNet/IP encapsulation frame off `pending`.
fn next_eip_frame(pending: &mut Vec<u8>) -> Option<Vec<u8>> {
    if pending.len() < 24 {
        return None;
    }
    let len = usize::from(u16::from_le_bytes([pending[2], pending[3]]));
    (pending.len() >= 24 + len).then(|| pending.drain(..24 + len).collect())
}

/// Every whole frame off `pending`; the CIP service codes of the requests in them (those to the Connection Manager,
/// which open and close the connection, are not counted).
fn eip_frames(pending: &mut Vec<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(frame) = next_eip_frame(pending) {
        eip_codes(&frame, &mut out);
    }
    out
}

fn eip_codes(frame: &[u8], out: &mut Vec<u8>) {
    {
        let command = u16::from_le_bytes([frame[0], frame[1]]);
        if (command == 0x6F || command == 0x70) && frame.len() >= 32 {
            let items = usize::from(u16::from_le_bytes([frame[30], frame[31]]));
            let mut at = 32;
            for _ in 0..items {
                if at + 4 > frame.len() {
                    break;
                }
                let (kind, n) = (
                    u16::from_le_bytes([frame[at], frame[at + 1]]),
                    usize::from(u16::from_le_bytes([frame[at + 2], frame[at + 3]])),
                );
                let body = &frame[(at + 4).min(frame.len())..(at + 4 + n).min(frame.len())];
                match kind {
                    0x00B2 => cip_requests(body, out),
                    0x00B1 if body.len() > 2 => cip_requests(&body[2..], out),
                    _ => {}
                }
                at += 4 + n;
            }
        }
    }
}

/// One CIP request (and the requests inside a Multiple Service Packet).
fn cip_requests(req: &[u8], out: &mut Vec<u8>) {
    if req.len() < 2 {
        return;
    }
    let service = req[0];
    let path_len = usize::from(req[1]) * 2;
    let path = req.get(2..2 + path_len).unwrap_or(&[]);
    // Forward Open / Close and Unconnected Send go to the Connection Manager (class 0x06)
    if path.starts_with(&[0x20, 0x06]) {
        return;
    }
    out.push(service);
    if service == 0x0A {
        let data = req.get(2 + path_len..).unwrap_or(&[]);
        if data.len() < 2 {
            return;
        }
        let n = usize::from(u16::from_le_bytes([data[0], data[1]]));
        let offsets: Vec<usize> = (0..n)
            .filter_map(|i| data.get(2 + 2 * i..4 + 2 * i).map(|b| usize::from(u16::from_le_bytes([b[0], b[1]]))))
            .collect();
        for (i, start) in offsets.iter().enumerate() {
            let end = offsets.get(i + 1).copied().unwrap_or(data.len());
            if let Some(member) = data.get(*start..end) {
                cip_requests(member, out);
            }
        }
    }
}

impl CountingProxy {
    /// Listen on a free loopback port and forward every connection to the Modbus TCP server at `upstream`.
    pub async fn start(upstream: SocketAddr) -> std::io::Result<Self> {
        Self::launch(upstream, Protocol::Modbus).await
    }

    /// The same for an EtherNet/IP (CIP) server: counts CIP service codes.
    pub async fn start_eip(upstream: SocketAddr) -> std::io::Result<Self> {
        Self::launch(upstream, Protocol::Eip).await
    }

    /// The same for a Modbus RTU server reached over TCP (RTU frames on a socket): counts function codes.
    pub async fn start_rtu(upstream: SocketAddr) -> std::io::Result<Self> {
        Self::launch(upstream, Protocol::ModbusRtu).await
    }

    /// The same for a MELSEC MC 3E server over TCP: counts requests by class ([`MC_READ`], [`MC_CPU_MODEL`],
    /// [`MC_WRITE`], [`MC_OTHER`]); the exact command and subcommand are in [`CountingProxy::mc_commands`].
    pub async fn start_mc(upstream: SocketAddr) -> std::io::Result<Self> {
        Self::launch(upstream, Protocol::Mc).await
    }

    /// The same for a Siemens S7 CPU (ISO-on-TCP): counts S7 PDUs by class ([`S7_READ`], [`S7_WRITE`], [`S7_SETUP`],
    /// [`S7_SZL`], [`S7_OTHER`]).
    pub async fn start_s7(upstream: SocketAddr) -> std::io::Result<Self> {
        Self::launch(upstream, Protocol::S7).await
    }

    async fn launch(upstream: SocketAddr, protocol: Protocol) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let frames = Arc::new(Mutex::new(Vec::new()));
        let commands = Arc::new(Mutex::new(Vec::new()));
        let seen = frames.clone();
        let seen_commands = commands.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((client, _)) = listener.accept().await else { break };
                let seen = seen.clone();
                let seen_commands = seen_commands.clone();
                tokio::spawn(async move {
                    let Ok(server) = TcpStream::connect(upstream).await else { return };
                    let (mut cr, mut cw) = client.into_split();
                    let (mut sr, mut sw) = server.into_split();
                    let up = async move {
                        let mut pending: Vec<u8> = Vec::new();
                        let mut buf = [0u8; 4096];
                        while let Ok(n) = cr.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            pending.extend_from_slice(&buf[..n]);
                            // count only whole frames; the bytes are forwarded as they came
                            let codes = match protocol {
                                Protocol::Modbus => modbus_frames(&mut pending),
                                Protocol::ModbusRtu => rtu_frames(&mut pending),
                                Protocol::Eip => eip_frames(&mut pending),
                                Protocol::S7 => s7_frames(&mut pending),
                                Protocol::Mc => {
                                    let found = mc_frames(&mut pending);
                                    lock(&seen_commands).extend(found.iter().map(|(_, c)| *c));
                                    found.into_iter().map(|(class, _)| class).collect()
                                }
                            };
                            lock(&seen).extend(codes);
                            if sw.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    };
                    let down = async move {
                        let mut buf = [0u8; 4096];
                        while let Ok(n) = sr.read(&mut buf).await {
                            if n == 0 || cw.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    };
                    tokio::select! { _ = up => {}, _ = down => {} }
                });
            }
        });
        Ok(Self { addr, frames, commands, protocol, task })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Every request seen, by function code (Modbus) or CIP service code (EtherNet/IP), in order.
    pub fn frames(&self) -> Vec<u8> {
        lock(&self.frames).clone()
    }

    /// MC 3E only: the (command, subcommand) of every request seen, in order.
    pub fn mc_commands(&self) -> Vec<(u16, u16)> {
        lock(&self.commands).clone()
    }

    pub fn count(&self, code: u8) -> usize {
        self.frames().iter().filter(|f| **f == code).count()
    }

    fn is_read(&self, code: u8) -> bool {
        match self.protocol {
            Protocol::Modbus | Protocol::ModbusRtu => READ_FCS.contains(&code),
            Protocol::Eip => READ_SERVICES.contains(&code),
            Protocol::Mc => code == MC_READ || code == MC_CPU_MODEL,
            Protocol::S7 => [S7_READ, S7_SETUP, S7_SZL].contains(&code),
        }
    }

    /// Requests that are not a read: any function (service) code outside the read list of the protocol.
    pub fn non_read_frames(&self) -> Vec<u8> {
        self.frames().into_iter().filter(|f| !self.is_read(*f)).collect()
    }

    pub fn reads(&self) -> usize {
        self.frames().iter().filter(|f| self.is_read(**f)).count()
    }
}

impl Drop for CountingProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rr(cip: &[u8]) -> Vec<u8> {
        // SendRRData: handle, timeout, 2 items (null address, unconnected data)
        let mut body = vec![0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0xB2, 0];
        body.extend((cip.len() as u16).to_le_bytes());
        body.extend(cip);
        let mut f = vec![0x6F, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        f[2..4].copy_from_slice(&(body.len() as u16).to_le_bytes());
        f.extend(body);
        f
    }

    fn unit(cip: &[u8]) -> Vec<u8> {
        let mut data = vec![1, 0];
        data.extend(cip);
        let mut body = vec![0, 0, 0, 0, 0, 0, 2, 0, 0xA1, 0, 4, 0, 1, 2, 3, 4, 0xB1, 0];
        body.extend((data.len() as u16).to_le_bytes());
        body.extend(data);
        let mut f = vec![0x70, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        f[2..4].copy_from_slice(&(body.len() as u16).to_le_bytes());
        f.extend(body);
        f
    }

    #[test]
    fn cip_services_are_found_at_the_top_level_and_inside_a_multiple_service_packet() {
        // Read Tag "A": 4C, 2 words of path (0x91 len 'A' pad), 1 element
        let read = vec![0x4C, 2, 0x91, 1, b'A', 0, 1, 0];
        let write = vec![0x4D, 2, 0x91, 1, b'A', 0, 0xC4, 0, 1, 0, 5, 0, 0, 0];
        // Multiple Service Packet holding both
        let mut msp = vec![0x0A, 2, 0x20, 0x02, 0x24, 0x01, 2, 0];
        let first = 2 + 4; // count + two offsets
        msp.extend((first as u16).to_le_bytes());
        msp.extend(((first + read.len()) as u16).to_le_bytes());
        msp.extend(&read);
        msp.extend(&write);
        let mut pending = Vec::new();
        pending.extend(unit(&read));
        pending.extend(rr(&write));
        pending.extend(unit(&msp));
        // Forward Open goes to the Connection Manager and is not counted
        pending.extend(rr(&[0x54, 2, 0x20, 0x06, 0x24, 0x01, 0, 0]));
        assert_eq!(eip_frames(&mut pending), [0x4C, 0x4D, 0x0A, 0x4C, 0x4D]);
        assert!(pending.is_empty());
        // a frame split in two is counted once, when it is whole
        let whole = unit(&write);
        let mut half = whole[..30].to_vec();
        assert!(eip_frames(&mut half).is_empty());
        half.extend(&whole[30..]);
        assert_eq!(eip_frames(&mut half), [0x4D]);
    }

    #[test]
    fn rtu_frames_are_counted_whole_whatever_the_segmentation() {
        let read = crate::rtu::with_crc(vec![1, 3, 0, 0, 0, 1]);
        let write = crate::rtu::with_crc(vec![1, 16, 0, 9, 0, 2, 4, 0, 0, 0x3F, 0xC0]);
        let mut p = Vec::new();
        p.extend(&read);
        p.extend(&write[..8]); // the write is cut in the middle of its data
        assert_eq!(rtu_frames(&mut p), [3]);
        p.extend(&write[8..]);
        p.extend(crate::rtu::with_crc(vec![2, 6, 0, 1, 0, 7]));
        assert_eq!(rtu_frames(&mut p), [16, 6]);
        assert!(p.is_empty());
    }

    #[test]
    fn mc_frames_are_classified_by_command() {
        let frame = |cmd: u16, sub: u16, data: &[u8]| {
            let mut f = vec![0x50, 0, 0, 0xFF, 0xFF, 3, 0];
            f.extend(((6 + data.len()) as u16).to_le_bytes());
            f.extend([4, 0]);
            f.extend(cmd.to_le_bytes());
            f.extend(sub.to_le_bytes());
            f.extend(data);
            f
        };
        let mut p = Vec::new();
        p.extend(frame(0x0401, 0, &[100, 0, 0, 0xA8, 1, 0]));
        p.extend(frame(0x0101, 0, &[]));
        let write = frame(0x1401, 0, &[100, 0, 0, 0xA8, 1, 0, 5, 0]);
        p.extend(&write[..12]); // the write is cut in the middle
        let got = mc_frames(&mut p);
        assert_eq!(got.iter().map(|g| g.0).collect::<Vec<_>>(), [MC_READ, MC_CPU_MODEL]);
        p.extend(&write[12..]);
        p.extend(frame(0x1002, 0, &[0, 0]));
        let got = mc_frames(&mut p);
        assert_eq!(got, [(MC_WRITE, (0x1401, 0)), (MC_OTHER, (0x1002, 0))]);
    }

    #[test]
    fn s7_pdus_are_classified_by_function() {
        let frame = |pdu: &[u8]| {
            let mut f = vec![3, 0, 0, (7 + pdu.len()) as u8, 2, 0xF0, 0x80];
            f.extend(pdu);
            f
        };
        let job = |function: u8| frame(&[0x32, 1, 0, 0, 0, 1, 0, 2, 0, 0, function, 1]);
        let userdata =
            |group: u8, sub: u8| frame(&[0x32, 7, 0, 0, 0, 1, 0, 8, 0, 0, 0, 1, 0x12, 4, 0x11, group, sub, 0]);
        let mut p = vec![3, 0, 0, 7, 6, 0xE0, 0]; // the connection request
        for f in [job(0xF0), job(4), userdata(0x44, 1), userdata(0x47, 1), userdata(0x44, 2), job(0x29)] {
            p.extend(f);
        }
        let write = job(5);
        p.extend(&write[..9]); // the write is cut in the middle
        assert_eq!(s7_frames(&mut p), [S7_SETUP, S7_READ, S7_SZL, S7_OTHER, S7_OTHER, 0x29]);
        p.extend(&write[9..]);
        assert_eq!(s7_frames(&mut p), [S7_WRITE]);
        assert!(p.is_empty());
    }

    #[test]
    fn modbus_frames_are_counted_whole() {
        let mut p = vec![0, 1, 0, 0, 0, 6, 1, 3, 0, 0, 0, 1, 0, 2, 0, 0, 0, 6, 1, 6, 0, 0];
        assert_eq!(modbus_frames(&mut p), [3]);
        p.extend([0, 5]);
        assert_eq!(modbus_frames(&mut p), [6]);
    }
}
