//! The TCP connection to an EtherNet/IP device (port 44818): one request at a time, each answered before the next is sent.
//! This is the only module that touches the socket, and the only bytes it sends are what [`codec::encode_request`] makes,
//! which can only be the four requests of [`codec::Request`] (`tests/read_only.rs`). A request without an answer in time
//! closes the connection: the worker reconnects, which also finds a half-open connection that TCP alone would not.

use opentag_core::net;
use std::net::{IpAddr, SocketAddr};

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::codec::{self, CipReply, Request, HEADER_LEN};

#[derive(Debug)]
pub enum ConnError {
    /// No answer within the timeout; the connection is no longer usable.
    Timeout,
    /// The socket failed or the peer closed it.
    Lost(String),
    /// The reply is not a reply to this request.
    Bad(String),
}

pub struct Conn {
    stream: TcpStream,
    /// The address the connection went to (D-781).
    pub peer: SocketAddr,
    session: u32,
    per_request: Duration,
    next_context: u64,
    max_frame: usize,
    open: bool,
}

impl Conn {
    /// Connect and register a session. The timeout covers each step.
    pub async fn open(
        host: &str,
        port: u16,
        bind: Option<IpAddr>,
        per_request: Duration,
        max_reply_bytes: usize,
    ) -> Result<Self, ConnError> {
        let (stream, peer) = match timeout(per_request, net::connect_tcp(host, port, bind)).await {
            Err(_) => return Err(ConnError::Timeout),
            Ok(Err(e)) => return Err(ConnError::Lost(e.to_string())),
            Ok(Ok(s)) => s,
        };
        let _ = stream.set_nodelay(true);
        let mut conn = Self {
            stream,
            peer,
            session: 0,
            per_request,
            next_context: 1,
            max_frame: max_reply_bytes + 256,
            open: true,
        };
        let (h, payload) = conn.exchange(&Request::RegisterSession).await?;
        conn.session = codec::parse_register_reply(&h, &payload).map_err(ConnError::Bad)?;
        Ok(conn)
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// The only place a frame goes to the socket.
    async fn send(&mut self, frame: &[u8]) -> Result<(), ConnError> {
        match timeout(self.per_request, self.stream.write_all(frame)).await {
            Err(_) => Err(self.fail(ConnError::Timeout)),
            Ok(Err(e)) => Err(self.fail(ConnError::Lost(e.to_string()))),
            Ok(Ok(())) => Ok(()),
        }
    }

    fn fail(&mut self, e: ConnError) -> ConnError {
        self.open = false;
        e
    }

    async fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), ConnError> {
        match timeout(self.per_request, self.stream.read_exact(buf)).await {
            Err(_) => Err(self.fail(ConnError::Timeout)),
            Ok(Err(e)) => Err(self.fail(ConnError::Lost(e.to_string()))),
            Ok(Ok(_)) => Ok(()),
        }
    }

    /// Send a request and read the reply frame that answers it: its header and its payload.
    async fn exchange(&mut self, request: &Request) -> Result<(codec::Header, Vec<u8>), ConnError> {
        let context = self.next_context.to_le_bytes();
        self.next_context += 1;
        self.send(&codec::encode_request(request, context)).await?;
        let mut head = [0u8; HEADER_LEN];
        self.read_exact(&mut head).await?;
        let h = codec::parse_header(&head).map_err(|e| self.fail(ConnError::Bad(e)))?;
        if h.length > self.max_frame {
            return Err(self.fail(ConnError::Bad(format!(
                "the device sent a frame of {} bytes, more than params.max_reply_bytes allows",
                h.length
            ))));
        }
        let mut payload = vec![0u8; h.length];
        self.read_exact(&mut payload).await?;
        if h.context != context {
            return Err(
                self.fail(ConnError::Bad("the reply is not the answer to the request (sender context differs)".into()))
            );
        }
        Ok((h, payload))
    }

    /// One CIP read. The device's refusal is in the reply's status; a failure of the connection is the error.
    pub async fn read(&mut self, request: Request) -> Result<CipReply, ConnError> {
        let (h, payload) = self.exchange(&request).await?;
        if h.command != codec::command::SEND_RR_DATA {
            return Err(self.fail(ConnError::Bad(format!("expected a SendRRData reply, got command {:#x}", h.command))));
        }
        if h.status != 0 {
            // the session is bad: the next request needs a new one
            return Err(self.fail(ConnError::Bad(codec::encap_status_text(h.status))));
        }
        let reply = codec::parse_rr_reply(&payload).map_err(|e| self.fail(ConnError::Bad(e)))?;
        let want = match request {
            Request::GetAttributeSingle { .. } => codec::service::GET_ATTRIBUTE_SINGLE,
            Request::GetAttributesAll { .. } => codec::service::GET_ATTRIBUTES_ALL,
            _ => return Err(self.fail(ConnError::Bad("not a read".into()))),
        };
        if reply.service != want | codec::service::REPLY_BIT {
            return Err(self.fail(ConnError::Bad(format!(
                "the reply's service is {:#04x}, not {:#04x}",
                reply.service,
                want | codec::service::REPLY_BIT
            ))));
        }
        Ok(reply)
    }

    pub fn request_for_single(&self, class: u16, instance: u32, attribute: u16) -> Request {
        Request::GetAttributeSingle { session: self.session, class, instance, attribute }
    }

    pub fn request_for_all(&self, class: u16, instance: u32) -> Request {
        Request::GetAttributesAll { session: self.session, class, instance }
    }

    /// End the session politely; failures do not matter.
    pub async fn close(mut self) {
        if self.open {
            let frame = codec::encode_request(&Request::UnregisterSession { session: self.session }, [0; 8]);
            let _ = self.send(&frame).await;
        }
    }
}
