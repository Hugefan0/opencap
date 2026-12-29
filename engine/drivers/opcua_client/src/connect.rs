//! The TCP connect under the session (D-781). The stack's own connector cannot bind a source address and does not say
//! which address it reached, so the driver gives it this one: the same `opc.tcp` stream, opened by `opentag_core::net`.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

use opcua::client::transport::{
    RequestRecv, SecureChannelState, StreamConnection, StreamConnector, TcpTransport, TransportConfiguration,
};
use opcua::client::ConnectionSource;
use opcua::core::comms::tcp_codec::TcpCodec;
use opcua::core::comms::url::hostname_port_from_url;
use opcua::types::{DecodingOptions, EndpointDescription, Error, StatusCode};
use tokio::io::{ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio_util::codec::FramedRead;

use opentag_core::net;
use opentag_core::sync::lock;

/// The port of an `opc.tcp` URL that names none.
const DEFAULT_PORT: u16 = 4840;

/// Where the last connection went.
pub type Reached = Arc<Mutex<Option<SocketAddr>>>;

type Stream = StreamConnection<ReadHalf<TcpStream>, WriteHalf<TcpStream>>;

/// The transport to one endpoint URL.
pub struct Connector {
    url: String,
    bind: Option<IpAddr>,
    reached: Reached,
}

impl opcua::client::transport::Connector for Connector {
    type Transport = TcpTransport;

    async fn connect(
        &self,
        channel: Arc<SecureChannelState>,
        outgoing: RequestRecv,
        config: TransportConfiguration,
    ) -> Result<TcpTransport, Error> {
        let (bind, reached) = (self.bind, self.reached.clone());
        let dial = move |url, options| open(url, options, bind, reached.clone());
        StreamConnector::new(dial, self.url.clone()).connect(channel, outgoing, config).await
    }

    fn default_endpoint(&self) -> EndpointDescription {
        EndpointDescription::from(self.url.as_str())
    }
}

/// What the session builder asks for the transport to an endpoint.
pub struct Source {
    pub bind: Option<IpAddr>,
    pub reached: Reached,
}

impl Source {
    pub fn connector(&self, url: &str) -> Connector {
        Connector { url: url.to_string(), bind: self.bind, reached: self.reached.clone() }
    }
}

impl ConnectionSource for Source {
    type Builder = Connector;

    fn get_connector(&self, endpoint: &EndpointDescription) -> Result<Connector, Error> {
        Ok(self.connector(endpoint.endpoint_url.as_ref()))
    }
}

async fn open(url: String, options: DecodingOptions, bind: Option<IpAddr>, reached: Reached) -> Result<Stream, Error> {
    let (host, port) = hostname_port_from_url(&url, DEFAULT_PORT)
        .map_err(|e| Error::new(e, "failed to resolve the URL to a host and a port"))?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let (socket, peer) = net::connect_tcp(host, port, bind).await.map_err(|e| {
        Error::new(StatusCode::BadCommunicationError, format!("could not connect to {host}:{port}: {e}"))
    })?;
    *lock(&reached) = Some(peer);
    let (reader, writer) = tokio::io::split(socket);
    Ok(StreamConnection::new(FramedRead::new(reader, TcpCodec::new(options)), writer, url))
}
