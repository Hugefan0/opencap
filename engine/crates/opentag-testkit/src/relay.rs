//! A relay that notes where each connection (TCP) and each sender (UDP) comes from, and passes the bytes to a simulator:
//! what a test of the source address and of name resolution needs to see (D-781).

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::task::JoinHandle;

use crate::lock;

pub struct Relay {
    addr: SocketAddr,
    peers: Arc<Mutex<Vec<SocketAddr>>>,
    tasks: [JoinHandle<()>; 2],
}

impl Relay {
    /// TCP and UDP on one loopback port, in front of `upstream`. `None`: connections are held open and nothing is
    /// ever answered.
    pub async fn start(upstream: Option<SocketAddr>) -> std::io::Result<Self> {
        let (tcp, udp) = loop {
            let tcp = TcpListener::bind("127.0.0.1:0").await?;
            // the same number over UDP may be taken: try another
            if let Ok(udp) = UdpSocket::bind(tcp.local_addr()?).await {
                break (tcp, Arc::new(udp));
            }
        };
        let addr = tcp.local_addr()?;
        let peers: Arc<Mutex<Vec<SocketAddr>>> = Arc::default();
        let tasks =
            [tokio::spawn(stream(tcp, upstream, peers.clone())), tokio::spawn(datagrams(udp, upstream, peers.clone()))];
        Ok(Self { addr, peers, tasks })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The source address of every TCP connection and every UDP socket seen so far, in order.
    pub fn peers(&self) -> Vec<SocketAddr> {
        lock(&self.peers).clone()
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.tasks.iter().for_each(JoinHandle::abort);
    }
}

async fn stream(listener: TcpListener, upstream: Option<SocketAddr>, peers: Arc<Mutex<Vec<SocketAddr>>>) {
    let mut held = Vec::new();
    while let Ok((mut client, peer)) = listener.accept().await {
        lock(&peers).push(peer);
        let Some(upstream) = upstream else {
            held.push(client);
            continue;
        };
        tokio::spawn(async move {
            if let Ok(mut server) = TcpStream::connect(upstream).await {
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            }
        });
    }
}

async fn datagrams(socket: Arc<UdpSocket>, upstream: Option<SocketAddr>, peers: Arc<Mutex<Vec<SocketAddr>>>) {
    let mut ways: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
    let mut buffer = vec![0u8; 65_535];
    loop {
        let Ok((n, from)) = socket.recv_from(&mut buffer).await else { continue };
        if let Entry::Vacant(way) = ways.entry(from) {
            lock(&peers).push(from);
            let Ok(out) = UdpSocket::bind("127.0.0.1:0").await else { return };
            if let Some(upstream) = upstream {
                if out.connect(upstream).await.is_err() {
                    return;
                }
            }
            let out = Arc::new(out);
            way.insert(out.clone());
            let back = socket.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 65_535];
                while let Ok(n) = out.recv(&mut buffer).await {
                    let _ = back.send_to(&buffer[..n], from).await;
                }
            });
        }
        if upstream.is_some() {
            let _ = ways[&from].send(&buffer[..n]).await;
        }
    }
}
