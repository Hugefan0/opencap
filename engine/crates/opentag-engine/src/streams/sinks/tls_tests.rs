//! The HTTP and NATS sinks against servers with TLS on loopback, with certificates that are made while the test runs: whom
//! they trust, what they show of themselves, and what they say when it does not work. NATS against a real server is in
//! `tests/streams_nats_e2e.rs`.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opentag_testkit::pki::{Authority, Signed};
use rustls::{version, ServerConfig, ServerConnection, StreamOwned};
use serde_json::{json, Value};

use super::tls::explained;
use super::{sender_for, Secrets};
use crate::streams::out::{Item, SendError, Sender};

const LIMIT: Duration = Duration::from_secs(5);

/// A web server that answers every request with `status` and `page` and keeps its first line. It can be given another
/// certificate while it runs.
struct Web {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
    tls: Arc<Mutex<Arc<ServerConfig>>>,
}

impl Web {
    fn new(tls: Arc<ServerConfig>, status: u16, page: &'static str) -> Web {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let web =
            Web { port: listener.local_addr().unwrap().port(), seen: Arc::default(), tls: Arc::new(Mutex::new(tls)) };
        let (seen, tls) = (web.seen.clone(), web.tls.clone());
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let session = ServerConnection::new(tls.lock().unwrap().clone()).unwrap();
                let mut client = StreamOwned::new(session, client.unwrap());
                let mut request = Vec::new();
                let mut chunk = [0; 4096];
                // the head is enough: a request of these tests has one byte of a body at most
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match client.read(&mut chunk) {
                        Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
                        _ => {
                            // the alert arrives when the client can still send: a connection that is closed under it loses the reason
                            let _ = client.sock.shutdown(Shutdown::Write);
                            while client.sock.read(&mut chunk).is_ok_and(|n| n > 0) {}
                            break;
                        }
                    }
                }
                let text = String::from_utf8_lossy(&request).into_owned();
                if let Some(line) = text.lines().next() {
                    seen.lock().unwrap().push(line.to_string());
                    let length = page.len();
                    let head = format!("HTTP/1.1 {status} X\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
                    let _ = client.write_all(format!("{head}{page}").as_bytes());
                    client.conn.send_close_notify();
                    let _ = client.flush();
                }
            }
        });
        web
    }

    fn url(&self) -> String {
        format!("https://127.0.0.1:{}/in", self.port)
    }

    fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

fn http(settings: Value) -> Arc<dyn Sender> {
    let mut connection = json!({"type": "http", "timeout_ms": 5000});
    connection.as_object_mut().unwrap().extend(settings.as_object().unwrap().clone());
    sender_for(&serde_json::from_value(connection).unwrap(), &Secrets::default()).unwrap()
}

fn send(sender: &dyn Sender) -> Result<(), SendError> {
    let sink = json!({"type": "http", "connection": "c", "path": "p"});
    sender.send(&Item::sample("p", b"x"), &serde_json::from_value(sink).unwrap())
}

/// Neither the test of the connection nor a message gets through, for the same reason; the message waits.
fn refused(sender: &dyn Sender) -> String {
    let probed = sender.probe(LIMIT).expect_err("the test of the connection finds it");
    match send(sender) {
        Err(SendError::Retry(why)) => assert_eq!(why, probed),
        other => panic!("the message has to wait: {other:?}"),
    }
    probed
}

fn own(signed: &Signed) -> Value {
    json!({"certificate": signed.certificate, "private_key": signed.private_key})
}

fn with(a: &Value, b: &Value) -> Value {
    let mut both = a.clone();
    both.as_object_mut().unwrap().extend(b.as_object().unwrap().clone());
    both
}

#[test]
fn a_web_service_is_verified_with_the_authority_of_the_file_and_no_other() {
    let (ca, other) = (Authority::new(), Authority::new());
    let web = Web::new(Authority::open_server(&ca.sign("web")), 200, "");
    let to = json!({"base_url": web.url()});
    let trusting = |file: &str| http(with(&to, &json!({"ca_file": file})));
    let right = trusting(&ca.ca_file);
    assert!(right.probe(LIMIT).unwrap().contains("HTTP 200"));
    send(&*right).unwrap();
    assert_eq!(*web.seen.lock().unwrap(), ["HEAD /in HTTP/1.1", "POST /in/p HTTP/1.1"]);

    let why = refused(&*trusting(&other.ca_file));
    assert!(why.contains("UnknownIssuer") && why.contains("name the file of the right one in ca_file"), "{why}");
    let why = refused(&*http(to.clone()));
    assert!(why.contains("UnknownIssuer"), "the operating system does not know this authority: {why}");
    assert_eq!(web.requests(), 2, "nothing is sent to a server that is not the right one");

    let anyone = http(with(&to, &json!({"trust_server_certificate": true})));
    anyone.probe(LIMIT).unwrap();
    send(&*anyone).unwrap();
}

#[test]
fn a_der_file_and_a_file_with_several_authorities_are_read_too() {
    let (ca, other) = (Authority::new(), Authority::new());
    let web = Web::new(Authority::open_server(&ca.sign("web")), 200, "");
    let folder = crate::streams::samples::folder("ca");
    let (der, two) = (folder.join("ca.der"), folder.join("two.pem"));
    std::fs::write(&der, &opentag_tls::certificates("ca_file", &ca.ca_file).unwrap()[0]).unwrap();
    let pem = |ca: &Authority| std::fs::read_to_string(&ca.ca_file).unwrap();
    std::fs::write(&two, pem(&other) + &pem(&ca)).unwrap();
    for file in [der, two] {
        send(&*http(json!({"base_url": web.url(), "ca_file": file}))).unwrap();
    }
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_certificate_for_another_host_or_one_that_has_run_out_is_refused() {
    let ca = Authority::new();
    for (certificate, says) in [
        (ca.sign_for("elsewhere", &["erp.example"]), "not valid for name \"127.0.0.1\""),
        (ca.sign_expired("old", &["127.0.0.1", "localhost"]), "certificate expired"),
    ] {
        let web = Web::new(Authority::open_server(&certificate), 200, "");
        let why = refused(&*http(json!({"base_url": web.url(), "ca_file": ca.ca_file})));
        assert!(why.contains(says), "{why}");
        assert_eq!(web.requests(), 0);
    }
}

#[test]
fn a_web_service_that_wants_a_certificate_gets_the_one_of_the_connection() {
    let (ca, other) = (Authority::new(), Authority::new());
    for tls in [&version::TLS12, &version::TLS13] {
        let web = Web::new(ca.server(&ca.sign("web"), tls), 200, "");
        let to = json!({"base_url": web.url(), "ca_file": ca.ca_file});
        let known = http(with(&to, &own(&ca.sign("line"))));
        known.probe(LIMIT).unwrap();
        send(&*known).unwrap();
        assert_eq!(web.requests(), 2);
        for shown in
            [json!({}), own(&other.sign("stranger")), own(&ca.sign_expired("old", &["127.0.0.1", "localhost"]))]
        {
            let stranger = http(with(&to, &shown));
            let why = stranger.probe(LIMIT).unwrap_err();
            assert!(!why.is_empty(), "{tls:?}");
            assert!(matches!(send(&*stranger), Err(SendError::Retry(_))), "the message waits");
        }
        assert_eq!(web.requests(), 2, "no request without the right certificate");
    }
    // with TLS 1.2 the server says so during the handshake, always in time to be heard
    let web = Web::new(ca.server(&ca.sign("web"), &version::TLS12), 200, "");
    let to = json!({"base_url": web.url(), "ca_file": ca.ca_file});
    let why = refused(&*http(with(&to, &own(&ca.sign_expired("old", &["127.0.0.1", "localhost"])))));
    assert!(why.contains("CertificateExpired") && why.contains("does not accept the certificate"), "{why}");
}

#[test]
fn a_page_of_nginx_about_the_certificate_is_no_fault_of_the_message() {
    let ca = Authority::new();
    let tls = || Authority::open_server(&ca.sign("web"));
    for (page, waits) in [
        ("<html><head><title>400 No required SSL certificate was sent</title></head></html>", true),
        ("<html><head><title>400 The SSL certificate error</title></head></html>", true),
        ("the field \"SSL certificate\" is missing", false),
    ] {
        let web = Web::new(tls(), 400, page);
        let sender = http(json!({"base_url": web.url(), "ca_file": ca.ca_file}));
        if waits {
            assert!(refused(&*sender).contains("does not accept the certificate"), "{page}");
        } else {
            assert!(sender.probe(LIMIT).unwrap().contains("HTTP 400"), "{page}");
            assert!(matches!(send(&*sender), Err(SendError::Declined(why)) if why == "HTTP 400"), "{page}");
        }
    }
}

#[test]
fn a_file_that_cannot_be_used_is_named_and_nothing_is_sent() {
    let ca = Authority::new();
    let web = Web::new(Authority::open_server(&ca.sign("web")), 200, "");
    let (line, next) = (ca.sign("line"), ca.sign("next"));
    let folder = crate::streams::samples::folder("files");
    let write = |name: &str, text: &str| {
        let path = folder.join(name).display().to_string();
        std::fs::write(&path, text).unwrap();
        path
    };
    let missing = folder.join("missing.pem").display().to_string();
    let secret = write("secret.txt", "OPENTAG_API_TOKEN=s3cret\n");
    let locked =
        write("locked.key", "-----BEGIN ENCRYPTED PRIVATE KEY-----\nczNjcmV0\n-----END ENCRYPTED PRIVATE KEY-----\n");
    let pair = |certificate: &str, key: &str| json!({"certificate": certificate, "private_key": key});
    let nats = json!({"type": "nats", "servers": ["tls://127.0.0.1:1"], "timeout_ms": 1000});
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let _guard = rt.enter();
    for (settings, says) in [
        (json!({"ca_file": missing}), format!("ca_file {missing}: ")),
        (json!({"ca_file": secret}), format!("ca_file {secret}: not a certificate")),
        (pair(&missing, &line.private_key), format!("certificate {missing}: ")),
        (pair(&line.certificate, &missing), format!("private_key {missing}: ")),
        (pair(&line.certificate, &secret), format!("private_key {secret}: not a private key")),
        (pair(&line.certificate, &locked), format!("private_key {locked}: no private key without a passphrase")),
        (pair(&line.certificate, &next.private_key), format!("certificate {} with private_key", line.certificate)),
    ] {
        let why = refused(&*http(with(&json!({"base_url": web.url()}), &settings)));
        assert!(why.starts_with(&says) && !why.contains("s3cret"), "{why}");
        let bus = sender_for(&serde_json::from_value(with(&nats, &settings)).unwrap(), &Secrets::default()).unwrap();
        let why = bus.probe(LIMIT).unwrap_err();
        assert!(why.starts_with(&format!("nats: {says}")) && !why.contains("s3cret"), "{why}");
    }
    assert_eq!(web.requests(), 0);
    let login = |settings: Value, secrets: Secrets| {
        let bus = serde_json::from_value(with(&nats, &settings)).unwrap();
        sender_for(&bus, &secrets).unwrap().probe(LIMIT).unwrap_err()
    };
    for (file, says) in [(&missing, ""), (&secret, "not a credentials file")] {
        let why = login(json!({"auth": "creds_file", "creds_file": file}), Secrets::default());
        assert!(why.starts_with(&format!("nats: creds_file {file}: {says}")) && !why.contains("s3cret"), "{why}");
    }
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_renewed_file_is_used_without_a_restart() {
    let (old, new) = (Authority::new(), Authority::new());
    let web = Web::new(Authority::open_server(&old.sign("web")), 200, "");
    let folder = crate::streams::samples::folder("renewed");
    let file = folder.join("ca.pem");
    std::fs::copy(&old.ca_file, &file).unwrap();
    let sender = http(json!({"base_url": web.url(), "ca_file": file}));
    send(&*sender).unwrap();
    *web.tls.lock().unwrap() = Authority::open_server(&new.sign("web"));
    assert!(matches!(send(&*sender), Err(SendError::Retry(_))), "the server has another authority now");
    std::fs::copy(&new.ca_file, &file).unwrap();
    // the request that failed made the sender forget what it had read
    send(&*sender).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_connection_that_the_server_ended_before_its_reason_arrived_names_the_certificate_too() {
    use std::io::ErrorKind;
    for kind in [ErrorKind::BrokenPipe, ErrorKind::ConnectionReset, ErrorKind::ConnectionAborted] {
        assert!(explained("io: gone".into(), Some(kind)).contains("may want a certificate of the client"), "{kind}");
    }
    assert_eq!(explained("io: refused".into(), Some(ErrorKind::ConnectionRefused)), "io: refused");
    assert_eq!(explained("io: gone".into(), None), "io: gone");
}
