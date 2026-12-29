//! The TCP connection to an ADS router (port 48898): one request at a time, each answered before the next is sent, and a
//! receive task that reads everything the router sends. This is the only module that touches the socket, and the only
//! bytes it sends are what [`codec::encode_request`] makes, which can only be the five requests of [`codec::Request`]
//! (`tests/read_only.rs`).
//!
//! **One socket, two kinds of frame (D-497).** A reply and a DeviceNotification (command 8) arrive on the same
//! connection, in any order, and a notification can arrive while a request waits for its answer. The receive task
//! therefore owns the read half: a reply goes to the request that waits for its invoke id (by invoke id, and the command
//! id is checked when the answer is parsed), a notification goes to the [`Receiver`] at once, in the order it arrived,
//! whether or not a request is outstanding. Neither can be taken for the other and neither waits for the other; the task
//! does no I/O but reading and the receiver never blocks (it pushes into the engine's bounded queue). Anything else (an
//! AMS/TCP command of the router, a reply nobody waits for any more, a frame that does not parse) is counted and dropped.
//! A request without an answer in time closes the connection: the worker reconnects, which also finds a half-open
//! connection (a pulled cable) that TCP alone would not.

use opentag_core::net;
use std::net::{IpAddr, SocketAddr};

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::oneshot;

use crate::codec::{self, AmsAddr, Answer, Frame, NetId, Refusal, Request, Stamp, TCP_HEADER};
use opentag_core::sync::lock;

#[derive(Debug)]
pub enum ConnError {
    /// No answer within the timeout; the connection is no longer usable.
    Timeout,
    /// The socket failed or the peer closed it.
    Lost(String),
    /// The reply is not an ADS reply to this request.
    Bad(String),
    /// The router or the device said no.
    Refused(Refusal),
}

/// Who gets what the receive task finds besides replies. Called from the receive task: it must not block.
pub trait Receiver: Send + Sync {
    /// A DeviceNotification: its time stamps and samples, and the number of the frame (`seq`, counting every frame the
    /// connection received, so that a value read at a known frame can be put in order with notifications).
    fn notification(&self, seq: u64, stamps: Vec<Stamp>);
    /// The connection ended: the peer closed it, a read failed or a frame was too long.
    fn closed(&self, why: &str);
}

/// What the receive task has seen, for the device's identity and the tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecvStats {
    pub notification_frames: u64,
    /// Frames that did not parse (including a notification that did not).
    pub malformed: u64,
    /// Replies nobody waited for (a request that timed out was answered late).
    pub late_replies: u64,
    /// Notification frames that arrived while no receiver was installed (a polled device).
    pub unhandled: u64,
}

type Pending = HashMap<u32, oneshot::Sender<(Frame, u64)>>;

struct Shared {
    pending: Mutex<Pending>,
    closed: Mutex<Option<String>>,
    receiver: Mutex<Option<Arc<dyn Receiver>>>,
    seq: AtomicU64,
    stats: Mutex<RecvStats>,
}

impl Shared {
    fn close(&self, why: String) {
        {
            let mut c = lock(&self.closed);
            if c.is_some() {
                return;
            }
            *c = Some(why.clone());
        }
        // the requests that wait find their sender gone
        lock(&self.pending).clear();
        let receiver = lock(&self.receiver).clone();
        if let Some(r) = receiver {
            r.closed(&why);
        }
    }
}

pub struct Conn {
    write: OwnedWriteHalf,
    /// The address the connection went to (D-781).
    pub peer: SocketAddr,
    target: AmsAddr,
    source: AmsAddr,
    invoke: u32,
    timeout: Duration,
    shared: Arc<Shared>,
    reader: tokio::task::JoinHandle<()>,
    last_seq: u64,
}

impl std::fmt::Debug for Conn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Conn({} -> {})", self.source.net_id, self.target.net_id)
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

async fn receive(mut read: OwnedReadHalf, shared: Arc<Shared>, frame_limit: usize) {
    loop {
        let mut header = [0u8; TCP_HEADER];
        if let Err(e) = read.read_exact(&mut header).await {
            return shared.close(format!("read: {e}"));
        }
        let (reserved, length) = match codec::tcp_header(&header, frame_limit) {
            Ok(h) => h,
            Err(e) => return shared.close(e.0),
        };
        let mut body = vec![0u8; length];
        if let Err(e) = read.read_exact(&mut body).await {
            return shared.close(format!("read: {e}"));
        }
        if reserved != 0 {
            // an AMS/TCP command of the router, not an ADS frame
            continue;
        }
        let frame = match codec::decode_frame(&body) {
            Ok(f) => f,
            Err(_) => {
                lock(&shared.stats).malformed += 1;
                continue;
            }
        };
        drop(body);
        let seq = shared.seq.fetch_add(1, Ordering::SeqCst) + 1;
        if frame.is_response() {
            let waiting = lock(&shared.pending).remove(&frame.invoke_id);
            match waiting {
                Some(tx) => {
                    let _ = tx.send((frame, seq));
                }
                None => lock(&shared.stats).late_replies += 1,
            }
        } else if frame.command == codec::COMMAND_DEVICE_NOTIFICATION && frame.error == 0 {
            match codec::parse_notification(&frame.data) {
                Err(_) => lock(&shared.stats).malformed += 1,
                Ok(stamps) => {
                    lock(&shared.stats).notification_frames += 1;
                    let receiver = lock(&shared.receiver).clone();
                    match receiver {
                        Some(r) => r.notification(seq, stamps),
                        None => lock(&shared.stats).unhandled += 1,
                    }
                }
            }
        }
    }
}

impl Conn {
    /// Connect to the router at `host:port`. `source_net_id` `None` = the local IPv4 address and `.1.1`.
    #[allow(clippy::too_many_arguments)] // what one connection is made of
    pub async fn open(
        host: &str,
        port: u16,
        bind: Option<IpAddr>,
        target: AmsAddr,
        source_net_id: Option<NetId>,
        source_port: u16,
        timeout: Duration,
        frame_limit: usize,
    ) -> Result<Conn, ConnError> {
        let (stream, peer) = match tokio::time::timeout(timeout, net::connect_tcp(host, port, bind)).await {
            Err(_) => return Err(ConnError::Timeout),
            Ok(Err(e)) => return Err(ConnError::Lost(format!("connect: {e}"))),
            Ok(Ok(s)) => s,
        };
        let _ = stream.set_nodelay(true);
        let net_id = match source_net_id {
            Some(n) => n,
            None => match stream.local_addr().map(|a| a.ip()) {
                Ok(std::net::IpAddr::V4(ip)) => NetId::from_ipv4(ip.octets()),
                _ => {
                    return Err(ConnError::Bad(
                        "the local address is not IPv4, so the client's AMS NetId cannot be derived from it: set params.source_net_id"
                            .into(),
                    ))
                }
            },
        };
        let (read, write) = stream.into_split();
        let shared = Arc::new(Shared {
            pending: Mutex::new(HashMap::new()),
            closed: Mutex::new(None),
            receiver: Mutex::new(None),
            seq: AtomicU64::new(0),
            stats: Mutex::new(RecvStats::default()),
        });
        let reader = tokio::spawn(receive(read, shared.clone(), frame_limit));
        Ok(Conn {
            write,
            peer,
            target,
            source: AmsAddr { net_id, port: source_port },
            invoke: 0,
            timeout,
            shared,
            reader,
            last_seq: 0,
        })
    }

    /// Hand notifications (and the end of the connection) to `receiver` from now on. When the connection has ended
    /// already, `receiver` hears of it at once.
    pub fn set_receiver(&self, receiver: Arc<dyn Receiver>) {
        *lock(&self.shared.receiver) = Some(receiver.clone());
        if let Some(why) = lock(&self.shared.closed).clone() {
            receiver.closed(&why);
        }
    }

    /// False once the receive task found the connection ended.
    pub fn is_open(&self) -> bool {
        lock(&self.shared.closed).is_none()
    }

    /// The number of the last frame the connection had received when the answer to the last request arrived.
    pub fn last_reply_seq(&self) -> u64 {
        self.last_seq
    }

    async fn exchange(&mut self, request: &Request) -> Result<Answer, ConnError> {
        if let Some(why) = lock(&self.shared.closed).clone() {
            return Err(ConnError::Lost(why));
        }
        self.invoke = self.invoke.wrapping_add(1);
        let invoke = self.invoke;
        let (tx, rx) = oneshot::channel();
        lock(&self.shared.pending).insert(invoke, tx);
        let frame = codec::encode_request(self.target, self.source, invoke, request);
        // the one place anything is written to the socket
        if let Err(e) = self.write.write_all(&frame).await {
            lock(&self.shared.pending).remove(&invoke);
            return Err(ConnError::Lost(format!("write: {e}")));
        }
        let (reply, seq) = match rx.await {
            Ok(r) => r,
            Err(_) => {
                let why = lock(&self.shared.closed).clone().unwrap_or_else(|| "the connection ended".into());
                return Err(ConnError::Lost(why));
            }
        };
        self.last_seq = seq;
        if reply.command != request.command_id() && reply.error == 0 {
            return Err(ConnError::Bad(format!(
                "the reply to {} is for command {}",
                request.describe(),
                reply.command
            )));
        }
        codec::parse_answer(request, &reply).map_err(|r| match r {
            Refusal::Malformed(m) => ConnError::Bad(m),
            other => ConnError::Refused(other),
        })
    }

    pub async fn request(&mut self, request: &Request) -> Result<Answer, ConnError> {
        let r = match tokio::time::timeout(self.timeout, self.exchange(request)).await {
            Ok(r) => r,
            Err(_) => Err(ConnError::Timeout),
        };
        // a request that did not finish leaves nothing behind that a late answer could be mistaken for
        lock(&self.shared.pending).remove(&self.invoke);
        r
    }
}
