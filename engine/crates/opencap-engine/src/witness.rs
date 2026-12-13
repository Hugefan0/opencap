//! The witness of a pair (RFC 0003 §5, phase R2): the third party that turns "I cannot hear my peer" into "my peer is
//! dead" or "the network is split". It holds one **lease** (`holder`, `epoch`, an expiry on its own clock) and answers
//! four calls: `claim`, `renew`, `read` and `release`. Because one arbiter decides, a claim is atomic and the epoch only
//! grows.
//!
//! - [`LeaseTable`]: the lease and its rules, pure and clock-injected (every rule is a test that does not sleep);
//! - [`serve`]: `opencap-engine witness`, a small UDP service around a table (HMAC-signed requests and answers, the
//!   epoch kept in a file so a restart of the witness never gives one out twice);
//! - [`HostWitness`]: the client a node of the pair uses to reach it.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::net::UdpSocket;
use tracing::{info, warn};

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Call {
    /// Take the lease if it is free, expired or already mine.
    Claim,
    /// Keep the lease I hold.
    Renew,
    /// Who holds it?
    Read,
    /// Give it up now (a planned switchover, after the node stopped polling).
    Release,
}

/// One request to the witness.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub v: u8,
    pub pair: String,
    pub call: Call,
    pub node: String,
    /// The epoch the caller holds (`renew`, `release`).
    pub epoch: u64,
    /// How long the lease lasts after this call, in milliseconds (`claim`, `renew`).
    pub ttl_ms: u64,
    /// Echoed in the answer: an answer that is replayed or meant for another request is refused.
    pub nonce: u64,
}

/// What the witness answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reply {
    /// The lease is the caller's, at this epoch, for `ttl_left_ms` more.
    Granted { epoch: u64, ttl_left_ms: u64 },
    /// The lease is somebody else's (or nobody's: `holder` is `None`), at this epoch, for `remaining_ms` more.
    Held { holder: Option<String>, epoch: u64, remaining_ms: u64 },
    /// The witness did not answer (the client's own result, never sent on the wire).
    Unreachable { why: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Answer {
    nonce: u64,
    reply: Reply,
}

// ------------------------------------------------------------------------------------------------------- lease

/// The lease: who, at which epoch, until when. The epoch is the number of changes of holder, ever.
#[derive(Debug, Clone, Default)]
pub struct LeaseTable {
    holder: Option<String>,
    epoch: u64,
    expires: Option<Instant>,
}

impl LeaseTable {
    pub fn with_epoch(epoch: u64) -> LeaseTable {
        LeaseTable { holder: None, epoch, expires: None }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    fn live(&self, now: Instant) -> bool {
        self.holder.is_some() && self.expires.is_some_and(|e| now < e)
    }

    fn held(&self, now: Instant) -> Reply {
        let remaining = self.expires.filter(|_| self.live(now)).map_or(0, |e| e.duration_since(now).as_millis() as u64);
        Reply::Held {
            holder: if self.live(now) { self.holder.clone() } else { None },
            epoch: self.epoch,
            remaining_ms: remaining,
        }
    }

    /// Apply a request. Returns the answer and whether the epoch changed (the caller saves it).
    pub fn apply(&mut self, now: Instant, r: &Request) -> (Reply, bool) {
        let ttl = Duration::from_millis(r.ttl_ms.clamp(100, 600_000));
        let mine = self.holder.as_deref() == Some(r.node.as_str());
        match r.call {
            Call::Read => (self.held(now), false),
            Call::Claim => {
                if self.live(now) && !mine {
                    return (self.held(now), false);
                }
                // free, expired, or mine: a new holder is a new epoch, the same holder keeps its own
                let changed = !(mine && self.live(now));
                if changed {
                    self.epoch += 1;
                    self.holder = Some(r.node.clone());
                }
                self.expires = Some(now + ttl);
                (Reply::Granted { epoch: self.epoch, ttl_left_ms: ttl.as_millis() as u64 }, changed)
            }
            Call::Renew => {
                // the holder renews at its epoch, also after the lease ran out as long as nobody else took it. A witness
                // that restarted has no holder but still has the latest epoch (it is saved): the one node that was
                // granted that epoch is the holder, and takes the lease up again
                let restored = self.holder.is_none() && self.epoch > 0 && r.epoch == self.epoch;
                if (mine || restored) && r.epoch == self.epoch {
                    self.holder = Some(r.node.clone());
                    self.expires = Some(now + ttl);
                    (Reply::Granted { epoch: self.epoch, ttl_left_ms: ttl.as_millis() as u64 }, false)
                } else {
                    (self.held(now), false)
                }
            }
            Call::Release => {
                if mine && r.epoch == self.epoch {
                    self.expires = Some(now);
                    (Reply::Granted { epoch: self.epoch, ttl_left_ms: 0 }, false)
                } else {
                    (self.held(now), false)
                }
            }
        }
    }
}

// ----------------------------------------------------------------------------------------------------- the wire

pub(crate) fn sign(body: &[u8], secret: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(secret).expect("hmac takes a key of any length");
    mac.update(body);
    let tag = mac.finalize().into_bytes();
    let mut out = body.to_vec();
    out.push(b'\n');
    out.extend(tag.iter().flat_map(|b| format!("{b:02x}").into_bytes()));
    out
}

pub(crate) fn verify<'a>(datagram: &'a [u8], secret: &[u8]) -> Option<&'a [u8]> {
    let cut = datagram.iter().rposition(|b| *b == b'\n')?;
    let (body, hex) = (&datagram[..cut], &datagram[cut + 1..]);
    let tag: Vec<u8> = hex
        .chunks(2)
        .map(|c| std::str::from_utf8(c).ok().and_then(|s| u8::from_str_radix(s, 16).ok()))
        .collect::<Option<_>>()?;
    let mut mac = HmacSha256::new_from_slice(secret).expect("hmac takes a key of any length");
    mac.update(body);
    mac.verify_slice(&tag).ok()?;
    Some(body)
}

fn epoch_path(dir: &Path, pair: &str) -> PathBuf {
    dir.join(format!("witness-{pair}.json"))
}

fn read_epoch(path: &Path) -> u64 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["epoch"].as_u64())
        .unwrap_or(0)
}

fn write_epoch(path: &Path, epoch: u64) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
    std::fs::write(&tmp, format!("{{\"epoch\":{epoch}}}"))?;
    std::fs::rename(&tmp, path)
}

/// `opencap-engine witness`: serve the lease of one pair until the process stops.
pub async fn serve(listen: &str, pair: &str, secret_env: &str, state_dir: &Path) -> Result<(), String> {
    let secret = std::env::var(secret_env)
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("witness: the environment variable {secret_env} is not set (the pair's secret)"))?
        .into_bytes();
    let socket = UdpSocket::bind(listen).await.map_err(|e| format!("witness: cannot listen on {listen}: {e}"))?;
    let path = epoch_path(state_dir, pair);
    let mut table = LeaseTable::with_epoch(read_epoch(&path));
    info!(listen, pair, epoch = table.epoch(), "witness.started");
    let mut buf = vec![0u8; 2048];
    loop {
        let (n, from) = socket.recv_from(&mut buf).await.map_err(|e| format!("witness: {e}"))?;
        let Some(body) = verify(&buf[..n], &secret) else {
            warn!(from = %from, "witness.bad_mac");
            continue;
        };
        let Ok(req) = serde_json::from_slice::<Request>(body) else { continue };
        if req.pair != pair || req.v != 1 {
            warn!(from = %from, pair = %req.pair, "witness.other_pair");
            continue;
        }
        let (reply, changed) = table.apply(Instant::now(), &req);
        if changed {
            // the epoch is saved before it is given out: a restart of the witness never repeats one
            if let Err(e) = write_epoch(&path, table.epoch()) {
                warn!(error = %e, "witness.epoch_not_saved");
                continue;
            }
            info!(holder = %req.node, epoch = table.epoch(), "witness.lease_changed");
        }
        let out = sign(&serde_json::to_vec(&Answer { nonce: req.nonce, reply }).unwrap_or_default(), &secret);
        let _ = socket.send_to(&out, from).await;
    }
}

// --------------------------------------------------------------------------------------------------- the client

/// How a node asks the witness.
#[async_trait]
pub trait Witness: Send + Sync {
    async fn call(&self, call: Call, epoch: u64, ttl: Duration) -> Reply;
}

/// The witness on a host of its own (`opencap-engine witness`).
pub struct HostWitness {
    socket: UdpSocket,
    addr: SocketAddr,
    pair: String,
    node: String,
    secret: Vec<u8>,
    timeout: Duration,
}

impl HostWitness {
    pub async fn new(
        spec: &str,
        pair: &str,
        node: &str,
        secret: Vec<u8>,
        timeout: Duration,
    ) -> Result<HostWitness, String> {
        let addr = tokio::net::lookup_host(spec)
            .await
            .map_err(|e| format!("redundancy: cannot resolve the witness {spec}: {e}"))?
            .next()
            .ok_or_else(|| format!("redundancy: the witness {spec} has no address"))?;
        let socket = UdpSocket::bind(if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" })
            .await
            .map_err(|e| format!("redundancy: {e}"))?;
        Ok(HostWitness { socket, addr, pair: pair.into(), node: node.into(), secret, timeout })
    }
}

#[async_trait]
impl Witness for HostWitness {
    async fn call(&self, call: Call, epoch: u64, ttl: Duration) -> Reply {
        let nonce: u64 = rand::random();
        let req = Request {
            v: 1,
            pair: self.pair.clone(),
            call,
            node: self.node.clone(),
            epoch,
            ttl_ms: ttl.as_millis() as u64,
            nonce,
        };
        let unreachable = |why: String| Reply::Unreachable { why };
        let datagram = sign(&serde_json::to_vec(&req).unwrap_or_default(), &self.secret);
        if let Err(e) = self.socket.send_to(&datagram, self.addr).await {
            return unreachable(format!("send: {e}"));
        }
        let mut buf = vec![0u8; 2048];
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            match tokio::time::timeout_at(deadline, self.socket.recv_from(&mut buf)).await {
                Err(_) => return unreachable("the witness did not answer".into()),
                Ok(Err(e)) => return unreachable(format!("receive: {e}")),
                Ok(Ok((n, from))) => {
                    if from != self.addr {
                        continue;
                    }
                    let Some(body) = verify(&buf[..n], &self.secret) else { continue };
                    let Ok(answer) = serde_json::from_slice::<Answer>(body) else { continue };
                    // an answer to an earlier request (a late one) is not this request's
                    if answer.nonce == nonce {
                        return answer.reply;
                    }
                }
            }
        }
    }
}

// ------------------------------------------------------------------------------------------------ the broker

/// The lease as it travels on the broker: one retained message per pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct LeaseMsg {
    holder: String,
    epoch: u64,
    /// Counts the holder's renewals; a message that changes nothing but this is a renewal.
    seq: u64,
    /// The holder gave the lease up (a planned switchover).
    released: bool,
    ttl_ms: u64,
    /// Identifies one publication, so a node knows which message it sees echoed.
    nonce: u64,
}

#[derive(Default)]
struct BrokerState {
    connected: bool,
    /// The last lease message, and when this node saw it (its own clock: a message that was retained for hours is
    /// treated as fresh when it arrives, so a node never takes a lease it cannot be sure ran out).
    latest: Option<(LeaseMsg, Instant)>,
    /// The highest epoch ever seen on the topic.
    epoch_seen: u64,
}

/// The witness is the MQTT broker (RFC 0003 §5, the default): the lease is a retained message on
/// `<prefix>/_pair/<pair>/lease`. A broker has no compare-and-set, so a claim is *publish, wait for it to come back, wait a
/// moment for a rival's claim, read what is last*: best effort, no stronger than the broker. Two nodes that claim in the
/// same instant both read the later message, and the one that does not find itself in it is refused. A host witness is
/// the strong choice.
pub struct MqttWitness {
    client: rumqttc::AsyncClient,
    topic: String,
    node: String,
    state: Arc<Mutex<BrokerState>>,
    changed: Arc<tokio::sync::Notify>,
    /// How long a publication may take to come back, and how long a claim waits for a rival.
    wait: Duration,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MqttWitness {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MqttWitness {
    pub fn new(
        cfg: &opencap_core::config::MqttCfg,
        pair: &str,
        node: &str,
        wait: Duration,
    ) -> Result<MqttWitness, String> {
        let topic = format!("{}/_pair/{pair}/lease", cfg.topic_prefix);
        let client_id = format!("{}-pair", opencap_core::config::slug(node));
        let mut opts = opencap_north::mqtt::client_options(cfg, &client_id)?;
        opts.set_keep_alive(Duration::from_secs(5));
        let (client, mut eventloop) = rumqttc::AsyncClient::new(opts, 16);
        let state = Arc::new(Mutex::new(BrokerState::default()));
        let changed = Arc::new(tokio::sync::Notify::new());
        let (st, ch, cl, tp) = (state.clone(), changed.clone(), client.clone(), topic.clone());
        let task = tokio::spawn(async move {
            loop {
                match eventloop.poll().await {
                    Ok(rumqttc::Event::Incoming(rumqttc::Packet::ConnAck(_))) => {
                        let _ = cl.subscribe(&tp, rumqttc::QoS::AtLeastOnce).await;
                        st.lock().unwrap_or_else(|e| e.into_inner()).connected = true;
                        ch.notify_waiters();
                    }
                    Ok(rumqttc::Event::Incoming(rumqttc::Packet::Publish(p))) if p.topic == tp => {
                        let Ok(m) = serde_json::from_slice::<LeaseMsg>(&p.payload) else { continue };
                        let mut s = st.lock().unwrap_or_else(|e| e.into_inner());
                        s.epoch_seen = s.epoch_seen.max(m.epoch);
                        s.latest = Some((m, Instant::now()));
                        drop(s);
                        ch.notify_waiters();
                    }
                    Ok(_) => {}
                    Err(_) => {
                        st.lock().unwrap_or_else(|e| e.into_inner()).connected = false;
                        ch.notify_waiters();
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                }
            }
        });
        Ok(MqttWitness { client, topic, node: node.to_string(), state, changed, wait, task })
    }

    /// Who holds the lease by now, at which epoch, for how long more.
    fn snapshot(&self, now: Instant) -> (Option<LeaseMsg>, u64, u64) {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match &s.latest {
            Some((m, seen)) => {
                let until = *seen + Duration::from_millis(m.ttl_ms);
                let live = !m.released && now < until;
                let remaining = if live { until.duration_since(now).as_millis() as u64 } else { 0 };
                (live.then(|| m.clone()), s.epoch_seen, remaining)
            }
            None => (None, s.epoch_seen, 0),
        }
    }

    fn connected(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).connected
    }

    async fn publish(&self, msg: &LeaseMsg) -> Result<(), String> {
        let body = serde_json::to_vec(msg).map_err(|e| e.to_string())?;
        self.client
            .publish(&self.topic, rumqttc::QoS::AtLeastOnce, true, body)
            .await
            .map_err(|e| format!("publish: {e}"))
    }

    /// Wait until the message with `nonce` is the latest one we see (our own publication came back), or `wait` is over.
    async fn echoed(&self, nonce: u64) -> bool {
        let seen = || {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).latest.as_ref().is_some_and(|(m, _)| m.nonce == nonce)
        };
        let deadline = tokio::time::Instant::now() + self.wait;
        loop {
            let notified = self.changed.notified();
            if seen() {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return seen();
            }
        }
    }
}

#[async_trait]
impl Witness for MqttWitness {
    async fn call(&self, call: Call, epoch: u64, ttl: Duration) -> Reply {
        let unreachable = |why: &str| Reply::Unreachable { why: why.to_string() };
        if !self.connected() {
            return unreachable("not connected to the broker");
        }
        let now = Instant::now();
        let (live, epoch_seen, remaining) = self.snapshot(now);
        let held = |m: &Option<LeaseMsg>, remaining_ms: u64, epoch_seen: u64| Reply::Held {
            holder: m.as_ref().map(|m| m.holder.clone()),
            epoch: m.as_ref().map_or(epoch_seen, |m| m.epoch),
            remaining_ms,
        };
        let mine = live.as_ref().is_some_and(|m| m.holder == self.node);
        let nonce: u64 = rand::random();
        let ttl_ms = ttl.as_millis() as u64;
        match call {
            Call::Read => held(&live, remaining, epoch_seen),
            Call::Claim => {
                if live.is_some() && !mine {
                    return held(&live, remaining, epoch_seen);
                }
                // a new holder is a new epoch; the holder claiming again keeps its own
                let new_epoch = if mine { live.as_ref().map_or(1, |m| m.epoch) } else { epoch_seen + 1 };
                let msg =
                    LeaseMsg { holder: self.node.clone(), epoch: new_epoch, seq: 1, released: false, ttl_ms, nonce };
                if let Err(e) = self.publish(&msg).await {
                    return unreachable(&e);
                }
                if !self.echoed(nonce).await {
                    return unreachable("the broker did not return the claim");
                }
                // a rival that claimed in the same instant lands now; whoever is last is the holder
                tokio::time::sleep(self.wait / 3).await;
                let (after, epoch_seen, remaining) = self.snapshot(Instant::now());
                match after {
                    Some(m) if m.holder == self.node && m.nonce == nonce => {
                        Reply::Granted { epoch: m.epoch, ttl_left_ms: ttl_ms }
                    }
                    other => held(&other, remaining, epoch_seen),
                }
            }
            Call::Renew => {
                // the holder renews its epoch; a broker that lost the message (a restart) has nobody who could have taken
                // it, so the node that holds the latest epoch carries on
                let current = match &live {
                    Some(m) => m.holder == self.node && m.epoch == epoch,
                    None => epoch >= epoch_seen && epoch > 0,
                };
                if !current {
                    return held(&live, remaining, epoch_seen);
                }
                let seq = live.as_ref().map_or(1, |m| m.seq + 1);
                let msg = LeaseMsg { holder: self.node.clone(), epoch, seq, released: false, ttl_ms, nonce };
                if let Err(e) = self.publish(&msg).await {
                    return unreachable(&e);
                }
                if !self.echoed(nonce).await {
                    return unreachable("the broker did not return the renewal");
                }
                let (after, epoch_seen, remaining) = self.snapshot(Instant::now());
                match after {
                    Some(m) if m.holder == self.node && m.nonce == nonce => {
                        Reply::Granted { epoch, ttl_left_ms: ttl_ms }
                    }
                    other => held(&other, remaining, epoch_seen),
                }
            }
            Call::Release => {
                if !(mine && live.as_ref().is_some_and(|m| m.epoch == epoch)) {
                    return held(&live, remaining, epoch_seen);
                }
                let msg = LeaseMsg { holder: self.node.clone(), epoch, seq: 0, released: true, ttl_ms, nonce };
                if let Err(e) = self.publish(&msg).await {
                    return unreachable(&e);
                }
                let _ = self.echoed(nonce).await;
                Reply::Granted { epoch, ttl_left_ms: 0 }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(call: Call, node: &str, epoch: u64) -> Request {
        Request { v: 1, pair: "p".into(), call, node: node.into(), epoch, ttl_ms: 1000, nonce: 1 }
    }

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn a_free_lease_is_claimed_once_and_the_epoch_counts_changes_of_holder() {
        let t0 = Instant::now();
        let mut l = LeaseTable::default();
        assert_eq!(l.apply(t0, &req(Call::Read, "a", 0)).0, Reply::Held { holder: None, epoch: 0, remaining_ms: 0 });
        assert_eq!(l.apply(t0, &req(Call::Claim, "a", 0)), (Reply::Granted { epoch: 1, ttl_left_ms: 1000 }, true));
        // the other node is refused while the lease lives, and sees who holds it and for how long
        let (r, changed) = l.apply(at(t0, 400), &req(Call::Claim, "b", 0));
        assert_eq!((r, changed), (Reply::Held { holder: Some("a".into()), epoch: 1, remaining_ms: 600 }, false));
        // the holder claiming again keeps its epoch (a restart inside the lease)
        assert_eq!(
            l.apply(at(t0, 500), &req(Call::Claim, "a", 0)),
            (Reply::Granted { epoch: 1, ttl_left_ms: 1000 }, false)
        );
        // after the expiry the other node takes it, at the next epoch
        assert_eq!(
            l.apply(at(t0, 1600), &req(Call::Claim, "b", 0)),
            (Reply::Granted { epoch: 2, ttl_left_ms: 1000 }, true)
        );
    }

    #[test]
    fn renewing_is_for_the_holder_at_its_epoch_and_a_lost_lease_is_told() {
        let t0 = Instant::now();
        let mut l = LeaseTable::default();
        l.apply(t0, &req(Call::Claim, "a", 0));
        assert!(matches!(l.apply(at(t0, 500), &req(Call::Renew, "a", 1)).0, Reply::Granted { epoch: 1, .. }));
        // a renewal that is late but unchallenged still works: nobody took the lease
        assert!(matches!(l.apply(at(t0, 5000), &req(Call::Renew, "a", 1)).0, Reply::Granted { epoch: 1, .. }));
        // the wrong epoch is refused
        assert!(matches!(l.apply(at(t0, 5100), &req(Call::Renew, "a", 0)).0, Reply::Held { .. }));
        // b takes it after a's lease ran out; a's next renewal is refused and names b
        l.apply(at(t0, 7000), &req(Call::Claim, "b", 0));
        let (r, _) = l.apply(at(t0, 7100), &req(Call::Renew, "a", 1));
        assert_eq!(r, Reply::Held { holder: Some("b".into()), epoch: 2, remaining_ms: 900 });
    }

    #[test]
    fn a_witness_that_restarted_lets_the_holder_of_the_latest_epoch_keep_its_lease() {
        let t0 = Instant::now();
        // the witness restarted: it knows the epoch (saved) and not the holder
        let mut l = LeaseTable::with_epoch(7);
        // the node that was granted epoch 7 renews and keeps it
        assert!(matches!(l.apply(t0, &req(Call::Renew, "a", 7)).0, Reply::Granted { epoch: 7, .. }));
        // and the other node is refused: it cannot claim while a's lease runs
        assert!(matches!(l.apply(at(t0, 100), &req(Call::Claim, "b", 0)).0, Reply::Held { .. }));
        // a node with an older epoch is not the holder
        let mut l = LeaseTable::with_epoch(7);
        assert!(matches!(l.apply(t0, &req(Call::Renew, "b", 6)).0, Reply::Held { holder: None, epoch: 7, .. }));
    }

    #[test]
    fn a_release_frees_the_lease_at_once_for_the_other_node_only_when_the_holder_asks() {
        let t0 = Instant::now();
        let mut l = LeaseTable::default();
        l.apply(t0, &req(Call::Claim, "a", 0));
        // b cannot release a's lease, nor a at the wrong epoch
        assert!(matches!(l.apply(at(t0, 100), &req(Call::Release, "b", 1)).0, Reply::Held { .. }));
        assert!(matches!(l.apply(at(t0, 100), &req(Call::Release, "a", 9)).0, Reply::Held { .. }));
        assert!(matches!(l.apply(at(t0, 100), &req(Call::Release, "a", 1)).0, Reply::Granted { .. }));
        assert_eq!(
            l.apply(at(t0, 101), &req(Call::Read, "b", 0)).0,
            Reply::Held { holder: None, epoch: 1, remaining_ms: 0 }
        );
        assert_eq!(
            l.apply(at(t0, 102), &req(Call::Claim, "b", 0)),
            (Reply::Granted { epoch: 2, ttl_left_ms: 1000 }, true)
        );
    }

    #[test]
    fn the_epoch_never_goes_back_after_the_witness_restarts() {
        let t0 = Instant::now();
        let mut l = LeaseTable::with_epoch(41);
        assert_eq!(l.apply(t0, &req(Call::Claim, "a", 0)).0, Reply::Granted { epoch: 42, ttl_left_ms: 1000 });
    }

    #[test]
    fn requests_and_answers_are_signed_and_a_forgery_is_dropped() {
        let body = serde_json::to_vec(&req(Call::Claim, "a", 0)).unwrap();
        let dg = sign(&body, b"secret");
        assert_eq!(verify(&dg, b"secret"), Some(&body[..]));
        assert_eq!(verify(&dg, b"other"), None);
        let mut forged = dg.clone();
        forged[10] ^= 1;
        assert_eq!(verify(&forged, b"secret"), None);
        assert_eq!(verify(b"", b"secret"), None);
        assert_eq!(verify(b"{}\nzz", b"secret"), None);
    }
}
