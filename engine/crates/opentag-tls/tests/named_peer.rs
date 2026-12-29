//! A peer by its name (D-807): which certificates of the same authority either side lets in, and the mode of the key.

use opentag_testkit::pki::{Authority, Signed};
use opentag_tls::{Files, Peer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// One side: its certificate, and the name it wants to see.
fn side(ca: &Authority, own: &Signed, wants: &str) -> Peer {
    let files = Files {
        ca_file: ca.ca_file.clone(),
        certificate: own.certificate.clone(),
        private_key: own.private_key.clone(),
    };
    Peer { files, name: ServerName::try_from(wants.to_string()).unwrap() }
}

/// What each side says after a byte each way: the one that connects and the one that listens.
async fn talk(client: &Peer, server: &Peer) -> [Result<(), String>; 2] {
    let (near, far) = tokio::io::duplex(16 * 1024);
    let (connector, acceptor) = (client.connector().unwrap(), server.acceptor().unwrap());
    let connects = async {
        let mut s = connector.connect(client.name.clone(), near).await?;
        s.write_all(&[1]).await?;
        s.flush().await?;
        s.read_u8().await.map(drop)
    };
    let listens = async {
        let mut s = acceptor.accept(far).await?;
        let byte = s.read_u8().await?;
        s.write_all(&[byte]).await?;
        s.flush().await
    };
    let (connects, listens): (std::io::Result<()>, std::io::Result<()>) = tokio::join!(connects, listens);
    [connects, listens].map(|end| end.map_err(|e| e.to_string()))
}

#[tokio::test]
async fn both_sides_let_in_the_peer_they_name_and_no_other_host_of_the_authority() {
    let ca = Authority::new();
    let node = |name: &str| ca.sign_for(name, &[name]);
    let (a, b, c) = (node("node-a"), node("node-b"), node("node-c"));
    assert_eq!(talk(&side(&ca, &b, "node-a"), &side(&ca, &a, "node-b")).await, [Ok(()), Ok(())]);

    // c has a certificate of the same authority, and asks a for what belongs to b
    let [asked, refused] = talk(&side(&ca, &c, "node-a"), &side(&ca, &a, "node-b")).await;
    let refused = refused.unwrap_err();
    assert!(refused.contains("not valid for name") && refused.contains("node-b"), "{refused}");
    assert!(asked.unwrap_err().contains("alert"), "c is told, and gets nothing");

    // and c in the place of a is not asked for anything
    let [asked, _] = talk(&side(&ca, &b, "node-a"), &side(&ca, &c, "node-b")).await;
    let asked = asked.unwrap_err();
    assert!(asked.contains("not valid for name") && asked.contains("node-a"), "{asked}");

    // an address is a name too
    let (x, y) = (ca.sign_for("x", &["192.0.2.11"]), ca.sign_for("y", &["192.0.2.12"]));
    assert_eq!(talk(&side(&ca, &x, "192.0.2.12"), &side(&ca, &y, "192.0.2.11")).await, [Ok(()), Ok(())]);
    assert!(talk(&side(&ca, &x, "192.0.2.12"), &side(&ca, &y, "192.0.2.13")).await[1].is_err());
}

#[tokio::test]
async fn the_name_does_not_replace_the_authority_or_the_dates() {
    let (ca, other) = (Authority::new(), Authority::new());
    let a = ca.sign_for("node-a", &["node-a"]);
    let server = side(&ca, &a, "node-b");
    let stranger = side(&ca, &other.sign_for("node-b", &["node-b"]), "node-a");
    let e = talk(&stranger, &server).await[1].clone().unwrap_err();
    assert!(e.contains("UnknownIssuer"), "{e}");
    let old = side(&ca, &ca.sign_expired("node-b", &["node-b"]), "node-a");
    let e = talk(&old, &server).await[1].clone().unwrap_err();
    assert!(e.contains("expired"), "{e}");
}

#[cfg(unix)]
#[test]
fn a_key_that_every_user_of_the_computer_can_read_is_not_used() {
    use std::os::unix::fs::PermissionsExt;
    let ca = Authority::new();
    let own = ca.sign("node-a");
    let peer = side(&ca, &own, "node-b");
    let with_mode = |mode: u32| {
        std::fs::set_permissions(&own.private_key, std::fs::Permissions::from_mode(mode)).unwrap();
        [peer.connector().err(), peer.acceptor().err()]
    };
    for good in [0o600, 0o640, 0o440] {
        assert_eq!(with_mode(good), [None, None], "{good:o}");
    }
    for bad in [0o644, 0o604, 0o602] {
        for e in with_mode(bad) {
            let e = e.unwrap_or_else(|| panic!("{bad:o} was taken"));
            assert!(e.starts_with(&format!("private_key {}: ", own.private_key)), "{e}");
            assert!(e.contains(&format!("mode {bad:o}")) && e.contains("chmod 600"), "{e}");
        }
    }
}
