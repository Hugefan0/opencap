//! The APCI state machine of the controlled station, without I/O: the data transfer state (STARTDT and STOPDT), the
//! sequence numbers, the k and w windows and the timers t1, t2 and t3 (IEC 60870-5-104 section 5). The caller feeds it
//! the bytes that arrive and the clock, and sends the frames it returns.
//!
//! - **STOPPED / STARTED.** (A connection of a redundancy group is stopped by [`Link::stop`] too, when another one starts.) A connection starts stopped. STARTDT act starts data transfer (answered with STARTDT con),
//!   STOPDT act stops it (STOPDT con). TESTFR act is answered in both states. An I frame in the stopped state is a
//!   protocol error and ends the connection.
//! - **Sequence.** An I frame whose send number is not the next one expected, and an acknowledgement for a frame never
//!   sent, end the connection.
//! - **k.** At most `k` I frames are sent and unacknowledged: [`Link::can_send`] is false while the window is full.
//! - **w, t2.** An S frame goes out after `w` received I frames, or `t2` after the first one that is not yet
//!   acknowledged, unless an I frame carried the acknowledgement first.
//! - **t1.** An I frame that is not acknowledged within `t1`, or a TESTFR act that is not answered within `t1`, ends the
//!   connection.
//! - **t3.** After `t3` without any frame from the master a TESTFR act is sent.

use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, Instant};

use opentag_iec104::apci::{self, seq_add, seq_dist, ApciError, Apdu, Decoder, UFunction};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinkCfg {
    pub k: u16,
    pub w: u16,
    pub t1: Duration,
    pub t2: Duration,
    pub t3: Duration,
}

/// Why the connection must be closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    Framing(ApciError),
    /// An I frame before STARTDT.
    NotStarted,
    /// A send number that is not the next expected one (`got`, `expected`).
    SendSequence {
        got: u16,
        expected: u16,
    },
    /// An acknowledgement of a frame that was never sent (`got`, the next to send).
    ReceiveSequence {
        got: u16,
        next: u16,
    },
    /// Nothing acknowledged an I frame, or answered a TESTFR, within t1.
    T1(&'static str),
    /// The ASDU does not fit an APDU.
    Encode(ApciError),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkError::Framing(e) => write!(f, "framing: {e}"),
            LinkError::NotStarted => f.write_str("I frame before STARTDT"),
            LinkError::SendSequence { got, expected } => write!(f, "send sequence number {got}, expected {expected}"),
            LinkError::ReceiveSequence { got, next } => {
                write!(f, "acknowledgement {got} of a frame not sent yet (next is {next})")
            }
            LinkError::T1(what) => write!(f, "t1 expired waiting for {what}"),
            LinkError::Encode(e) => write!(f, "cannot encode: {e}"),
        }
    }
}

impl std::error::Error for LinkError {}

/// What a chunk of received bytes led to.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Received {
    /// Frames to send now (STARTDT con, STOPDT con, TESTFR con, an S frame).
    pub frames: Vec<Vec<u8>>,
    /// The ASDUs of the I frames, in order.
    pub asdus: Vec<Vec<u8>>,
    /// Data transfer started (`Some(true)`) or stopped (`Some(false)`) by this chunk; the last change.
    pub transfer: Option<bool>,
}

#[derive(Debug)]
pub struct Link {
    cfg: LinkCfg,
    decoder: Decoder,
    started: bool,
    /// N(S) of the next I frame sent.
    vs: u16,
    /// N(S) expected of the next I frame received, which is the N(R) we send.
    vr: u16,
    /// Sent and not yet acknowledged: (send number, when).
    unacked: VecDeque<(u16, Instant)>,
    /// I frames received that no frame of ours has acknowledged yet.
    recv_unacked: u16,
    /// When the oldest of them arrived (t2).
    recv_since: Option<Instant>,
    last_rx: Instant,
    /// A TESTFR act we sent, waiting for its confirmation.
    testfr_sent: Option<Instant>,
}

impl Link {
    pub fn new(cfg: LinkCfg, now: Instant) -> Self {
        Self {
            cfg,
            decoder: Decoder::new(),
            started: false,
            vs: 0,
            vr: 0,
            unacked: VecDeque::new(),
            recv_unacked: 0,
            recv_since: None,
            last_rx: now,
            testfr_sent: None,
        }
    }

    pub fn started(&self) -> bool {
        self.started
    }

    /// Stop data transfer from this side, without a frame: another connection of the redundancy group has it now. What was
    /// sent is still acknowledged, and test frames go on.
    pub fn stop(&mut self) {
        self.started = false;
    }

    /// The window has room and data transfer is on.
    pub fn can_send(&self) -> bool {
        self.started && self.unacked.len() < usize::from(self.cfg.k)
    }

    /// I frames sent and not yet acknowledged.
    pub fn in_flight(&self) -> usize {
        self.unacked.len()
    }

    /// Bytes from the socket.
    pub fn feed(&mut self, now: Instant, bytes: &[u8]) -> Result<Received, LinkError> {
        self.decoder.push(bytes);
        let mut out = Received::default();
        loop {
            match self.decoder.next_apdu() {
                Ok(Some(apdu)) => {
                    self.last_rx = now;
                    self.on_apdu(now, apdu, &mut out)?;
                }
                Ok(None) => return Ok(out),
                Err(e) => return Err(LinkError::Framing(e)),
            }
        }
    }

    fn on_apdu(&mut self, now: Instant, apdu: Apdu, out: &mut Received) -> Result<(), LinkError> {
        match apdu {
            Apdu::U(UFunction::StartDtAct) => {
                self.started = true;
                out.transfer = Some(true);
                out.frames.push(apci::encode_u(UFunction::StartDtCon));
            }
            Apdu::U(UFunction::StopDtAct) => {
                self.started = false;
                out.transfer = Some(false);
                out.frames.push(apci::encode_u(UFunction::StopDtCon));
            }
            Apdu::U(UFunction::TestFrAct) => out.frames.push(apci::encode_u(UFunction::TestFrCon)),
            Apdu::U(UFunction::TestFrCon) => self.testfr_sent = None,
            // a master sends neither; harmless
            Apdu::U(UFunction::StartDtCon | UFunction::StopDtCon) => {}
            Apdu::S { recv } => self.acknowledge(recv)?,
            Apdu::I { send, recv, asdu } => {
                if !self.started {
                    return Err(LinkError::NotStarted);
                }
                if send != self.vr {
                    return Err(LinkError::SendSequence { got: send, expected: self.vr });
                }
                self.vr = seq_add(self.vr, 1);
                self.acknowledge(recv)?;
                self.recv_unacked += 1;
                self.recv_since.get_or_insert(now);
                out.asdus.push(asdu);
                if self.recv_unacked >= self.cfg.w {
                    out.frames.push(self.s_frame());
                }
            }
        }
        Ok(())
    }

    fn s_frame(&mut self) -> Vec<u8> {
        self.recv_unacked = 0;
        self.recv_since = None;
        apci::encode_s(self.vr)
    }

    /// The master acknowledges every I frame before `recv`.
    fn acknowledge(&mut self, recv: u16) -> Result<(), LinkError> {
        let oldest = self.unacked.front().map_or(self.vs, |(s, _)| *s);
        let n = usize::from(seq_dist(oldest, recv));
        if n > self.unacked.len() {
            return Err(LinkError::ReceiveSequence { got: recv, next: self.vs });
        }
        self.unacked.drain(..n);
        Ok(())
    }

    /// The I frame carrying `asdu`. The caller checks [`can_send`](Self::can_send) first.
    pub fn send_i(&mut self, now: Instant, asdu: &[u8]) -> Result<Vec<u8>, LinkError> {
        let frame = apci::encode_i(self.vs, self.vr, asdu).map_err(LinkError::Encode)?;
        self.unacked.push_back((self.vs, now));
        self.vs = seq_add(self.vs, 1);
        // the frame carries N(R): nothing to acknowledge any more
        self.recv_unacked = 0;
        self.recv_since = None;
        Ok(frame)
    }

    /// The timers, at `now`: the frames due (an S frame after t2, a TESTFR act after t3), or the error when t1 ran out.
    pub fn tick(&mut self, now: Instant) -> Result<Vec<Vec<u8>>, LinkError> {
        if let Some((_, sent)) = self.unacked.front() {
            if now >= *sent + self.cfg.t1 {
                return Err(LinkError::T1("the acknowledgement of an I frame"));
            }
        }
        if let Some(sent) = self.testfr_sent {
            if now >= sent + self.cfg.t1 {
                return Err(LinkError::T1("the confirmation of TESTFR"));
            }
        }
        let mut frames = Vec::new();
        if let Some(since) = self.recv_since {
            if now >= since + self.cfg.t2 {
                frames.push(self.s_frame());
            }
        }
        if self.testfr_sent.is_none() && now >= self.last_rx + self.cfg.t3 {
            frames.push(apci::encode_u(UFunction::TestFrAct));
            self.testfr_sent = Some(now);
        }
        Ok(frames)
    }

    /// The next moment [`tick`](Self::tick) has something to do.
    pub fn deadline(&self) -> Instant {
        let mut at = self.testfr_sent.map_or(self.last_rx + self.cfg.t3, |s| s + self.cfg.t1);
        if let Some((_, sent)) = self.unacked.front() {
            at = at.min(*sent + self.cfg.t1);
        }
        if let Some(since) = self.recv_since {
            at = at.min(since + self.cfg.t2);
        }
        at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T1: Duration = Duration::from_secs(15);
    const T2: Duration = Duration::from_secs(10);
    const T3: Duration = Duration::from_secs(20);

    fn link(k: u16, w: u16) -> (Link, Instant) {
        let now = Instant::now();
        (Link::new(LinkCfg { k, w, t1: T1, t2: T2, t3: T3 }, now), now)
    }

    fn i_frame(send: u16, recv: u16) -> Vec<u8> {
        apci::encode_i(send, recv, &[100, 1, 6, 0, 1, 0, 0, 0, 0, 20]).unwrap()
    }

    #[test]
    fn a_stopped_link_takes_acknowledgements_and_test_frames_and_no_requests() {
        let (mut l, now) = link(12, 8);
        l.feed(now, &apci::encode_u(UFunction::StartDtAct)).unwrap();
        l.send_i(now, &[1]).unwrap();
        l.stop();
        assert!(!l.started() && !l.can_send());
        assert_eq!(l.feed(now, &apci::encode_s(1)).unwrap(), Received::default());
        assert_eq!(l.in_flight(), 0);
        assert_eq!(
            l.feed(now, &apci::encode_u(UFunction::TestFrAct)).unwrap().frames,
            [apci::encode_u(UFunction::TestFrCon)]
        );
        assert_eq!(l.feed(now, &i_frame(0, 1)), Err(LinkError::NotStarted));
    }

    #[test]
    fn startdt_stopdt_and_testfr() {
        let (mut l, now) = link(12, 8);
        assert!(!l.started() && !l.can_send());
        let r = l.feed(now, &apci::encode_u(UFunction::StartDtAct)).unwrap();
        assert_eq!(r.frames, [[0x68, 4, 0x0B, 0, 0, 0]]);
        assert_eq!(r.transfer, Some(true));
        assert!(l.started() && l.can_send());
        let r = l.feed(now, &apci::encode_u(UFunction::TestFrAct)).unwrap();
        assert_eq!(r.frames, [[0x68, 4, 0x83, 0, 0, 0]]);
        assert_eq!(r.transfer, None);
        let r = l.feed(now, &apci::encode_u(UFunction::StopDtAct)).unwrap();
        assert_eq!(r.frames, [[0x68, 4, 0x23, 0, 0, 0]]);
        assert_eq!(r.transfer, Some(false));
        assert!(!l.started() && !l.can_send());
        // TESTFR is answered while stopped too
        assert_eq!(l.feed(now, &apci::encode_u(UFunction::TestFrAct)).unwrap().frames.len(), 1);
    }

    #[test]
    fn an_i_frame_before_startdt_ends_the_connection() {
        let (mut l, now) = link(12, 8);
        assert_eq!(l.feed(now, &i_frame(0, 0)), Err(LinkError::NotStarted));
    }

    #[test]
    fn received_frames_are_numbered_and_acknowledged_after_w() {
        let (mut l, now) = link(12, 3);
        l.feed(now, &apci::encode_u(UFunction::StartDtAct)).unwrap();
        let r = l.feed(now, &i_frame(0, 0)).unwrap();
        assert_eq!((r.asdus.len(), r.frames.len()), (1, 0));
        let r = l.feed(now, &i_frame(1, 0)).unwrap();
        assert!(r.frames.is_empty());
        let r = l.feed(now, &i_frame(2, 0)).unwrap();
        assert_eq!(r.frames, [apci::encode_s(3)], "an S frame after w = 3 frames");
        // out of order
        assert_eq!(l.feed(now, &i_frame(5, 0)), Err(LinkError::SendSequence { got: 5, expected: 3 }));
    }

    #[test]
    fn t2_sends_the_acknowledgement_unless_a_sent_frame_carried_it() {
        let (mut l, now) = link(12, 8);
        l.feed(now, &apci::encode_u(UFunction::StartDtAct)).unwrap();
        l.feed(now, &i_frame(0, 0)).unwrap();
        assert_eq!(l.tick(now + T2 - Duration::from_millis(1)).unwrap(), Vec::<Vec<u8>>::new());
        assert_eq!(l.tick(now + T2).unwrap(), [apci::encode_s(1)]);
        assert_eq!(l.tick(now + T2).unwrap(), Vec::<Vec<u8>>::new(), "acknowledged once");
        // an I frame of ours carries N(R) = 2
        l.feed(now + T2, &i_frame(1, 0)).unwrap();
        let sent = l.send_i(now + T2, &[1, 2, 3, 4, 5, 6]).unwrap();
        assert_eq!(apci::decode(&sent), Ok(Apdu::I { send: 0, recv: 2, asdu: vec![1, 2, 3, 4, 5, 6] }));
        // the master acknowledges ours; 20 s after its last frame (t3) only a TESTFR is due, no S frame
        l.feed(now + T2, &apci::encode_s(1)).unwrap();
        let f = l.tick(now + T2 + T3).unwrap();
        assert_eq!(f, [apci::encode_u(UFunction::TestFrAct)]);
    }

    #[test]
    fn the_k_window_closes_and_an_acknowledgement_opens_it() {
        let (mut l, now) = link(3, 8);
        l.feed(now, &apci::encode_u(UFunction::StartDtAct)).unwrap();
        for i in 0..3u16 {
            assert!(l.can_send(), "{i}");
            let f = l.send_i(now, &[0; 6]).unwrap();
            assert_eq!(apci::decode(&f), Ok(Apdu::I { send: i, recv: 0, asdu: vec![0; 6] }));
        }
        assert!(!l.can_send() && l.in_flight() == 3);
        l.feed(now, &apci::encode_s(2)).unwrap();
        assert!(l.can_send() && l.in_flight() == 1);
        l.feed(now, &apci::encode_s(3)).unwrap();
        assert_eq!(l.in_flight(), 0);
        // an acknowledgement of a frame never sent
        assert_eq!(l.feed(now, &apci::encode_s(4)), Err(LinkError::ReceiveSequence { got: 4, next: 3 }));
    }

    #[test]
    fn an_acknowledgement_may_ride_on_an_i_frame() {
        let (mut l, now) = link(12, 8);
        l.feed(now, &apci::encode_u(UFunction::StartDtAct)).unwrap();
        l.send_i(now, &[0; 6]).unwrap();
        l.send_i(now, &[0; 6]).unwrap();
        l.feed(now, &i_frame(0, 2)).unwrap();
        assert_eq!(l.in_flight(), 0);
    }

    #[test]
    fn the_sequence_numbers_wrap_at_32768() {
        let (mut l, now) = link(12, 8);
        l.feed(now, &apci::encode_u(UFunction::StartDtAct)).unwrap();
        l.vs = 32767;
        l.vr = 32767;
        let f = l.send_i(now, &[0; 6]).unwrap();
        assert_eq!(apci::decode(&f), Ok(Apdu::I { send: 32767, recv: 32767, asdu: vec![0; 6] }));
        assert_eq!(l.in_flight(), 1);
        // the master's I frame 32767 acknowledges ours (N(R) 0 after the wrap); the next one it sends is 0
        l.feed(now, &i_frame(32767, 0)).unwrap();
        assert_eq!(l.in_flight(), 0);
        l.feed(now, &i_frame(0, 0)).unwrap();
        let f = l.send_i(now, &[0; 6]).unwrap();
        assert_eq!(apci::decode(&f), Ok(Apdu::I { send: 0, recv: 1, asdu: vec![0; 6] }));
    }

    #[test]
    fn t1_ends_the_connection_when_a_frame_is_not_acknowledged() {
        let (mut l, now) = link(12, 8);
        l.feed(now, &apci::encode_u(UFunction::StartDtAct)).unwrap();
        l.send_i(now, &[0; 6]).unwrap();
        assert!(l.tick(now + T1 - Duration::from_millis(1)).is_ok());
        assert_eq!(l.tick(now + T1), Err(LinkError::T1("the acknowledgement of an I frame")));
    }

    #[test]
    fn t3_sends_a_test_frame_and_t1_waits_for_its_answer() {
        let (mut l, now) = link(12, 8);
        assert_eq!(l.deadline(), now + T3);
        assert_eq!(l.tick(now + T3 - Duration::from_millis(1)).unwrap().len(), 0);
        assert_eq!(l.tick(now + T3).unwrap(), [apci::encode_u(UFunction::TestFrAct)]);
        assert_eq!(l.tick(now + T3 + T1 - Duration::from_millis(1)).unwrap().len(), 0, "sent once");
        assert_eq!(l.deadline(), now + T3 + T1);
        assert_eq!(l.tick(now + T3 + T1), Err(LinkError::T1("the confirmation of TESTFR")));
        // an answer in time keeps the connection and restarts t3
        let (mut l, now) = link(12, 8);
        l.tick(now + T3).unwrap();
        l.feed(now + T3 + T1 / 2, &apci::encode_u(UFunction::TestFrCon)).unwrap();
        assert_eq!(l.tick(now + T3 + T1).unwrap().len(), 0);
        assert_eq!(l.deadline(), now + T3 + T1 / 2 + T3);
    }

    #[test]
    fn any_frame_from_the_master_restarts_t3() {
        let (mut l, now) = link(12, 8);
        l.feed(now + T3 / 2, &apci::encode_u(UFunction::TestFrAct)).unwrap();
        assert_eq!(l.deadline(), now + T3 / 2 + T3);
    }

    #[test]
    fn framing_errors_end_the_connection() {
        let (mut l, now) = link(12, 8);
        assert_eq!(l.feed(now, &[0x69, 4, 7, 0, 0, 0]), Err(LinkError::Framing(ApciError::BadStart(0x69))));
    }

    #[test]
    fn bytes_that_arrive_in_pieces_are_put_together() {
        let (mut l, now) = link(12, 8);
        let f = apci::encode_u(UFunction::StartDtAct);
        assert_eq!(l.feed(now, &f[..2]).unwrap(), Received::default());
        let r = l.feed(now, &f[2..]).unwrap();
        assert_eq!(r.frames.len(), 1);
        // two frames in one read
        let mut two = apci::encode_u(UFunction::TestFrAct);
        two.extend(apci::encode_u(UFunction::TestFrAct));
        assert_eq!(l.feed(now, &two).unwrap().frames.len(), 2);
    }
}
