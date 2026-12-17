//! A minimal MQTT 3.1.1 broker for testing what a publisher does with acknowledgements: it answers CONNECT, PINGREQ and
//! QoS 0 and 1 publishes, records every message it receives in order, and lets the test decide **when and in what order**
//! the PUBACKs go out. It can hold them back, delay them, send them out of order, cut the connection after the k-th
//! message, or refuse connections for a while (a broker that is down). It subscribes nobody and keeps no session.
//!
//! It frames and parses with its own code (nothing is shared with rumqttc, so a mistake in the client's codec cannot
//! cancel itself out). Loopback only.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// One PUBLISH the broker received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    /// Position in the order of arrival, over all connections (0 is the first message ever received).
    pub index: usize,
    /// Which connection it arrived on (0 is the first CONNECT).
    pub connection: usize,
    pub topic: String,
    pub payload: Vec<u8>,
    pub qos: u8,
    pub retain: bool,
    pub dup: bool,
    /// The packet id of a QoS 1 message (0 for QoS 0).
    pub pkid: u16,
}

/// When the broker answers a QoS 1 PUBLISH.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acks {
    /// At once.
    Immediate,
    /// After this long (each one; the order is kept).
    Delayed(Duration),
    /// Never by itself: the test sends them with [`FakeBroker::ack`] or [`FakeBroker::ack_all`].
    Withheld,
}

enum Out {
    Write(Instant, Vec<u8>),
    /// Everything before it was written: close.
    Close,
}

struct Conn {
    out: mpsc::UnboundedSender<Out>,
    cancel: Arc<watch::Sender<bool>>,
}

struct State {
    received: Vec<Received>,
    acked: Vec<bool>,
    acks: Acks,
    /// CONNECTs answered so far.
    connects: usize,
    conns: BTreeMap<usize, Conn>,
    /// Cut the connection a message arrives on when `received.len()` reaches this.
    cut_at: Option<usize>,
    /// While true a new connection is closed at once.
    refuse: bool,
    /// While true the broker reads nothing more from its connections (the client's socket buffers fill up).
    paused: bool,
}

/// A broker on a loopback port.
pub struct FakeBroker {
    port: u16,
    state: Arc<Mutex<State>>,
    accept: JoinHandle<()>,
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl FakeBroker {
    /// Listen on a free loopback port. Acknowledges at once until told otherwise.
    pub async fn start() -> FakeBroker {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind the fake broker");
        let port = listener.local_addr().expect("local address").port();
        let state = Arc::new(Mutex::new(State {
            received: Vec::new(),
            acked: Vec::new(),
            acks: Acks::Immediate,
            connects: 0,
            conns: BTreeMap::new(),
            cut_at: None,
            refuse: false,
            paused: false,
        }));
        let shared = state.clone();
        let accept = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                if lock(&shared).refuse {
                    drop(stream);
                    continue;
                }
                tokio::spawn(serve(stream, shared.clone()));
            }
        });
        FakeBroker { port, state, accept }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// How the broker answers QoS 1 publishes from now on.
    pub fn set_acks(&self, acks: Acks) {
        lock(&self.state).acks = acks;
    }

    /// Everything received so far, in the order it arrived.
    pub fn received(&self) -> Vec<Received> {
        lock(&self.state).received.clone()
    }

    /// How many messages were received so far.
    pub fn count(&self) -> usize {
        lock(&self.state).received.len()
    }

    /// The payloads received so far as text, in order (for tests that publish `"7"`, `"8"`, ...).
    pub fn payloads(&self) -> Vec<String> {
        lock(&self.state).received.iter().map(|r| String::from_utf8_lossy(&r.payload).into_owned()).collect()
    }

    /// CONNECTs answered so far.
    pub fn connects(&self) -> usize {
        lock(&self.state).connects
    }

    /// Send the PUBACK of each of these messages (by [`Received::index`]), in the order given. A message that is gone
    /// with its connection, is not QoS 1, or was acknowledged already is skipped.
    pub fn ack(&self, indexes: &[usize]) {
        let mut st = lock(&self.state);
        for &i in indexes {
            let Some(r) = st.received.get(i).cloned() else { continue };
            if r.qos != 1 || st.acked[i] {
                continue;
            }
            let Some(conn) = st.conns.get(&r.connection) else { continue };
            let _ = conn.out.send(Out::Write(Instant::now(), puback(r.pkid)));
            st.acked[i] = true;
        }
    }

    /// Send the PUBACK of every QoS 1 message not yet acknowledged, in order of arrival.
    pub fn ack_all(&self) {
        let pending = self.unacked();
        self.ack(&pending);
    }

    /// Indexes of the QoS 1 messages that have not been acknowledged, in order of arrival.
    pub fn unacked(&self) -> Vec<usize> {
        let st = lock(&self.state);
        st.received.iter().filter(|r| r.qos == 1 && !st.acked[r.index]).map(|r| r.index).collect()
    }

    /// Close every connection now, without writing anything more (a broker that crashes).
    pub fn cut(&self) {
        let st = lock(&self.state);
        for conn in st.conns.values() {
            conn.cancel.send_replace(true);
        }
    }

    /// Cut the connection the `k`-th message from now arrives on: that message is recorded and not acknowledged, and
    /// the acknowledgements that were due before it are written first.
    pub fn cut_after(&self, k: usize) {
        let mut st = lock(&self.state);
        st.cut_at = Some(st.received.len() + k);
    }

    /// While `down`, a new connection is closed at once (and existing ones are untouched: use [`FakeBroker::cut`]).
    pub fn refuse(&self, down: bool) {
        lock(&self.state).refuse = down;
    }
}

impl FakeBroker {
    /// Send a QoS 0 PUBLISH to the client of the newest connection (a STATE or NCMD message: this broker keeps no
    /// subscriptions, the test decides what the client "was sent"). False when no client is connected.
    pub fn push(&self, topic: &str, payload: &[u8]) -> bool {
        let st = lock(&self.state);
        let Some(conn) = st.conns.values().next_back() else { return false };
        conn.out.send(Out::Write(Instant::now(), publish_packet(topic, payload))).is_ok()
    }

    /// While `paused`, the broker stops reading from its connections: what the client writes piles up in the socket
    /// buffers and, in the end, makes the client's writes wait. The packet being read when this is called is finished.
    pub fn pause_reading(&self, paused: bool) {
        lock(&self.state).paused = paused;
    }
}

fn publish_packet(topic: &str, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(2 + topic.len() + payload.len());
    body.extend_from_slice(&(topic.len() as u16).to_be_bytes());
    body.extend_from_slice(topic.as_bytes());
    body.extend_from_slice(payload);
    let mut out = vec![0x30];
    let mut len = body.len();
    loop {
        let mut b = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            b |= 0x80;
        }
        out.push(b);
        if len == 0 {
            break;
        }
    }
    out.extend_from_slice(&body);
    out
}

impl Drop for FakeBroker {
    fn drop(&mut self) {
        self.accept.abort();
        self.cut();
    }
}

fn puback(pkid: u16) -> Vec<u8> {
    vec![0x40, 0x02, (pkid >> 8) as u8, pkid as u8]
}

/// One packet: its first byte and its body.
async fn read_packet(rd: &mut tokio::net::tcp::OwnedReadHalf) -> std::io::Result<(u8, Vec<u8>)> {
    let first = rd.read_u8().await?;
    let (mut len, mut mult) = (0usize, 1usize);
    loop {
        let b = rd.read_u8().await?;
        len += (b & 0x7f) as usize * mult;
        if b & 0x80 == 0 {
            break;
        }
        mult *= 128;
    }
    let mut body = vec![0u8; len];
    rd.read_exact(&mut body).await?;
    Ok((first, body))
}

async fn write_loop(
    mut wr: tokio::net::tcp::OwnedWriteHalf,
    mut out: mpsc::UnboundedReceiver<Out>,
    cancel: Arc<watch::Sender<bool>>,
) {
    let mut stop = cancel.subscribe();
    'run: loop {
        let item = tokio::select! {
            biased;
            _ = stop.changed() => break 'run,
            item = out.recv() => item,
        };
        match item {
            Some(Out::Write(due, bytes)) => {
                tokio::select! {
                    biased;
                    _ = stop.changed() => break 'run,
                    _ = tokio::time::sleep_until(due) => {}
                }
                if wr.write_all(&bytes).await.is_err() {
                    break 'run;
                }
            }
            Some(Out::Close) | None => break 'run,
        }
    }
    let _ = wr.shutdown().await;
    cancel.send_replace(true);
}

async fn serve(stream: TcpStream, state: Arc<Mutex<State>>) {
    let _ = stream.set_nodelay(true);
    let (mut rd, wr) = stream.into_split();
    let (out_tx, out_rx) = mpsc::unbounded_channel::<Out>();
    let cancel = Arc::new(watch::channel(false).0);
    tokio::spawn(write_loop(wr, out_rx, cancel.clone()));
    let mut stop = cancel.subscribe();
    let mut id: Option<usize> = None;
    // the writer closes the connection itself, after what is queued ahead of the close
    let mut closing = false;
    loop {
        while lock(&state).paused && !*stop.borrow() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let (first, body) = tokio::select! {
            biased;
            _ = stop.changed() => break,
            p = read_packet(&mut rd) => match p {
                Ok(p) => p,
                Err(_) => break,
            },
        };
        match first >> 4 {
            1 => {
                // CONNECT: answered with "accepted", no session present
                let mut st = lock(&state);
                let n = st.connects;
                st.connects += 1;
                st.conns.insert(n, Conn { out: out_tx.clone(), cancel: cancel.clone() });
                id = Some(n);
                let _ = out_tx.send(Out::Write(Instant::now(), vec![0x20, 0x02, 0x00, 0x00]));
            }
            3 => {
                let Some(connection) = id else { break };
                let qos = (first >> 1) & 3;
                if body.len() < 2 {
                    break;
                }
                let tn = u16::from_be_bytes([body[0], body[1]]) as usize;
                if body.len() < 2 + tn {
                    break;
                }
                let topic = String::from_utf8_lossy(&body[2..2 + tn]).into_owned();
                let mut at = 2 + tn;
                let mut pkid = 0u16;
                if qos > 0 {
                    if body.len() < at + 2 {
                        break;
                    }
                    pkid = u16::from_be_bytes([body[at], body[at + 1]]);
                    at += 2;
                }
                let mut st = lock(&state);
                let index = st.received.len();
                st.received.push(Received {
                    index,
                    connection,
                    topic,
                    payload: body[at..].to_vec(),
                    qos,
                    retain: first & 1 == 1,
                    dup: first & 8 != 0,
                    pkid,
                });
                st.acked.push(false);
                if st.cut_at == Some(st.received.len()) {
                    st.cut_at = None;
                    let _ = out_tx.send(Out::Close);
                    closing = true;
                    break;
                }
                if qos == 1 {
                    let due = match st.acks {
                        Acks::Immediate => Some(Instant::now()),
                        Acks::Delayed(d) => Some(Instant::now() + d),
                        Acks::Withheld => None,
                    };
                    if let Some(due) = due {
                        st.acked[index] = true;
                        let _ = out_tx.send(Out::Write(due, puback(pkid)));
                    }
                }
            }
            12 => {
                let _ = out_tx.send(Out::Write(Instant::now(), vec![0xd0, 0x00]));
            }
            14 => break,
            _ => {}
        }
    }
    if let Some(n) = id {
        lock(&state).conns.remove(&n);
    }
    if !closing {
        cancel.send_replace(true);
    }
}
