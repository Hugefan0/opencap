//! A running IEC 104 server over a tag store, and a client that speaks raw bytes, for the integration tests.
//! Nothing here uses the codec's encoders: frames are literal octets, written from the standard's layouts.

#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use opentag_core::time::{Span, Timestamp};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

use opentag_core::config::iec104_server::Iec104ServerCfg;
use opentag_core::config::{DType, Device, Tag};
use opentag_core::health::{HealthStatus, State};
use opentag_core::store::{DeviceWriter, TagStore};
use opentag_core::value::{Quality, TagValue, Value};
use opentag_north::plugin::{DeviceStatusReader, NorthContext, NorthPlugin};
use opentag_north::server::Server;
use opentag_north_iec104::{Iec104North, Iec104Status};

/// The source time of the first values: 2026-06-15 12:30:01.500 UTC, a Monday.
pub fn t0() -> Timestamp {
    Timestamp::utc(2026, 6, 15, 12, 30, 1).unwrap() + Span::from_millis(500)
}

/// The CP56Time2a of [`t0`] in UTC: 1500 ms, minute 30, hour 12, day 15 and weekday 1 (Monday), June, 2026.
pub const T0_CP56: &str = "DC 05 1E 0C 2F 06 1A";

pub struct Rig {
    pub port: u16,
    pub store: Arc<TagStore>,
    pub writer: DeviceWriter,
    pub status: Iec104Status,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Rig {
    pub async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }

    pub fn set(&self, tag: &str, v: Value) {
        self.set_at(tag, v, t0());
    }

    pub fn set_at(&self, tag: &str, v: Value, at: Timestamp) {
        let tv = TagValue::new(Some(v), Quality::Good, Some(at));
        assert!(self.writer.update([(tag, &tv)]));
    }

    pub fn set_quality(&self, tag: &str, q: Quality) {
        let tv = TagValue::bad(q, Some(t0()));
        assert!(self.writer.update([(tag, &tv)]));
    }
}

pub fn device() -> Device {
    let tags = vec![
        Tag::new("Level", "40001", DType::Float32),
        Tag::new("Temp", "40003", DType::Int16),
        Tag::new("Run", "00001", DType::Bool),
        Tag::new("Pos", "00002", DType::Bool),
        Tag::new("Count", "40005", DType::Int32),
        Tag::new("Alarm", "00003", DType::Bool),
    ];
    Device::new("SITE/PLC", "SITE", "PLC", "modbus_tcp", "192.0.2.1", 502, tags)
}

pub fn base_cfg() -> Iec104ServerCfg {
    serde_json::from_value(serde_json::json!({
        "enabled": true,
        "map": [
            {"tag": "SITE.PLC.Level", "ioa": 1001, "type": "M_ME_NC_1", "group": 1, "deadband": 0.5},
            {"tag": "SITE.PLC.Temp", "ioa": 1002, "type": "M_ME_NB_1"},
            {"tag": "SITE.PLC.Run", "ioa": 2001, "type": "M_SP_NA_1"},
            {"tag": "SITE.PLC.Pos", "ioa": 2002, "type": "M_DP_NA_1", "group": 1},
            {"tag": "SITE.PLC.Count", "ioa": 3001, "type": "M_IT_NA_1", "group": 2},
            {"tag": "SITE.PLC.Gone", "ioa": 9, "type": "M_SP_NA_1"}
        ]
    }))
    .unwrap()
}

pub async fn rig(edit: impl FnOnce(&mut Iec104ServerCfg)) -> Rig {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let dev = device();
    let store = Arc::new(TagStore::with_options(64, None));
    let writer = store.register(&dev);
    // the first values are in the store before the server subscribes to changes: they are not changes for a master
    for (tag, v) in [
        ("Level", Value::Float(12.5)),
        ("Temp", Value::Int(-40)),
        ("Run", Value::Bool(true)),
        ("Pos", Value::Bool(false)),
        ("Count", Value::Int(123_456)),
    ] {
        let tv = TagValue::new(Some(v), Quality::Good, Some(t0()));
        assert!(writer.update([(tag, &tv)]));
    }
    let mut cfg = base_cfg();
    edit(&mut cfg);
    let north = Iec104North::new(cfg, &[dev]).unwrap().with_listener(listener);
    let status = north.status();
    let st = DeviceStatusReader::new(|_| Some(HealthStatus { state: State::Ok, last_good: None, errors: 0 }));
    let mut ctx = NorthContext::new("iec104", store.reader(), st);
    let shutdown = CancellationToken::new();
    ctx.shutdown = shutdown.clone();
    let task = tokio::spawn(async move {
        if let Err(e) = Box::new(north).run(ctx).await {
            panic!("plugin: {e}")
        }
    });
    Rig { port, store, writer, status, shutdown, task }
}

/// `"68 04 07"` to octets.
pub fn hex(s: &str) -> Vec<u8> {
    s.split_whitespace().map(|b| u8::from_str_radix(b, 16).unwrap_or_else(|_| panic!("bad hex {b:?}"))).collect()
}

pub fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect::<Vec<_>>().join(" ")
}

/// An I frame carrying `asdu` (hex), as the standard lays it out: start, length, N(S) and N(R) shifted left by one.
pub fn i_frame(send: u16, recv: u16, asdu: &str) -> Vec<u8> {
    let asdu = hex(asdu);
    let mut f = vec![0x68, (4 + asdu.len()) as u8];
    f.extend((send << 1).to_le_bytes());
    f.extend((recv << 1).to_le_bytes());
    f.extend(asdu);
    f
}

pub fn s_frame(recv: u16) -> Vec<u8> {
    let r = (recv << 1).to_le_bytes();
    vec![0x68, 4, 1, 0, r[0], r[1]]
}

pub const STARTDT_ACT: [u8; 6] = [0x68, 4, 0x07, 0, 0, 0];
pub const STARTDT_CON: [u8; 6] = [0x68, 4, 0x0B, 0, 0, 0];
pub const STOPDT_ACT: [u8; 6] = [0x68, 4, 0x13, 0, 0, 0];
pub const STOPDT_CON: [u8; 6] = [0x68, 4, 0x23, 0, 0, 0];
pub const TESTFR_ACT: [u8; 6] = [0x68, 4, 0x43, 0, 0, 0];
pub const TESTFR_CON: [u8; 6] = [0x68, 4, 0x83, 0, 0, 0];

/// A client that sends and reads octets.
pub struct Raw {
    pub stream: TcpStream,
}

#[derive(Debug, PartialEq)]
pub enum Frame {
    I { send: u16, recv: u16, asdu: Vec<u8> },
    S { recv: u16 },
    U(u8),
}

impl Raw {
    pub async fn connect(port: u16) -> Raw {
        Raw { stream: TcpStream::connect(("127.0.0.1", port)).await.unwrap() }
    }

    /// Connect, send STARTDT act and read the confirmation.
    pub async fn started(port: u16) -> Raw {
        let mut c = Raw::connect(port).await;
        c.send(&STARTDT_ACT).await;
        assert_eq!(c.frame().await, STARTDT_CON.to_vec());
        c
    }

    pub async fn send(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.unwrap();
    }

    /// A send that may find the connection already closed.
    pub async fn try_send(&mut self, bytes: &[u8]) {
        let _ = self.stream.write_all(bytes).await;
    }

    /// The next frame's octets, start octet and length included; panics after 5 s.
    pub async fn frame(&mut self) -> Vec<u8> {
        self.try_frame(Duration::from_secs(5)).await.expect("a frame within 5 s")
    }

    /// The next frame, or `None` when nothing came within `wait` or the connection was closed.
    pub async fn try_frame(&mut self, wait: Duration) -> Option<Vec<u8>> {
        let read = async {
            let mut head = [0u8; 2];
            self.stream.read_exact(&mut head).await.ok()?;
            assert_eq!(head[0], 0x68, "start octet");
            let mut body = vec![0u8; head[1] as usize];
            self.stream.read_exact(&mut body).await.ok()?;
            let mut f = head.to_vec();
            f.extend(body);
            Some(f)
        };
        tokio::time::timeout(wait, read).await.ok().flatten()
    }

    /// The next frame, taken apart.
    pub async fn next(&mut self) -> Frame {
        parse(&self.frame().await)
    }

    /// The next I frame; S frames on the way are skipped.
    pub async fn next_i(&mut self) -> (u16, Vec<u8>) {
        loop {
            match self.next().await {
                Frame::I { send, asdu, .. } => return (send, asdu),
                Frame::S { .. } => continue,
                other => panic!("expected an I frame, got {other:?}"),
            }
        }
    }

    pub async fn silence(&mut self, wait: Duration) {
        if let Some(f) = self.try_frame(wait).await {
            panic!("no frame expected, got {}", to_hex(&f));
        }
    }

    /// The connection is closed by the server (end of stream or a reset) within 3 s, and nothing more arrives first.
    pub async fn closed(&mut self) -> bool {
        let mut buf = [0u8; 64];
        loop {
            match tokio::time::timeout(Duration::from_secs(3), self.stream.read(&mut buf)).await {
                Ok(Ok(0)) | Ok(Err(_)) => return true,
                Ok(Ok(_)) => continue, // frames still in flight
                Err(_) => return false,
            }
        }
    }

    /// Read I frames until `n` have arrived; returns their ASDUs (an S frame on the way is skipped).
    pub async fn asdus(&mut self, n: usize) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while out.len() < n {
            out.push(self.next_i().await.1);
        }
        out
    }
}

pub fn parse(f: &[u8]) -> Frame {
    assert_eq!(f[0], 0x68);
    assert_eq!(f[1] as usize, f.len() - 2, "length octet");
    if f[2] & 1 == 0 {
        Frame::I {
            send: u16::from_le_bytes([f[2], f[3]]) >> 1,
            recv: u16::from_le_bytes([f[4], f[5]]) >> 1,
            asdu: f[6..].to_vec(),
        }
    } else if f[2] & 3 == 1 {
        Frame::S { recv: u16::from_le_bytes([f[4], f[5]]) >> 1 }
    } else {
        Frame::U(f[2])
    }
}
