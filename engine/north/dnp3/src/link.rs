//! The link and transport layers of one connection: bytes in, application fragments and link replies out.
//!
//! A frame is used only if it comes from a master (DIR set), is addressed to this outstation and, when the master list
//! is not empty, comes from a listed address. Everything else is counted and dropped. Broadcast frames (destination
//! 0xFFFC to 0xFFFF) are dropped too: this outstation never answers a broadcast, and there is nothing in it a broadcast
//! could change.

use std::collections::HashMap;

use opentag_dnp3::link::{self, outstation, primary, secondary, Decoder, Frame, FCB, FCV};
use opentag_dnp3::transport::{segment, Reassembler};

/// The largest application fragment accepted from a master (requests are short; a larger one is hostile or broken).
const MAX_REQUEST_FRAGMENT: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A reply of the link layer to send (ACK, NACK, LINK_STATUS, NOT_SUPPORTED).
    Reply(Frame),
    /// A whole application fragment, from the master at this address.
    Fragment { master: u16, bytes: Vec<u8> },
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LinkStats {
    /// Frames dropped: wrong destination, a source that is not a listed master, broadcast, not from a master.
    pub dropped: u64,
    /// Transport segments lost or out of order.
    pub transport_errors: u64,
}

pub struct Link {
    local: u16,
    masters: Vec<u16>,
    decoder: Decoder,
    /// Bad frames of the decoders before this one (a datagram starts a new one).
    bad_before: u64,
    reassemblers: HashMap<u16, Reassembler>,
    /// The FCB the next confirmed frame of the master has to carry; `None` until the master resets the link.
    expected_fcb: Option<bool>,
    tx_seq: u8,
    stats: LinkStats,
}

impl Link {
    pub fn new(local: u16, masters: Vec<u16>) -> Self {
        Link {
            local,
            masters,
            decoder: Decoder::new(),
            bad_before: 0,
            reassemblers: HashMap::new(),
            expected_fcb: None,
            tx_seq: 0,
            stats: LinkStats::default(),
        }
    }

    pub fn stats(&self) -> LinkStats {
        LinkStats { dropped: self.stats.dropped, transport_errors: self.stats.transport_errors }
    }

    /// Frames with a bad CRC or start that the decoder skipped.
    pub fn bad_frames(&self) -> u64 {
        self.bad_before + self.decoder.errors()
    }

    /// Feed bytes of the stream; whatever they complete comes back in order.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Event> {
        self.decoder.push(bytes);
        let mut out = Vec::new();
        while let Some(frame) = self.decoder.next_frame() {
            self.on_frame(frame, &mut out);
        }
        out
    }

    /// Feed a datagram. It holds whole frames: what is left over does not go together with the next one.
    pub fn feed_datagram(&mut self, bytes: &[u8]) -> Vec<Event> {
        self.bad_before += self.decoder.errors();
        self.decoder = Decoder::new();
        self.feed(bytes)
    }

    /// Whether `datagram` starts with a frame this outstation would use: only that makes its sender a master over UDP.
    pub fn is_for(local: u16, masters: &[u16], datagram: &[u8]) -> bool {
        let mut decoder = Decoder::new();
        decoder.push(datagram);
        decoder.next_frame().is_some_and(|f| {
            f.from_master() && f.is_primary() && f.dest == local && (masters.is_empty() || masters.contains(&f.src))
        })
    }

    fn on_frame(&mut self, frame: Frame, out: &mut Vec<Event>) {
        if !frame.from_master() || !frame.is_primary() || frame.dest != self.local {
            self.stats.dropped += 1;
            return;
        }
        if !self.masters.is_empty() && !self.masters.contains(&frame.src) {
            self.stats.dropped += 1;
            return;
        }
        let master = frame.src;
        let reply = |function: u8| Event::Reply(outstation::reply(master, self.local, function));
        let fcv = frame.control & FCV != 0;
        let fcb = frame.control & FCB != 0;
        match frame.function() {
            primary::RESET_LINK_STATES => {
                self.expected_fcb = Some(true);
                self.reassemblers.remove(&master);
                out.push(reply(secondary::ACK));
            }
            primary::TEST_LINK_STATES => match self.expected_fcb {
                None => out.push(reply(secondary::NACK)),
                Some(expected) => {
                    if !fcv || fcb == expected {
                        self.expected_fcb = Some(!expected);
                    }
                    out.push(reply(secondary::ACK));
                }
            },
            primary::CONFIRMED_USER_DATA => match self.expected_fcb {
                None => out.push(reply(secondary::NACK)),
                Some(expected) => {
                    let fresh = !fcv || fcb == expected;
                    if fresh {
                        self.expected_fcb = Some(!expected);
                    }
                    out.push(reply(secondary::ACK));
                    // a repeated frame (its ACK was lost) is acknowledged again and not used twice
                    if fresh {
                        self.user_data(master, &frame.data, out);
                    }
                }
            },
            primary::UNCONFIRMED_USER_DATA => self.user_data(master, &frame.data, out),
            primary::REQUEST_LINK_STATUS => out.push(reply(secondary::LINK_STATUS)),
            _ => out.push(reply(secondary::NOT_SUPPORTED)),
        }
    }

    fn user_data(&mut self, master: u16, segment: &[u8], out: &mut Vec<Event>) {
        let reassembler = self.reassemblers.entry(master).or_insert_with(|| Reassembler::new(MAX_REQUEST_FRAGMENT));
        match reassembler.push(segment) {
            Ok(Some(bytes)) => out.push(Event::Fragment { master, bytes }),
            Ok(None) => {}
            Err(_) => self.stats.transport_errors += 1,
        }
    }

    /// An application fragment as link frames to `master`: transport segments, each in an UNCONFIRMED_USER_DATA frame.
    pub fn encode(&mut self, master: u16, fragment: &[u8]) -> Vec<Vec<u8>> {
        let segments = segment(fragment, &mut self.tx_seq).into_iter();
        segments
            .map(|segment| {
                let frame = outstation::user_data(master, self.local, segment);
                link::encode(&frame).expect("a transport segment fits a link frame")
            })
            .collect()
    }

    /// A link reply as wire bytes.
    pub fn encode_reply(frame: &Frame) -> Vec<u8> {
        link::encode(frame).expect("a link reply has no data")
    }
}
