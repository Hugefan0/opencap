//! Private keys that OpenSSL encrypted, in every form it writes: the ones the driver reads, and what it says to the others (D-802).
//! Without the program `openssl` the test says so and passes; the tests of `keys.rs` make their keys themselves.

use std::path::Path;
use std::process::Command;

use opentag_driver_opcua_client::keys::unlock;

const PASSWORD: &str = "right-0ne";

fn openssl(dir: &Path, args: &str) -> bool {
    let run = Command::new("openssl").args(args.split(' ')).current_dir(dir).output();
    run.is_ok_and(|done| done.status.success())
}

#[test]
fn keys_that_openssl_encrypted_are_read_or_refused_with_the_command_that_converts_them() {
    let dir = std::env::temp_dir().join(format!("opentag-ua-openssl-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    if !openssl(&dir, "genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out open.pem") {
        eprintln!("SKIPPED: there is no openssl here");
        return;
    }
    let open = unlock(&dir.join("open.pem"), "any").unwrap();
    assert!(open.was_open);
    let der = open.key.to_der().unwrap();
    for how in ["", "-v2 aes-256-cbc ", "-v2 aes-128-cbc ", "-scrypt "] {
        let made = openssl(&dir, &format!("pkcs8 -topk8 {how}-in open.pem -out locked.pem -passout pass:{PASSWORD}"));
        assert!(made, "{how}");
        let read = unlock(&dir.join("locked.pem"), PASSWORD).unwrap_or_else(|e| panic!("{how}: {e}"));
        assert!(!read.was_open && read.key.to_der().unwrap().as_bytes() == der.as_bytes(), "{how}");
        let why = unlock(&dir.join("locked.pem"), "right-0nE").err().unwrap();
        assert!(why.contains("does not open it"), "{how}: {why}");
    }
    for how in ["-v2 des3 ", "-v2 aes-256-cbc -v2prf hmacWithSHA1 ", "-v1 PBE-SHA1-3DES "] {
        // a build of OpenSSL can be without the old ones
        if openssl(&dir, &format!("pkcs8 -topk8 {how}-in open.pem -out old.pem -passout pass:{PASSWORD}")) {
            let why = unlock(&dir.join("old.pem"), PASSWORD).err().unwrap();
            assert!(why.contains("not supported") && why.contains("openssl pkcs8 -topk8"), "{how}: {why}");
        }
    }
    if openssl(&dir, &format!("rsa -aes256 -traditional -in open.pem -out old.pem -passout pass:{PASSWORD}")) {
        let why = unlock(&dir.join("old.pem"), PASSWORD).err().unwrap();
        assert!(why.contains("old form of OpenSSL") && why.contains("openssl pkcs8 -topk8"), "{why}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
