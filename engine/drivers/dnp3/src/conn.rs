//! One connection to an outstation, run by its own task, so that link requests and unsolicited responses are
//! answered between two scans. [`wire`](crate::wire) carries its frames: TCP, a serial line or UDP.
//!
//! Everything that goes out is a link-layer reply (ACK, LINK_STATUS, NOT_SUPPORTED), RESET_LINK_STATES or an application
//! fragment built from [`Request`], which has no way to express a write or a control (ADR-0008).
//!
//! With `link_confirm` (D-773) the user data goes out as CONFIRMED_USER_DATA, one frame at a time: the next one leaves when
//! the outstation has acknowledged the one before, and one without an answer is sent again, twice at most.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use opentag_core::push::PushSink;
use opentag_core::sync::lock;
use opentag_core::value::now_utc;
use opentag_dnp3::app::Request;
use opentag_dnp3::link::{self, primary, secondary, Frame};
use opentag_dnp3::response::{parse_response, Iin, Response};
use opentag_dnp3::transport::{segment, Reassembler};

use crate::params::DeviceTime;
use crate::station::{Notice, Station};
use crate::wire::{self, Addresses, Held, Target, Wire};

/// Largest application fragment accepted. DNP3 outstations default to 2048 bytes.
const MAX_FRAGMENT: usize = 64 * 1024;

/// How often a confirmed frame is sent before the outstation counts as silent. The tries together take less than one request may.
const LINK_TRIES: u32 = 3;

#[derive(Debug, Clone)]
pub struct Settings {
    pub device: String,
    pub master: u16,
    pub outstation: u16,
    pub device_time: DeviceTime,
    /// One request: each fragment of its response must arrive within this time of the one before.
    pub timeout: Duration,
    /// Send user data with link-layer confirmation.
    pub link_confirm: bool,
    /// A slow line: a part of a fragment that arrives gives the rest of it `timeout` again.
    pub slow_line: bool,
}

/// How a request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reply {
    /// Every IIN bit seen in the response's fragments.
    pub iin: Iin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExchangeError {
    Timeout,
    Lost(String),
    /// The response cannot be decoded.
    Decode(String),
}

type Answer = Result<Reply, ExchangeError>;

struct Command {
    request: Request,
    reply: oneshot::Sender<Answer>,
}

pub struct Session {
    commands: mpsc::Sender<Command>,
    alive: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
    on_end: EndSlot,
    /// `None` once the port was left.
    held: Option<Held>,
    /// The network address the frames go to (D-781).
    pub reached: Option<std::net::SocketAddr>,
}

type EndSlot = Arc<Mutex<Option<PushSink>>>;

impl Drop for Session {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Session {
    /// One attempt to open the port, or to join the devices that share it. Over UDP and on a serial line that says nothing
    /// about the outstation yet: its answer to the first request does.
    pub async fn open(target: &Target, settings: Settings, station: Arc<Mutex<Station>>) -> Result<Self, String> {
        let addresses = Addresses { master: settings.master, outstation: settings.outstation };
        let (held, wire) = wire::open(target, addresses, settings.timeout).await?;
        let (tx, rx) = mpsc::channel(4);
        let alive = Arc::new(AtomicBool::new(true));
        let on_end = Arc::new(Mutex::new(None));
        let link = Link {
            on_end: on_end.clone(),
            settings,
            station,
            wire,
            reassembler: Reassembler::new(MAX_FRAGMENT),
            transport_seq: 0,
            app_seq: 0,
            expected_fcb: None,
            confirmed: Confirmed::default(),
            last_unsolicited: None,
            pending: None,
            stray_logged: false,
            address_logged: false,
        };
        let flag = alive.clone();
        let task = tokio::spawn(async move {
            link.run(rx).await;
            flag.store(false, Ordering::SeqCst);
        });
        let reached = held.reached;
        Ok(Self { commands: tx, alive, task, on_end, held: Some(held), reached })
    }

    /// End the connection and leave the port, which can be opened again when this returns.
    pub async fn close(mut self) {
        self.task.abort();
        if let Some(held) = self.held.take() {
            held.leave().await;
        }
    }

    /// Tell `sink` when this connection ends (a closed sink of an older connection ignores it).
    pub fn report_end_to(&self, sink: PushSink) {
        *lock(&self.on_end) = Some(sink);
        if !self.alive() {
            if let Some(sink) = lock(&self.on_end).take() {
                sink.lost("the connection ended");
            }
        }
    }

    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// Send one request and wait for the whole response. A CONFIRM is never sent through here: the connection
    /// confirms responses that ask for it itself.
    pub async fn exchange(&self, request: Request) -> Answer {
        let (reply, answer) = oneshot::channel();
        let gone = || ExchangeError::Lost("the connection is closed".into());
        let _turn = self.held.as_ref().ok_or_else(gone)?.turn().await.map_err(ExchangeError::Lost)?;
        self.commands.send(Command { request, reply }).await.map_err(|_| gone())?;
        answer.await.map_err(|_| gone())?
    }
}

struct Pending {
    reply: oneshot::Sender<Answer>,
    /// Application sequence of the next fragment of the response.
    seq: u8,
    first: bool,
    iin: u16,
    deadline: Instant,
}

/// The confirmed user data on its way to the outstation.
#[derive(Default)]
struct Confirmed {
    /// Transport segments that wait for their turn.
    queue: VecDeque<Vec<u8>>,
    /// The frame that waits for its acknowledgement.
    sent: Option<Unacknowledged>,
    /// The frame count bit of the next frame; `None` until the outstation has acknowledged RESET_LINK_STATES.
    fcb: Option<bool>,
}

struct Unacknowledged {
    control: u8,
    data: Vec<u8>,
    tries: u32,
    deadline: Instant,
}

struct Link {
    on_end: EndSlot,
    settings: Settings,
    station: Arc<Mutex<Station>>,
    wire: Wire,
    reassembler: Reassembler,
    transport_seq: u8,
    app_seq: u8,
    /// Frame count bit the next confirmed user data frame must carry (`None`: take whatever comes).
    expected_fcb: Option<bool>,
    confirmed: Confirmed,
    last_unsolicited: Option<Vec<u8>>,
    pending: Option<Pending>,
    stray_logged: bool,
    address_logged: bool,
}

impl Link {
    async fn run(mut self, mut commands: mpsc::Receiver<Command>) {
        let why = loop {
            let deadline = self.pending.as_ref().map(|p| p.deadline);
            let resend = self.confirmed.sent.as_ref().map(|s| s.deadline);
            tokio::select! {
                command = commands.recv() => {
                    let Some(command) = command else { return };
                    if let Err(e) = self.send_request(command).await {
                        break e;
                    }
                }
                got = self.wire.recv() => {
                    let handled = match got {
                        Ok(frame) => self.frame(frame).await,
                        Err(e) => Err(e),
                    };
                    if let Err(e) = handled {
                        break e;
                    }
                }
                () = tokio::time::sleep_until(resend.unwrap_or_else(Instant::now)), if resend.is_some() => {
                    if let Err(e) = self.not_acknowledged().await {
                        break e;
                    }
                }
                () = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    self.finish(Err(ExchangeError::Timeout));
                }
            }
        };
        debug!(device = %self.settings.device, reason = %why, "dnp3.connection_ended");
        self.finish(Err(ExchangeError::Lost(why.clone())));
        // a subscribing device's worker looks after the connection at once instead of at the next scan
        if let Some(sink) = lock(&self.on_end).take() {
            sink.lost(format!("the connection ended: {why}"));
        }
        // answer whatever is already waiting, then refuse the rest by closing the channel
        commands.close();
        while let Some(command) = commands.recv().await {
            let _ = command.reply.send(Err(ExchangeError::Lost(why.clone())));
        }
    }

    fn finish(&mut self, answer: Answer) {
        if let Some(p) = self.pending.take() {
            let _ = p.reply.send(answer);
        }
    }

    async fn send_link(&mut self, control: u8, data: Vec<u8>) -> Result<(), String> {
        let frame =
            Frame { control: link::DIR | control, dest: self.settings.outstation, src: self.settings.master, data };
        let bytes = link::encode(&frame).map_err(|e| e.to_string())?;
        self.wire.send(&bytes, self.settings.timeout).await
    }

    async fn send_fragment(&mut self, request: &Request, seq: u8) -> Result<(), String> {
        let mut transport = self.transport_seq;
        let segments = segment(&request.encode(seq), &mut transport);
        self.transport_seq = transport;
        if self.settings.link_confirm {
            self.confirmed.queue.extend(segments);
            return self.next_confirmed().await;
        }
        for s in segments {
            self.send_link(link::PRM | primary::UNCONFIRMED_USER_DATA, s).await?;
        }
        Ok(())
    }

    /// Send the next frame that wants an acknowledgement, unless one is still waiting for its own.
    async fn next_confirmed(&mut self) -> Result<(), String> {
        if self.confirmed.sent.is_some() || self.confirmed.queue.is_empty() {
            return Ok(());
        }
        match self.confirmed.fcb {
            None => self.send_confirmed(link::PRM | primary::RESET_LINK_STATES, Vec::new(), 1).await,
            Some(fcb) => {
                let data = self.confirmed.queue.pop_front().unwrap_or_default();
                let bits = link::PRM | link::FCV | if fcb { link::FCB } else { 0 };
                self.send_confirmed(bits | primary::CONFIRMED_USER_DATA, data, 1).await
            }
        }
    }

    async fn send_confirmed(&mut self, control: u8, data: Vec<u8>, tries: u32) -> Result<(), String> {
        let deadline = Instant::now() + self.settings.timeout / (LINK_TRIES + 1);
        self.confirmed.sent = Some(Unacknowledged { control, data: data.clone(), tries, deadline });
        self.send_link(control, data).await
    }

    /// The outstation did not acknowledge in time: send the frame again, and in the end let the request fail.
    async fn not_acknowledged(&mut self) -> Result<(), String> {
        let Some(sent) = self.confirmed.sent.take() else { return Ok(()) };
        if sent.tries < LINK_TRIES {
            return self.send_confirmed(sent.control, sent.data, sent.tries + 1).await;
        }
        self.confirmed = Confirmed::default();
        self.finish(Err(ExchangeError::Timeout));
        Ok(())
    }

    /// The outstation's answer to a frame of ours.
    async fn link_answer(&mut self, function: u8) -> Result<(), String> {
        let Some(sent) = self.confirmed.sent.take() else { return Ok(()) };
        match function {
            secondary::ACK => {
                // after a reset the first frame has the bit set, then it alternates
                self.confirmed.fcb = Some(self.confirmed.fcb.is_none_or(|fcb| !fcb));
            }
            // it has forgotten the link: reset it, then send the frame again
            secondary::NACK if self.confirmed.fcb.is_some() => {
                self.confirmed.fcb = None;
                self.confirmed.queue.push_front(sent.data);
            }
            _ => {
                self.confirmed.sent = Some(sent); // no answer to this frame, or a refused reset: the deadline decides
                return Ok(());
            }
        }
        self.next_confirmed().await
    }

    async fn send_request(&mut self, command: Command) -> Result<(), String> {
        // an earlier request whose caller gave up is forgotten
        self.pending = None;
        let seq = self.app_seq;
        self.app_seq = (seq + 1) & 0x0F;
        self.pending = Some(Pending {
            reply: command.reply,
            seq,
            first: true,
            iin: 0,
            deadline: Instant::now() + self.settings.timeout,
        });
        self.send_fragment(&command.request, seq).await
    }

    async fn frame(&mut self, frame: Frame) -> Result<(), String> {
        if frame.dest != self.settings.master || frame.src != self.settings.outstation || frame.from_master() {
            if !self.address_logged {
                self.address_logged = true;
                warn!(device = %self.settings.device, reason = "protocol_error", source = frame.src, destination = frame.dest,
                      error = %format!("a frame from station {} to {} is not from outstation {} to master {}: check the addresses",
                              frame.src, frame.dest, self.settings.outstation, self.settings.master),
                      "dnp3.unexpected_address");
            }
            return Ok(());
        }
        if !frame.is_primary() {
            return self.link_answer(frame.function()).await;
        }
        let fcb = frame.control & link::FCB != 0;
        match frame.function() {
            primary::UNCONFIRMED_USER_DATA => self.segment(&frame.data).await?,
            primary::CONFIRMED_USER_DATA => {
                self.send_link(secondary::ACK, Vec::new()).await?;
                if self.expected_fcb.is_none_or(|want| want == fcb) {
                    self.expected_fcb = Some(!fcb);
                    self.segment(&frame.data).await?;
                }
            }
            primary::RESET_LINK_STATES => {
                self.expected_fcb = Some(true);
                self.send_link(secondary::ACK, Vec::new()).await?;
            }
            primary::TEST_LINK_STATES => self.send_link(secondary::ACK, Vec::new()).await?,
            primary::REQUEST_LINK_STATUS => self.send_link(secondary::LINK_STATUS, Vec::new()).await?,
            _ => self.send_link(secondary::NOT_SUPPORTED, Vec::new()).await?,
        }
        Ok(())
    }

    async fn segment(&mut self, segment: &[u8]) -> Result<(), String> {
        match self.reassembler.push(segment) {
            Ok(Some(fragment)) => self.fragment(fragment).await,
            Ok(None) => {
                if let Some(p) = self.pending.as_mut().filter(|_| self.settings.slow_line) {
                    p.deadline = Instant::now() + self.settings.timeout;
                }
                Ok(())
            }
            Err(e) => {
                debug!(device = %self.settings.device, error = %e, "dnp3.transport_error");
                Ok(())
            }
        }
    }

    async fn fragment(&mut self, fragment: Vec<u8>) -> Result<(), String> {
        let response = match parse_response(&fragment) {
            Ok(r) => r,
            Err(e) => {
                // not confirmed: the outstation keeps its events
                if self.pending.is_some() {
                    self.finish(Err(ExchangeError::Decode(e.to_string())));
                } else if !self.stray_logged {
                    self.stray_logged = true;
                    warn!(device = %self.settings.device, reason = "protocol_error", error = %e, "dnp3.undecodable_report");
                }
                return Ok(());
            }
        };
        if response.uns {
            return self.unsolicited(fragment, response).await;
        }
        let expected = self.pending.as_ref().is_some_and(|p| p.seq == response.seq && p.first == response.fir);
        if !expected {
            debug!(device = %self.settings.device, seq = response.seq, "dnp3.stray_response");
            return Ok(());
        }
        self.apply(&response);
        if response.con {
            self.send_fragment(&Request::Confirm { unsolicited: false }, response.seq).await?;
        }
        let timeout = self.settings.timeout;
        let Some(p) = self.pending.as_mut() else { return Ok(()) };
        p.iin |= response.iin.0;
        if response.fin {
            let iin = Iin(p.iin);
            self.finish(Ok(Reply { iin }));
        } else {
            p.first = false;
            p.seq = (p.seq + 1) & 0x0F;
            p.deadline = Instant::now() + timeout;
        }
        Ok(())
    }

    async fn unsolicited(&mut self, fragment: Vec<u8>, response: Response) -> Result<(), String> {
        // A retransmission (our confirm was late or lost) is confirmed again but not applied again. A response
        // without objects is the outstation's start-up message and is always taken in: a second restart sends the
        // same bytes as the first, and IIN1.7 (which we never clear) cannot tell them apart.
        if response.measurements.is_empty() || self.last_unsolicited.as_deref() != Some(&fragment[..]) {
            self.apply(&response);
            self.last_unsolicited = Some(fragment);
        }
        if response.con {
            self.send_fragment(&Request::Confirm { unsolicited: true }, response.seq).await?;
        }
        Ok(())
    }

    fn apply(&mut self, response: &Response) {
        let notices = lock(&self.station).apply(response, now_utc(), self.settings.device_time);
        let device = &self.settings.device;
        for notice in notices {
            match notice {
                Notice::EventBufferOverflow => {
                    warn!(device = %device, reason = "protocol_error",
                          error = "the outstation's event buffer overflowed (IIN2.3): events were lost; an integrity poll follows",
                          "dnp3.event_buffer_overflow");
                }
                Notice::DeviceRestart => info!(device = %device, "dnp3.device_restart"),
                Notice::UnsolicitedStartup => {
                    info!(device = %device, "dnp3.outstation_startup: unsolicited reporting is asked for again");
                }
                Notice::NeedTime => {
                    info!(device = %device, "dnp3.need_time: the outstation's clock is not set; opentag does not set it");
                }
            }
        }
    }
}
