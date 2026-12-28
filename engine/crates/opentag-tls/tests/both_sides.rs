//! What the two sides accept of each other, over a connection in memory, and what an error says about a file.

use opentag_testkit::pki::{Authority, Signed};
use opentag_tls::{certificates, private_key, Files, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::rustls::{version, ProtocolVersion};

fn files(trusted: &Authority, own: &Signed) -> Files {
    Files {
        ca_file: trusted.ca_file.clone(),
        certificate: own.certificate.clone(),
        private_key: own.private_key.clone(),
    }
}

/// One byte each way: `Ok` when both sides let the other in.
async fn talk(client: &Files, server: &Files, name: &str) -> Result<(), String> {
    let (near, far) = tokio::io::duplex(16 * 1024);
    let (connector, acceptor) = (client.connector().unwrap(), server.acceptor().unwrap());
    let name = ServerName::try_from(name.to_string()).unwrap();
    let client = async {
        let mut s = connector.connect(name, near).await.map_err(|e| format!("client: {e}"))?;
        s.write_all(&[1]).await.map_err(|e| format!("client: {e}"))?;
        s.flush().await.map_err(|e| format!("client: {e}"))?;
        s.read_u8().await.map(drop).map_err(|e| format!("client: {e}"))
    };
    let server = async {
        let mut s = acceptor.accept(far).await.map_err(|e| format!("server: {e}"))?;
        let byte = s.read_u8().await.map_err(|e| format!("server: {e}"))?;
        s.write_all(&[byte]).await.map_err(|e| format!("server: {e}"))?;
        s.flush().await.map_err(|e| format!("server: {e}"))
    };
    let (client, server) = tokio::join!(client, server);
    server.and(client)
}

#[tokio::test]
async fn both_sides_want_a_certificate_of_their_authority() {
    let (ca, other) = (Authority::new(), Authority::new());
    let (station, client) = (ca.sign("station"), ca.sign("client"));
    let good = files(&ca, &station);
    assert_eq!(talk(&files(&ca, &client), &good, "127.0.0.1").await, Ok(()));
    let e = talk(&files(&ca, &other.sign("stranger")), &good, "127.0.0.1").await.unwrap_err();
    assert!(e.contains("server: ") && e.contains("certificate"), "a client of another authority: {e}");
    let e = talk(&files(&other, &client), &good, "127.0.0.1").await.unwrap_err();
    assert!(e.contains("UnknownIssuer") || e.contains("UnknownCA"), "a server of another authority: {e}");
    let e = talk(&files(&ca, &client), &good, "192.0.2.9").await.unwrap_err();
    assert!(!e.is_empty(), "the certificate is not for this address");
}

#[tokio::test]
async fn a_client_speaks_tls_1_2_and_1_3() {
    let ca = Authority::new();
    let (station, client) = (ca.sign("station"), files(&ca, &ca.sign("client")));
    for (offered, spoken) in [(&version::TLS12, ProtocolVersion::TLSv1_2), (&version::TLS13, ProtocolVersion::TLSv1_3)]
    {
        let (near, far) = tokio::io::duplex(16 * 1024);
        let acceptor = opentag_tls::TlsAcceptor::from(ca.server(&station, offered));
        let name = ServerName::try_from("localhost").unwrap();
        let connector = client.connector().unwrap();
        let (c, s) = tokio::join!(connector.connect(name, near), acceptor.accept(far));
        assert_eq!(c.unwrap().get_ref().1.protocol_version(), Some(spoken));
        assert!(s.unwrap().get_ref().1.peer_certificates().is_some(), "the client showed its certificate");
    }
}

#[test]
fn an_error_names_the_setting_and_the_file_and_shows_nothing_of_a_key() {
    let ca = Authority::new();
    let own = ca.sign("station");
    let text = std::fs::read_to_string(&own.private_key).unwrap();
    let secret = text.lines().nth(1).unwrap().to_string();
    let error = certificates("certificate", &own.private_key).unwrap_err();
    assert_eq!(error, format!("certificate {}: no certificate in the file", own.private_key));
    // a key with a letter too many in it
    std::fs::write(&own.private_key, text.replacen(&secret, &format!("{secret}!"), 1)).unwrap();
    let error = private_key("private_key", &own.private_key).unwrap_err();
    assert!(error.starts_with(&format!("private_key {}: ", own.private_key)) && !error.contains(&secret), "{error}");
    let error = private_key("private_key", &own.certificate).unwrap_err();
    assert!(error.ends_with("no private key without a passphrase in the file"), "{error}");
    assert!(private_key("private_key", "/no/such/key.pem").unwrap_err().starts_with("private_key /no/such/key.pem: "));
}

#[test]
fn a_key_of_another_certificate_is_refused_before_any_connection() {
    let ca = Authority::new();
    let (one, two) = (ca.sign("one"), ca.sign("two"));
    let mixed = Files {
        ca_file: ca.ca_file.clone(),
        certificate: one.certificate.clone(),
        private_key: two.private_key.clone(),
    };
    let errors = [mixed.connector().err().unwrap(), mixed.acceptor().err().unwrap()];
    for e in errors {
        assert!(e.contains(&one.certificate) && e.contains(&two.private_key), "{e}");
    }
}
