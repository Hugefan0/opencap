//! The connection a standby copies over, plain or with TLS (`redundancy.tls`, D-807). With TLS both nodes show a certificate, each
//! wants the one of the other node ([`opentag_tls::Peer`]), and there is no way back to a plain connection. What is said over it
//! is signed with the pair's secret all the same ([`super::wire`]).

use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opentag_core::config::redundancy::RedundancyCfg;
use opentag_core::sync::lock;
use opentag_core::time::{Digits, Timestamp};
use opentag_tls::{read_files, Files, Peer, ServerName};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::warn;

use super::{wire, Status};

/// The first byte of a TLS connection, a handshake record, and that of a refusal. A plain message begins with its length, which
/// is far below both.
const HANDSHAKE: u8 = 0x16;
const ALERT: u8 = 0x15;
/// The time a handshake may take, with reading the files.
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(10);
/// The time the other node has to read why it was refused.
const LAST_WORDS: Duration = Duration::from_secs(1);

/// A connection to the other node.
pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<S: AsyncRead + AsyncWrite + Send + Unpin> Stream for S {}

/// TLS on the connection to the other node.
#[derive(Clone)]
pub struct Tls {
    /// `Err`: no certificate can be for this name.
    side: Result<Peer, String>,
    /// The other node as the settings name it, to tell its connections from those of anybody else.
    peer: String,
    status: Arc<Mutex<Status>>,
    /// When the last connection was good.
    last_good: Arc<Mutex<Option<Instant>>>,
    limit: Duration,
}

/// The files and the name in the settings; `None` without TLS.
pub fn side(cfg: &RedundancyCfg) -> Option<Result<Peer, String>> {
    let tls = &cfg.tls;
    let path = |text: &Option<String>| text.as_deref().unwrap_or_default().trim().to_string();
    tls.enabled.then(|| {
        let name = cfg.peer_name();
        let name = ServerName::try_from(name.to_string())
            .map_err(|_| format!("tls.peer_name: {name} is not a host name or an address"))?;
        let (ca_file, certificate, private_key) = (path(&tls.ca_file), path(&tls.certificate), path(&tls.private_key));
        Ok(Peer { files: Files { ca_file, certificate, private_key }, name })
    })
}

/// What is wrong with the files of this side. They are read as for a connection.
pub fn check(side: &Peer) -> Result<(), String> {
    side.acceptor()?;
    side.connector().map(drop)
}

impl Tls {
    pub fn new(cfg: &RedundancyCfg, status: Arc<Mutex<Status>>) -> Option<Tls> {
        let (peer, last_good) = (cfg.peer.clone(), Arc::default());
        Some(Tls { side: side(cfg)?, peer, status, last_good, limit: HANDSHAKE_LIMIT })
    }

    /// Say at the start what is wrong with the files. The pair runs all the same: only the copy needs them, and they are read
    /// again for each connection.
    pub async fn look_at_the_files(self) {
        let look = async { read_files(self.side.as_ref().map_err(Clone::clone)?, check).await };
        let why = match tokio::time::timeout(self.limit, look).await {
            Ok(Ok(())) => return,
            Ok(Err(why)) => why,
            Err(_) => "the files could not be read in time".to_string(),
        };
        warn!(error = %why, "pair.tls_files_unusable");
        lock(&self.status).tls_error = Some(why);
    }

    /// What the last connection to the other node came to, for the status. One that failed says nothing about a good one that was
    /// `begun` later: a handshake that stands still fails long after.
    fn note(&self, begun: Instant, end: Result<(), &str>) {
        let mut last_good = lock(&self.last_good);
        let mut status = lock(&self.status);
        match end {
            Ok(()) => {
                *last_good = Some(Instant::now());
                status.tls_ok_at = Some(Timestamp::now().rfc3339(Digits::Secs));
                status.tls_error = None;
            }
            Err(_) if last_good.is_some_and(|good| good > begun) => {}
            Err(why) => status.tls_error = Some(why.to_string()),
        }
    }

    /// A connection that a standby has made to this node. Only the other node of the pair gets further than this.
    pub async fn accept(&self, stream: TcpStream) -> Result<impl Stream, String> {
        let begun = Instant::now();
        let from = stream.peer_addr().map(|a| a.ip().to_canonical());
        match self.in_time(self.shake_hands_with(stream)).await {
            Ok(stream) => {
                self.note(begun, Ok(()));
                Ok(stream)
            }
            Err(why) => {
                // anybody can knock, and that is no news of the pair
                let peer = wire::resolve("", &self.peer).await.map(|a| a.ip().to_canonical());
                if matches!((from, peer), (Ok(from), Ok(peer)) if from == peer) {
                    self.note(begun, Err(&why));
                }
                Err(why)
            }
        }
    }

    async fn shake_hands_with(&self, stream: TcpStream) -> Result<impl Stream, String> {
        let mut first = [0];
        // before the files are read: whoever says nothing costs nothing
        if stream.peek(&mut first).await.map_err(|e| e.to_string())? == 0 {
            return Err("the connection was closed before the TLS handshake".into());
        }
        let acceptor = read_files(self.side.as_ref().map_err(Clone::clone)?, Peer::acceptor).await?;
        match acceptor.accept(stream).into_fallible().await {
            Ok(stream) => Ok(stream),
            Err((e, mut stream)) => {
                // The reason is on its way to the other node. A socket that is closed with something unread takes it back.
                let _ = stream.shutdown().await;
                let rest = async { tokio::io::copy(&mut (&mut stream).take(64 * 1024), &mut tokio::io::sink()).await };
                let _ = tokio::time::timeout(LAST_WORDS.min(self.limit / 2), rest).await;
                Err(match first[0] {
                    HANDSHAKE => e.to_string(),
                    _ => "a connection without TLS: is redundancy.tls off on the other node?".into(),
                })
            }
        }
    }

    /// The connection of a standby to the active node.
    pub async fn connect(&self, begun: Instant, stream: TcpStream) -> Result<impl Stream, String> {
        let shake_hands = async {
            let side = self.side.as_ref().map_err(Clone::clone)?;
            let connector = read_files(side, Peer::connector).await?;
            connector.connect(side.name.clone(), stream).await.map_err(|e| match e.kind() {
                io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset => {
                    format!("the other node ended the handshake ({e}): is redundancy.tls off there?")
                }
                _ => in_words(&e),
            })
        };
        let done = self.in_time(shake_hands).await;
        if let Err(why) = &done {
            self.note(begun, Err(why));
        }
        done
    }

    /// How a connection of [`Tls::connect`] ended after the handshake. With TLS 1.3 the other node looks at the certificate of
    /// this one only then.
    pub fn ended<T>(&self, begun: Instant, answer: &Result<T, Broken>) {
        match answer {
            Ok(_) => self.note(begun, Ok(())),
            Err(Broken { why, of_tls: true }) => self.note(begun, Err(why)),
            Err(_) => {}
        }
    }

    async fn in_time<T>(&self, handshake: impl Future<Output = Result<T, String>>) -> Result<T, String> {
        let late = || Err(format!("no TLS handshake within {} s", self.limit.as_secs_f32()));
        tokio::time::timeout(self.limit, handshake).await.unwrap_or_else(|_| late()).map_err(|e| format!("TLS: {e}"))
    }
}

/// Why nothing more comes over a connection.
pub struct Broken {
    pub why: String,
    /// The TLS of the two nodes does not fit, and not only this connection.
    pub of_tls: bool,
}

impl From<io::Error> for Broken {
    fn from(e: io::Error) -> Self {
        let of_tls = e.get_ref().is_some_and(|inner| inner.is::<rustls::Error>());
        Broken { why: if of_tls { format!("TLS: {}", in_words(&e)) } else { e.to_string() }, of_tls }
    }
}

/// An alert is what the other node says of this one, which has the reason in its own log.
fn in_words(e: &io::Error) -> String {
    match e.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>()) {
        Some(rustls::Error::AlertReceived(alert)) => {
            format!("the other node refused the certificate or the connection of this one ({alert:?}); its log has the reason")
        }
        _ => e.to_string(),
    }
}

pub async fn read_frame(s: &mut impl Stream, max: usize) -> Result<Vec<u8>, Broken> {
    let plain = |why: String| Broken { why, of_tls: false };
    let mut len = [0u8; 4];
    s.read_exact(&mut len).await?;
    if [HANDSHAKE, ALERT].contains(&len[0]) && len[1] == 3 {
        return Err(plain("the other node speaks TLS and this one does not (redundancy.tls)".into()));
    }
    let n = u32::from_be_bytes(len) as usize;
    if n > max {
        return Err(plain(format!("a frame of {n} bytes, more than {max}")));
    }
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf).await?;
    Ok(buf)
}

pub async fn write_frame(s: &mut impl Stream, body: &[u8]) -> Result<(), Broken> {
    s.write_all(&(body.len() as u32).to_be_bytes()).await?;
    s.write_all(body).await?;
    Ok(s.flush().await?)
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::path::PathBuf;

    use opentag_testkit::pki::{Authority, Signed};
    use opentag_testkit::wait::eventually;
    use tokio::net::TcpListener;
    use tokio::sync::watch;
    use tokio::task::JoinHandle;

    use super::super::copy::{serve, AlarmHooks, Bundle, Source, SyncHooks};
    use super::super::machine::Role;
    use super::super::RoleInfo;
    use super::*;

    const PROJECT: &str = r#"{"version":2,"revision":1,"name":"a project that is nobody's business","channels":[]}"#;

    fn member(node: &str) -> wire::Member {
        wire::Member { pair: "p".into(), node: node.into(), secret: b"secret".to_vec() }
    }

    /// The TLS of a node at 127.0.0.1 that shows `own` and wants to see `peer_name`.
    fn tls(ca: &Authority, own: &Signed, peer_name: &str) -> Tls {
        let files = Files {
            ca_file: ca.ca_file.clone(),
            certificate: own.certificate.clone(),
            private_key: own.private_key.clone(),
        };
        let name = ServerName::try_from(peer_name.to_string()).unwrap();
        let peer = "127.0.0.1:4850".to_string();
        let (status, last_good) = (Arc::default(), Arc::default());
        Tls { side: Ok(Peer { files, name }), peer, status, last_good, limit: HANDSHAKE_LIMIT }
    }

    /// An active node that serves its project.
    struct Active {
        addr: SocketAddr,
        dir: PathBuf,
        task: JoinHandle<()>,
        _role: watch::Sender<RoleInfo>,
    }

    impl Active {
        async fn new(tag: &str, tls: Option<Tls>) -> Active {
            let dir = std::env::temp_dir().join(format!("opentag-pair-link-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("project.json"), PROJECT).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (role, now) = watch::channel(RoleInfo { role: Role::Active, epoch: 1 });
            let snapshot = || vec![serde_json::json!({"key": "a:hi", "state": "acknowledged"})];
            let hooks = SyncHooks {
                dir: dir.clone(),
                apply: Arc::new(|_| Box::pin(async { Err("only the standby copies".to_string()) })),
                alarms: Some(AlarmHooks { snapshot: Arc::new(snapshot), apply: Arc::new(|_| Ok(())) }),
            };
            let task = tokio::spawn(serve(listener, member("a"), tls, hooks, now));
            Active { addr, dir, task, _role: role }
        }

        fn seen_by(&self, tls: Option<Tls>) -> Source {
            Source { addr: self.addr, me: member("b"), tls }
        }
    }

    impl Drop for Active {
        fn drop(&mut self) {
            self.task.abort();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn error_of(tls: &Tls) -> String {
        lock(&tls.status).tls_error.clone().unwrap_or_default()
    }

    /// The active node knows how a handshake ended only after the standby does.
    async fn comes_to_say(tls: &Tls, what: &str) {
        eventually(what, 20, || error_of(tls).contains(what)).await;
    }

    /// The certificates of the two nodes; the names in them are not the address at which they reach each other.
    fn two_nodes(ca: &Authority) -> (Signed, Signed) {
        (ca.sign_for("node-a", &["node-a"]), ca.sign_for("node-b", &["node-b"]))
    }

    #[tokio::test]
    async fn the_project_and_the_alarms_are_copied_over_tls_and_the_secret_of_the_pair_counts_there_too() {
        let ca = Authority::new();
        let (a, b) = two_nodes(&ca);
        let (at_a, at_b) = (tls(&ca, &a, "node-b"), tls(&ca, &b, "node-a"));
        let active = Active::new("good", Some(at_a.clone())).await;
        let standby = active.seen_by(Some(at_b.clone()));
        assert_eq!(standby.try_out().await, Ok(()));
        let (revision, bundle) = standby.project().await.unwrap();
        assert_eq!(bundle, Bundle::collect(&active.dir).unwrap());
        assert_eq!(revision, bundle.revision());
        assert_eq!(standby.alarms().await.unwrap().1[0]["state"], "acknowledged");
        for side in [&at_a, &at_b] {
            let status = lock(&side.status);
            assert!(status.tls_ok_at.is_some() && status.tls_error.is_none(), "{status:?}");
        }
        // the right certificate and the wrong secret
        let me = wire::Member { secret: b"other".to_vec(), ..member("b") };
        let e = Source { me, ..standby }.project().await.unwrap_err();
        assert!(e.contains("no project"), "{e}");
    }

    /// What passes between the nodes, seen by somebody in the middle.
    #[tokio::test]
    async fn nothing_of_the_project_can_be_read_on_the_way() {
        let ca = Authority::new();
        let (a, b) = two_nodes(&ca);
        for (with_tls, tag) in [(false, "seen"), (true, "hidden")] {
            let side = |own: &Signed, peer: &str| with_tls.then(|| tls(&ca, own, peer));
            let active = Active::new(tag, side(&a, "node-b")).await;
            let middle = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = middle.local_addr().unwrap();
            let target = active.addr;
            let heard = tokio::spawn(async move {
                let (mut standby, _) = middle.accept().await.unwrap();
                let mut active = TcpStream::connect(target).await.unwrap();
                let (mut to_active, mut to_standby) = (Vec::new(), Vec::new());
                let ((mut sr, mut sw), (mut ar, mut aw)) = (standby.split(), active.split());
                let up = pass_on(&mut sr, &mut aw, &mut to_active);
                let down = pass_on(&mut ar, &mut sw, &mut to_standby);
                tokio::join!(up, down);
                to_standby
            });
            let standby = Source { addr, ..active.seen_by(side(&b, "node-a")) };
            standby.project().await.unwrap();
            let heard = heard.await.unwrap();
            assert!(heard.len() > PROJECT.len());
            // the files are in base64
            let is_readable = heard.windows(12).any(|w| w == b"project.json");
            assert_eq!(is_readable, !with_tls);
        }
    }

    async fn pass_on(from: &mut (impl AsyncRead + Unpin), to: &mut (impl AsyncWrite + Unpin), heard: &mut Vec<u8>) {
        let mut some = [0; 4096];
        while let Ok(n @ 1..) = from.read(&mut some).await {
            heard.extend_from_slice(&some[..n]);
            if to.write_all(&some[..n]).await.is_err() {
                break;
            }
        }
        let _ = to.shutdown().await;
    }

    #[tokio::test]
    async fn a_certificate_that_is_not_the_peers_is_refused_by_either_side_and_both_say_why() {
        let (ca, other) = (Authority::new(), Authority::new());
        let (a, b) = two_nodes(&ca);
        let not_a = [
            ("wrong CA", other.sign_for("node-a", &["node-a"]), "UnknownIssuer"),
            ("another host", ca.sign_for("node-c", &["node-c"]), "not valid for name"),
            ("expired", ca.sign_expired("old-a", &["node-a"]), "expired"),
        ];
        for (n, (what, own, why)) in not_a.iter().enumerate() {
            let (at_a, at_b) = (tls(&ca, own, "node-b"), tls(&ca, &b, "node-a"));
            let active = Active::new(&format!("as-a-{n}"), Some(at_a.clone())).await;
            let e = active.seen_by(Some(at_b.clone())).project().await.unwrap_err();
            assert!(e.starts_with("TLS: ") && e.contains(why), "{what}: {e}");
            assert_eq!(error_of(&at_b), e, "{what}");
        }
        let not_b = [
            ("wrong CA", other.sign_for("node-b", &["node-b"]), "UnknownIssuer"),
            ("another host", ca.sign_for("node-c", &["node-c"]), "not valid for name"),
            ("expired", ca.sign_expired("old-b", &["node-b"]), "expired"),
        ];
        for (n, (what, own, why)) in not_b.iter().enumerate() {
            let (at_a, at_b) = (tls(&ca, &a, "node-b"), tls(&ca, own, "node-a"));
            let active = Active::new(&format!("as-b-{n}"), Some(at_a.clone())).await;
            let e = active.seen_by(Some(at_b.clone())).project().await.unwrap_err();
            assert!(e.contains("the other node refused the certificate"), "{what}: {e}");
            assert!(error_of(&at_b).contains("the other node refused"), "{what}: {}", error_of(&at_b));
            comes_to_say(&at_a, why).await;
        }
    }

    /// A client of rustls with the right authority that shows nothing.
    #[tokio::test]
    async fn a_client_without_a_certificate_gets_nothing() {
        let ca = Authority::new();
        let (a, _) = two_nodes(&ca);
        for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
            let at_a = tls(&ca, &a, "node-b");
            let active = Active::new(&format!("bare-{:?}", version.version), Some(at_a.clone())).await;
            let connector = opentag_tls::TlsConnector::from(ca.client(None, version));
            let stream = TcpStream::connect(active.addr).await.unwrap();
            let got = async {
                let mut stream = connector.connect(ServerName::try_from("node-a").unwrap(), stream).await?;
                stream.read_u8().await
            };
            assert!(got.await.is_err());
            comes_to_say(&at_a, "no certificates").await;
        }
    }

    #[tokio::test]
    async fn plain_and_tls_do_not_meet_and_neither_gives_way() {
        let ca = Authority::new();
        let (a, b) = two_nodes(&ca);
        let at_a = tls(&ca, &a, "node-b");
        let active = Active::new("only-a", Some(at_a.clone())).await;
        let e = active.seen_by(None).project().await.unwrap_err();
        assert!(e.contains("the other node speaks TLS and this one does not"), "{e}");
        comes_to_say(&at_a, "a connection without TLS").await;

        let at_b = tls(&ca, &b, "node-a");
        let active = Active::new("only-b", None).await;
        let e = active.seen_by(Some(at_b.clone())).project().await.unwrap_err();
        assert!(e.starts_with("TLS: ") && e.contains("is redundancy.tls off there?"), "{e}");
        assert_eq!(error_of(&at_b), e);
        assert!(active.seen_by(None).project().await.is_ok(), "two without it go on as they always did");
    }

    #[tokio::test]
    async fn a_renewed_certificate_is_used_for_the_next_connection_at_both_ends() {
        let ca = Authority::new();
        let (old_a, old_b) = (ca.sign_expired("node-a", &["node-a"]), ca.sign_expired("node-b", &["node-b"]));
        let (at_a, at_b) = (tls(&ca, &old_a, "node-b"), tls(&ca, &old_b, "node-a"));
        let active = Active::new("renewed", Some(at_a.clone())).await;
        let standby = active.seen_by(Some(at_b.clone()));
        assert!(standby.try_out().await.unwrap_err().contains("expired"));
        // the same files, and neither node is started again
        ca.sign_for("node-a", &["node-a"]);
        assert!(standby.try_out().await.unwrap_err().contains("the other node refused"), "b's is still the old one");
        ca.sign_for("node-b", &["node-b"]);
        assert_eq!(standby.try_out().await, Ok(()));
        assert_eq!((error_of(&at_a), error_of(&at_b)), Default::default());
        // an older connection that fails only now does not make that untrue
        let before = lock(&at_a.last_good).unwrap() - Duration::from_millis(1);
        at_a.note(before, Err("late"));
        assert_eq!(error_of(&at_a), "");
        at_a.note(Instant::now(), Err("new"));
        assert_eq!(error_of(&at_a), "new");
    }

    #[tokio::test]
    async fn connections_that_stand_still_in_the_handshake_hold_nobody_up_and_are_ended() {
        let ca = Authority::new();
        let (a, b) = two_nodes(&ca);
        let at_a = Tls { limit: Duration::from_secs(2), ..tls(&ca, &a, "node-b") };
        let active = Active::new("stalled", Some(at_a.clone())).await;
        let mut stalled = Vec::new();
        for n in 0..40 {
            let mut stream = TcpStream::connect(active.addr).await.unwrap();
            if n % 2 == 0 {
                stream.write_all(&[HANDSHAKE, 3, 1, 1, 0, 1]).await.unwrap(); // the beginning of a ClientHello
            }
            stalled.push(stream);
        }
        active.seen_by(Some(tls(&ca, &b, "node-a"))).project().await.unwrap();
        for mut stream in stalled {
            let mut rest = Vec::new();
            let ended = tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(&mut rest)).await;
            assert!(ended.is_ok(), "still open long after the limit");
        }
        // the good connection was later than those; one that comes after it counts
        assert_eq!(error_of(&at_a), "");
        let _stalled = TcpStream::connect(active.addr).await.unwrap();
        comes_to_say(&at_a, "no TLS handshake within 2 s").await;

        // and an active node that says nothing does not keep the standby waiting
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at_b = Tls { limit: Duration::from_millis(200), ..tls(&ca, &b, "node-a") };
        let e = Source { addr: silent.local_addr().unwrap(), me: member("b"), tls: Some(at_b) }.project().await;
        assert!(e.unwrap_err().contains("no TLS handshake within 0.2 s"));
    }

    #[tokio::test]
    async fn files_that_cannot_be_used_are_said_at_the_start() {
        let ca = Authority::new();
        let (a, b) = two_nodes(&ca);
        let at_a = tls(&ca, &a, "node-b");
        at_a.clone().look_at_the_files().await;
        assert_eq!(error_of(&at_a), "");
        std::fs::remove_file(&a.private_key).unwrap();
        at_a.clone().look_at_the_files().await;
        assert!(error_of(&at_a).starts_with(&format!("private_key {}: ", a.private_key)), "{}", error_of(&at_a));
        // nor does the node answer without them
        let active = Active::new("no-key", Some(at_a)).await;
        assert!(active.seen_by(Some(tls(&ca, &b, "node-a"))).project().await.is_err());
        assert!(active.seen_by(None).project().await.is_err());
    }

    #[test]
    fn what_the_settings_take_as_a_name_can_be_in_a_certificate() {
        for name in ["node-b", "node_b.example.com", "192.0.2.12", "[2001:db8::12]"] {
            let mut cfg = RedundancyCfg { peer: format!("{name}:4850"), ..Default::default() };
            assert!(side(&cfg).is_none());
            cfg.tls.enabled = true;
            assert!(side(&cfg).unwrap().is_ok(), "{name}");
        }
    }
}
