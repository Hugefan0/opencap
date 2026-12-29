//! Certificate and key files as the settings name them.
//!
//! The path comes from whoever writes the settings, and an error is shown to them: it says what is wrong with the file and
//! never what is in it, as the messages of the PEM parser do.

use std::fs::File;
use std::io::Read;

use rustls::crypto::ring::default_provider;
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use rustls::sign::CertifiedKey;
use rustls::RootCertStore;

/// A certificate with the ones between it and its authority, and its key.
pub type Identity = (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>);

/// Larger than the authorities of the whole world, and small enough to read.
const MAX_BYTES: u64 = 8 * 1024 * 1024;

fn read(setting: &str, path: &str, what: &str) -> Result<Vec<u8>, String> {
    let bad = |why: &str| format!("{setting} {path}: {why}");
    // before it is opened: a pipe would wait for somebody to write into it
    let about = std::fs::metadata(path).map_err(|e| bad(&e.to_string()))?;
    if !about.is_file() || about.len() > MAX_BYTES {
        return Err(bad(&format!("not a file of {what}")));
    }
    let mut bytes = Vec::new();
    File::open(path).and_then(|f| f.take(MAX_BYTES).read_to_end(&mut bytes)).map_err(|e| bad(&e.to_string()))?;
    Ok(bytes)
}

fn is_pem(bytes: &[u8]) -> bool {
    bytes.windows(10).any(|w| w == b"-----BEGIN")
}

/// Every certificate of a PEM file, or the one of a DER file. `setting` names the setting in an error.
pub fn certificates(setting: &str, path: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let bad = |why: &str| format!("{setting} {path}: {why}");
    let bytes = read(setting, path, "certificates")?;
    let certs: Vec<CertificateDer<'static>> = if is_pem(&bytes) {
        CertificateDer::pem_slice_iter(&bytes).collect::<Result<_, _>>().map_err(|_| bad("not a valid PEM file"))?
    } else if bytes.is_empty() {
        Vec::new()
    } else {
        vec![CertificateDer::from(bytes)]
    };
    // a file that is not a certificate is an error here, not a refused handshake later
    if certs.iter().any(|c| RootCertStore::empty().add(c.clone()).is_err()) {
        return Err(bad("not a certificate"));
    }
    if certs.is_empty() {
        return Err(bad("no certificate in the file"));
    }
    Ok(certs)
}

/// The private key of a PEM or DER file (PKCS #8, PKCS #1 or SEC 1), without a passphrase.
pub fn private_key(setting: &str, path: &str) -> Result<PrivateKeyDer<'static>, String> {
    let bad = |why: &str| format!("{setting} {path}: {why}");
    let bytes = read(setting, path, "a private key")?;
    if is_pem(&bytes) {
        PrivateKeyDer::from_pem_slice(&bytes).map_err(|_| bad("no private key without a passphrase in the file"))
    } else {
        PrivateKeyDer::try_from(bytes).map_err(|_| bad("not a private key"))
    }
}

/// An error when any user of the computer may read or change the key in the file at `path`. Its group may: that is how a key of
/// root is given to a service. On Windows the access of a file is not a mode, and nothing is checked.
pub fn check_key_is_private(setting: &str, path: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let bad = |why: &str| format!("{setting} {path}: {why}");
        let mode = std::fs::metadata(path).map_err(|e| bad(&e.to_string()))?.permissions().mode() & 0o777;
        if mode & 0o007 != 0 {
            let why =
                format!("every user of this computer can use it (mode {mode:o}); take that away, as with chmod 600");
            return Err(bad(&why));
        }
    }
    #[cfg(not(unix))]
    let _ = (setting, path);
    Ok(())
}

/// The certificate that this side shows when it is asked for one, and its key. They have to belong together.
pub fn identity(certificate: &str, key: &str) -> Result<Identity, String> {
    let (chain, private_key) = (certificates("certificate", certificate)?, private_key("private_key", key)?);
    CertifiedKey::from_der(chain.clone(), private_key.clone_key(), &default_provider())
        .map_err(|e| format!("certificate {certificate} with private_key {key}: {e}"))?;
    Ok((chain, private_key))
}

/// A file that is a secret as a whole, as text. An error never says what is in it.
pub fn secret_text(setting: &str, path: &str, what: &str) -> Result<String, String> {
    String::from_utf8(read(setting, path, what)?).map_err(|_| format!("{setting} {path}: not a file of {what}"))
}
