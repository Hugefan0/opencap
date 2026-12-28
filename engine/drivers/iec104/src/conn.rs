//! One connection to a station, over TCP or TLS, run by its own task: the APCI state machine (STARTDT, the k and w windows,
//! the timers t1, t2 and t3, TESTFR in both directions) and the interrogations.
//!
//! Everything that goes out is a U frame, an S frame, or an I frame whose ASDU was built by
//! `opentag_iec104::request::Request` (general interrogation, counter interrogation with FRZ = 0, read): the codec
//! has no way to build any other (ADR-0008). The socket is written in one place, [`Link::send`].
//!
//! A sequence error (an N(S) that is not the next one, or an N(R) that acknowledges frames never sent), a t1 that
//! expires, a framing error or a closed socket end the connection: the session is no longer alive. What follows is up to
//! the [`group`](crate::group) it belongs to.
//!
//! A connection starts stopped, as the standard has it, and is a standby then: it exchanges test frames and nothing else
//! until [`Handle::start`].

use opentag_core::net;
use std::net::{IpAddr, SocketAddr};

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use opentag_core::sync::lock;
use opentag_core::value::now_utc;
use opentag_iec104::apci::{self, Apdu, Decoder, UFunction};
use opentag_iec104::asdu::{self, parse_asdu, Asdu, Body};
use opentag_iec104::request::Request;
use opentag_tls::{read_files, Files, ServerName};

use crate::station::{Notice, Station, TimeSettings};

#[derive(Debug, Clone)]
pub struct Settings {
    pub device: String,
    pub originator: u8,
    pub k: u16,
    pub w: u16,
    pub t0: Duration,
    pub t1: Duration,
    pub t2: Duration,
    pub t3: Duration,
    pub time: TimeSettings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    General,
    Counter,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterrogationError {
    /// The station answered with a negative confirmation (cause 7 with P/N) or an error cause (44..=47).
    Refused {
        cause: u8,
    },
    /// No confirmation within the time allowed.
    Timeout,
    Lost(String),
}

/// Where a connection goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    /// The local address the connection leaves from (D-781); all connections of a redundancy group use it.
    pub bind: Option<IpAddr>,
    pub tls: Option<Tls>,
}

/// How the two sides know each other (D-772).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tls {
    pub files: Files,
    /// The name in the station's certificate, when it is not the host.
    pub server_name: Option<String>,
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

type Reader = Box<dyn AsyncRead + Send + Unpin>;
type Writer = Box<dyn AsyncWrite + Send + Unpin>;

impl Endpoint {
    async fn connect(&self) -> Result<(Reader, Writer, SocketAddr), String> {
        // the files first: what is wrong with them is said also while the station is away
        let tls = match &self.tls {
            None => None,
            Some(tls) => {
                let name = tls.server_name.as_ref().unwrap_or(&self.host);
                let name = ServerName::try_from(name.clone())
                    .map_err(|_| format!("tls_server_name: {name} is not a host name or an address"))?;
                Some((read_files(&tls.files, Files::connector).await?, name))
            }
        };
        let (stream, peer) = net::connect_tcp(&self.host, self.port, self.bind).await.map_err(|e| e.to_string())?;
        let _ = stream.set_nodelay(true);
        let Some((connector, name)) = tls else {
            let (read, write) = stream.into_split();
            return Ok((Box::new(read), Box::new(write), peer));
        };
        let stream = connector.connect(name, stream).await.map_err(|e| format!("TLS: {e}"))?;
        let (read, write) = tokio::io::split(stream);
        Ok((Box::new(read), Box::new(write), peer))
    }
}

type Answer = Result<(), InterrogationError>;
type Done = oneshot::Sender<Result<(), String>>;

enum Command {
    Start { reply: Done },
    Test { reply: Done },
    Interrogate { kind: Kind, common_address: u16, timeout: Duration, reply: oneshot::Sender<Answer> },
    Stop { reply: oneshot::Sender<()> },
}

/// A connection. It ends when this is dropped.
#[derive(Debug)]
pub struct Session {
    handle: Handle,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What can be asked of a [`Session`].
#[derive(Debug, Clone)]
pub struct Handle {
    commands: mpsc::Sender<Command>,
    /// Why the connection ended.
    ended: watch::Receiver<Option<String>>,
    /// The address the connection went to.
    pub peer: SocketAddr,
}

const CLOSED: &str = "the connection is closed";

impl Session {
    /// TCP connect and the TLS handshake (within t0). The connection is stopped: a standby.
    pub async fn open(endpoint: &Endpoint, settings: Settings, station: Arc<Mutex<Station>>) -> Result<Self, String> {
        let (read, write, peer) = match tokio::time::timeout(settings.t0, endpoint.connect()).await {
            Err(_) => return Err(format!("no connection within t0 ({} s)", settings.t0.as_secs_f64())),
            Ok(connected) => connected?,
        };
        let (tx, rx) = mpsc::channel(8);
        let (ended_tx, ended) = watch::channel(None);
        let link = Link {
            station,
            write,
            decoder: Decoder::new(),
            vs: 0,
            vr: 0,
            ack: 0,
            sent: VecDeque::new(),
            recv_unacked: 0,
            first_unacked_recv: None,
            last_rx: Instant::now(),
            active: false,
            startdt_pending: None,
            stopdt_pending: None,
            testfr_pending: None,
            start_reply: None,
            test_reply: None,
            stop_reply: None,
            queue: VecDeque::new(),
            gi: None,
            logged_unknown: Vec::new(),
            logged_undecodable: false,
            settings,
        };
        let task = tokio::spawn(async move {
            let why = link.run(read, rx).await;
            ended_tx.send_replace(Some(why));
        });
        Ok(Self { handle: Handle { commands: tx, ended, peer }, task })
    }

    pub fn handle(&self) -> &Handle {
        &self.handle
    }
}

impl Handle {
    pub fn alive(&self) -> bool {
        self.ended.borrow().is_none() && !self.commands.is_closed()
    }

    /// Waits for the end of the connection and says why it ended.
    pub async fn ended(&self) -> String {
        let mut ended = self.ended.clone();
        let why = ended.wait_for(Option::is_some).await.ok().and_then(|why| why.clone());
        why.unwrap_or_else(|| CLOSED.into())
    }

    /// Why a request got no answer: the connection ended.
    async fn lost(&self) -> String {
        tokio::time::timeout(Duration::from_millis(100), self.ended()).await.unwrap_or_else(|_| CLOSED.into())
    }

    async fn ask(&self, command: impl FnOnce(Done) -> Command) -> Result<(), String> {
        let (reply, answer) = oneshot::channel();
        if self.commands.send(command(reply)).await.is_err() {
            return Err(self.lost().await);
        }
        match answer.await {
            Ok(answer) => answer,
            Err(_) => Err(self.lost().await),
        }
    }

    /// STARTDT, confirmed within t1: from now on the station sends its data over this connection.
    pub async fn start(&self) -> Result<(), String> {
        self.ask(|reply| Command::Start { reply }).await
    }

    /// TESTFR, confirmed within t1: the station is there. With TLS 1.3 only now is it sure that it took our certificate.
    pub async fn test(&self) -> Result<(), String> {
        self.ask(|reply| Command::Test { reply }).await
    }

    /// Interrogate one common address and wait for the station to finish (ACT_TERM).
    pub async fn interrogate(&self, kind: Kind, common_address: u16, timeout: Duration) -> Answer {
        let (reply, answer) = oneshot::channel();
        let gone = || InterrogationError::Lost(CLOSED.into());
        self.commands.send(Command::Interrogate { kind, common_address, timeout, reply }).await.map_err(|_| gone())?;
        answer.await.map_err(|_| gone())?
    }

    /// STOPDT before a deliberate close; waits briefly for the station's confirmation.
    pub async fn stop(&self) {
        let (reply, answer) = oneshot::channel();
        if self.commands.send(Command::Stop { reply }).await.is_ok() {
            let _ = tokio::time::timeout(Duration::from_millis(500), answer).await;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GiState {
    AwaitConfirmation,
    AwaitTermination,
}

struct Interrogation {
    kind: Kind,
    common_address: u16,
    state: GiState,
    deadline: Instant,
    reply: oneshot::Sender<Answer>,
}

struct Queued {
    kind: Kind,
    common_address: u16,
    timeout: Duration,
    reply: oneshot::Sender<Answer>,
}

struct Link {
    settings: Settings,
    station: Arc<Mutex<Station>>,
    write: Writer,
    decoder: Decoder,
    /// Send state variable: N(S) of the next I frame.
    vs: u16,
    /// Receive state variable: N(S) expected next.
    vr: u16,
    /// The station has acknowledged everything below this N(R).
    ack: u16,
    /// When each unacknowledged I frame was sent, oldest first.
    sent: VecDeque<Instant>,
    /// I frames received since we last acknowledged.
    recv_unacked: u16,
    first_unacked_recv: Option<Instant>,
    last_rx: Instant,
    /// Between STARTDT and STOPDT.
    active: bool,
    startdt_pending: Option<Instant>,
    stopdt_pending: Option<Instant>,
    testfr_pending: Option<Instant>,
    start_reply: Option<Done>,
    test_reply: Option<Done>,
    stop_reply: Option<oneshot::Sender<()>>,
    queue: VecDeque<Queued>,
    gi: Option<Interrogation>,
    logged_unknown: Vec<u8>,
    logged_undecodable: bool,
}

impl Link {
    /// Returns why the connection ended.
    async fn run(mut self, mut read: Reader, mut commands: mpsc::Receiver<Command>) -> String {
        let mut buf = vec![0u8; 4096];
        let why = loop {
            let deadline = self.next_deadline();
            let went = tokio::select! {
                command = commands.recv() => match command {
                    None => Err(CLOSED.to_string()),
                    Some(command) => self.command(command).await,
                },
                got = read.read(&mut buf) => match got {
                    Ok(0) => Err("closed by the station".to_string()),
                    Err(e) => Err(e.to_string()),
                    Ok(n) => {
                        self.last_rx = Instant::now();
                        self.decoder.push(&buf[..n]);
                        self.frames().await
                    }
                },
                () = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    self.timers().await
                }
            };
            if let Err(why) = went {
                break why;
            }
        };
        debug!(device = %self.settings.device, reason = %why, "iec104.connection_ended");
        self.fail_all(&why);
        commands.close();
        while let Some(command) = commands.recv().await {
            match command {
                Command::Start { reply } | Command::Test { reply } => drop(reply.send(Err(why.clone()))),
                Command::Interrogate { reply, .. } => {
                    let _ = reply.send(Err(InterrogationError::Lost(why.clone())));
                }
                Command::Stop { reply } => drop(reply.send(())),
            }
        }
        why
    }

    fn fail_all(&mut self, why: &str) {
        for reply in [self.start_reply.take(), self.test_reply.take()].into_iter().flatten() {
            let _ = reply.send(Err(why.to_string()));
        }
        if let Some(gi) = self.gi.take() {
            let _ = gi.reply.send(Err(InterrogationError::Lost(why.to_string())));
        }
        for q in self.queue.drain(..) {
            let _ = q.reply.send(Err(InterrogationError::Lost(why.to_string())));
        }
        if let Some(r) = self.stop_reply.take() {
            let _ = r.send(());
        }
    }

    /// Started, or a standby: not on the way from one to the other.
    fn settled(&self) -> bool {
        self.startdt_pending.is_none() && self.stopdt_pending.is_none()
    }

    fn next_deadline(&self) -> Option<Instant> {
        let t = &self.settings;
        [
            self.startdt_pending,
            self.stopdt_pending,
            self.testfr_pending,
            self.sent.front().map(|s| *s + t.t1),
            self.first_unacked_recv.map(|s| s + t.t2),
            (self.settled() && self.testfr_pending.is_none()).then(|| self.last_rx + t.t3),
            self.gi.as_ref().map(|g| g.deadline),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    async fn timers(&mut self) -> Result<(), String> {
        let now = Instant::now();
        let t = self.settings.clone();
        if self.startdt_pending.is_some_and(|d| d <= now) {
            return Err(format!("no STARTDT confirmation within t1 ({} s)", t.t1.as_secs_f64()));
        }
        if self.testfr_pending.is_some_and(|d| d <= now) {
            return Err(format!("no TESTFR confirmation within t1 ({} s)", t.t1.as_secs_f64()));
        }
        if self.sent.front().is_some_and(|s| *s + t.t1 <= now) {
            return Err(format!("an I frame was not acknowledged within t1 ({} s)", t.t1.as_secs_f64()));
        }
        if self.stopdt_pending.is_some_and(|d| d <= now) {
            if let Some(r) = self.stop_reply.take() {
                let _ = r.send(());
            }
            return Err("no STOPDT confirmation within t1".into());
        }
        if self.first_unacked_recv.is_some_and(|s| s + t.t2 <= now) {
            self.acknowledge().await?;
        }
        if self.settled() && self.testfr_pending.is_none() && self.last_rx + t.t3 <= now {
            debug!(device = %t.device, "iec104.testfr");
            self.test().await?;
        }
        if self.gi.as_ref().is_some_and(|g| g.deadline <= now) {
            let state = self.gi.as_ref().map(|g| g.state);
            if state == Some(GiState::AwaitTermination) {
                // confirmed and the data came, but no termination: the data is used
                warn!(device = %t.device, reason = "protocol_error", "iec104.no_termination: no ACT_TERM within the time allowed; the values received are used");
                self.finish_interrogation(Ok(()));
            } else {
                self.finish_interrogation(Err(InterrogationError::Timeout));
            }
        }
        Ok(())
    }

    /// The only place the socket is written.
    async fn send(&mut self, frame: Vec<u8>) -> Result<(), String> {
        let written = async {
            self.write.write_all(&frame).await?;
            self.write.flush().await // TLS keeps the end of a record otherwise
        };
        match tokio::time::timeout(self.settings.t1, written).await {
            Err(_) => Err("the station takes no data".into()),
            Ok(r) => r.map_err(|e| e.to_string()),
        }
    }

    async fn test(&mut self) -> Result<(), String> {
        self.send(apci::encode_u(UFunction::TestFrAct)).await?;
        self.testfr_pending = Some(Instant::now() + self.settings.t1);
        Ok(())
    }

    async fn acknowledge(&mut self) -> Result<(), String> {
        let frame = apci::encode_s(self.vr);
        self.recv_unacked = 0;
        self.first_unacked_recv = None;
        self.send(frame).await
    }

    async fn send_asdu(&mut self, asdu: &[u8]) -> Result<(), String> {
        let frame = apci::encode_i(self.vs, self.vr, asdu).map_err(|e| e.to_string())?;
        self.send(frame).await?;
        self.sent.push_back(Instant::now());
        self.vs = apci::seq_add(self.vs, 1);
        // an I frame carries N(R): it acknowledges what was received
        self.recv_unacked = 0;
        self.first_unacked_recv = None;
        Ok(())
    }

    async fn command(&mut self, command: Command) -> Result<(), String> {
        match command {
            Command::Start { reply } => {
                self.start_reply = Some(reply);
                self.send(apci::encode_u(UFunction::StartDtAct)).await?;
                self.startdt_pending = Some(Instant::now() + self.settings.t1);
                Ok(())
            }
            Command::Test { reply } => {
                self.test_reply = Some(reply);
                self.test().await
            }
            Command::Interrogate { kind, common_address, timeout, reply } => {
                self.queue.push_back(Queued { kind, common_address, timeout, reply });
                self.pump().await
            }
            Command::Stop { reply } => {
                self.stop_reply = Some(reply);
                self.active = false;
                self.stopdt_pending = Some(Instant::now() + self.settings.t1);
                self.send(apci::encode_u(UFunction::StopDtAct)).await
            }
        }
    }

    /// Send the next queued interrogation when the station is started, none is running and the k window is open.
    async fn pump(&mut self) -> Result<(), String> {
        while self.gi.is_none() && self.active {
            if apci::seq_dist(self.ack, self.vs) >= self.settings.k {
                return Ok(());
            }
            let Some(q) = self.queue.pop_front() else { return Ok(()) };
            let o = self.settings.originator;
            let request = match q.kind {
                Kind::General => Request::station_interrogation(q.common_address, o),
                Kind::Counter => Request::counter_interrogation(q.common_address, o),
            };
            self.send_asdu(&request.asdu()).await?;
            self.gi = Some(Interrogation {
                kind: q.kind,
                common_address: q.common_address,
                state: GiState::AwaitConfirmation,
                deadline: Instant::now() + q.timeout,
                reply: q.reply,
            });
        }
        Ok(())
    }

    fn finish_interrogation(&mut self, answer: Answer) {
        let Some(gi) = self.gi.take() else { return };
        {
            let mut station = lock(&self.station);
            match (&answer, gi.kind) {
                (Ok(()), Kind::General) => station.mark_interrogated(gi.common_address),
                (Ok(()), Kind::Counter) => station.counters.counter_interrogations += 1,
                (Err(InterrogationError::Refused { cause }), Kind::General) => {
                    station.mark_refused(gi.common_address, *cause)
                }
                _ => {}
            }
        }
        let _ = gi.reply.send(answer);
    }

    /// Check an N(R) against what was sent and release the frames it acknowledges.
    fn acknowledged(&mut self, nr: u16) -> Result<(), String> {
        let outstanding = apci::seq_dist(self.ack, self.vs);
        let n = apci::seq_dist(self.ack, nr);
        if n > outstanding {
            return Err(format!(
                "sequence error: N(R) {nr} acknowledges I frames that were not sent (acknowledged up to {}, sent up to {})",
                self.ack, self.vs
            ));
        }
        for _ in 0..n {
            self.sent.pop_front();
        }
        self.ack = nr;
        Ok(())
    }

    async fn frames(&mut self) -> Result<(), String> {
        loop {
            let apdu = match self.decoder.next_apdu() {
                Ok(Some(a)) => a,
                Ok(None) => return Ok(()),
                Err(e) => return Err(format!("framing error: {e}")),
            };
            match apdu {
                Apdu::U(f) => self.u_frame(f).await?,
                Apdu::S { recv } => {
                    self.acknowledged(recv)?;
                    self.pump().await?;
                }
                Apdu::I { send, recv, asdu } => {
                    if !self.active && self.settled() {
                        return Err("the station sent data over a connection that is not started".into());
                    }
                    if send != self.vr {
                        return Err(format!("sequence error: I frame with N(S) {send} where {} was expected", self.vr));
                    }
                    self.acknowledged(recv)?;
                    self.vr = apci::seq_add(self.vr, 1);
                    self.recv_unacked += 1;
                    self.first_unacked_recv.get_or_insert_with(Instant::now);
                    self.asdu(&asdu);
                    if self.recv_unacked >= self.settings.w {
                        self.acknowledge().await?;
                    }
                    self.pump().await?;
                }
            }
        }
    }

    async fn u_frame(&mut self, f: UFunction) -> Result<(), String> {
        match f {
            UFunction::StartDtCon => {
                self.startdt_pending = None;
                self.active = true;
                if let Some(s) = self.start_reply.take() {
                    let _ = s.send(Ok(()));
                }
                self.pump().await?;
            }
            UFunction::StopDtCon => {
                self.stopdt_pending = None;
                if let Some(r) = self.stop_reply.take() {
                    let _ = r.send(());
                }
            }
            UFunction::TestFrAct => self.send(apci::encode_u(UFunction::TestFrCon)).await?,
            UFunction::TestFrCon => {
                self.testfr_pending = None;
                if let Some(r) = self.test_reply.take() {
                    let _ = r.send(Ok(()));
                }
            }
            UFunction::StopDtAct => {
                self.send(apci::encode_u(UFunction::StopDtCon)).await?;
                return Err("the station sent STOPDT".into());
            }
            UFunction::StartDtAct => debug!(device = %self.settings.device, "iec104.startdt_act_from_station"),
        }
        Ok(())
    }

    fn asdu(&mut self, bytes: &[u8]) {
        let device = self.settings.device.clone();
        let asdu = match parse_asdu(bytes) {
            Ok(a) => a,
            Err(e) => {
                let notice = lock(&self.station).note_undecodable(&e.to_string());
                if !self.logged_undecodable {
                    self.logged_undecodable = true;
                    warn!(device = %device, reason = "protocol_error", error = %e, "iec104.undecodable_asdu: {notice:?}");
                }
                return;
            }
        };
        self.interrogation_event(&asdu);
        let notices = lock(&self.station).apply(&asdu, now_utc(), self.settings.time);
        for notice in notices {
            match notice {
                Notice::EndOfInitialisation { cause } => info!(device = %device, cause, "iec104.end_of_initialisation"),
                Notice::UnknownType(id) => {
                    if !self.logged_unknown.contains(&id) {
                        self.logged_unknown.push(id);
                        warn!(device = %device, reason = "protocol_error", type_id = id,
                              error = %format!("an ASDU of type {id} is not read by this driver and is ignored"),
                              "iec104.unknown_type");
                    }
                }
                Notice::Negative { type_id, common_address, cause } => {
                    debug!(device = %device, type_id, common_address, cause, "iec104.negative");
                }
                Notice::Undecodable(_) => {}
            }
        }
    }

    fn interrogation_event(&mut self, a: &Asdu) {
        let Some(gi) = &mut self.gi else { return };
        let h = &a.header;
        let wanted = match gi.kind {
            Kind::General => asdu::type_id::C_IC_NA_1,
            Kind::Counter => asdu::type_id::C_CI_NA_1,
        };
        if h.type_id != wanted || h.common_address != gi.common_address {
            return;
        }
        if !matches!(a.body, Body::Interrogation { .. } | Body::CounterInterrogation { .. }) {
            return;
        }
        if h.cause >= asdu::cot::UNKNOWN_TYPE && h.cause <= asdu::cot::UNKNOWN_OBJECT_ADDRESS {
            self.finish_interrogation(Err(InterrogationError::Refused { cause: h.cause }));
        } else if h.cause == asdu::cot::ACTIVATION_CON {
            if h.negative {
                self.finish_interrogation(Err(InterrogationError::Refused { cause: asdu::cot::ACTIVATION_CON }));
            } else {
                gi.state = GiState::AwaitTermination;
            }
        } else if h.cause == asdu::cot::ACTIVATION_TERM {
            self.finish_interrogation(Ok(()));
        }
    }
}
