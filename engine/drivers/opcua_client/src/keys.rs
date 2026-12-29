//! The client's own certificate and private key at the paths the device names (`certificate`, `private_key`).
//!
//! Both files missing: a self-signed pair is generated there, as `docs/drivers/opcua-client` says (the stack itself
//! only does that for its own `pki/` folder, so a configured path used to fail with "Cannot read cert"). One of the
//! two missing is an error, never a replacement of the other: a key is not made to fit an existing certificate.
//!
//! With `private_key_password_env` the key is encrypted in its file (PKCS #8, D-802). It is decrypted in memory at every connect; neither
//! the key nor the password is written anywhere.

use std::path::Path;
use std::sync::Mutex;

use opcua::crypto::{CertificateStore, PrivateKey, X509Data, X509};
use opcua::types::{ApplicationDescription, UAString};
use pkcs8::der::pem::PemLabel as _;
use pkcs8::{pkcs5, EncryptedPrivateKeyInfo, LineEnding, PrivateKeyInfo, SecretDocument};

use opentag_core::sync::lock;

/// Two devices that name the same paths must not both generate.
static GENERATING: Mutex<()> = Mutex::new(());

/// Rounds of PBKDF2 for a key that is made here.
const ROUNDS: u32 = 100_000;

/// Make sure `cert` and `key` exist: generate the pair when neither does, the key encrypted when there is a `password`.
pub fn ensure_keypair(cert: &str, key: &str, application_uri: &str, password: Option<&str>) -> Result<(), String> {
    let _one_at_a_time = lock(&GENERATING);
    let (c, k) = (Path::new(cert), Path::new(key));
    match (c.exists(), k.exists()) {
        (true, true) => Ok(()),
        (false, false) => {
            let app = ApplicationDescription {
                application_uri: UAString::from(application_uri),
                application_name: "opentag".into(),
                ..Default::default()
            };
            let data = X509Data::from(app);
            let made = match password {
                None => CertificateStore::create_certificate_and_key(&data, false, c, k).map(|_| restrict(k)),
                Some(password) => create_encrypted(&data, c, k, password),
            };
            made.map_err(|e| format!("cannot generate the client certificate {cert} and key {key}: {e}"))
        }
        (true, false) => Err(format!("the private key {key} is missing while the certificate {cert} exists")),
        (false, true) => Err(format!("the certificate {cert} is missing while the private key {key} exists")),
    }
}

fn create_encrypted(data: &X509Data, cert: &Path, key: &Path, password: &str) -> Result<(), String> {
    let text = |e: &dyn std::fmt::Display| e.to_string();
    let (certificate, made) = X509::cert_and_pkey(data)?;
    let made = made.to_der().map_err(|e| text(&e))?;
    let mut salt = [0; 16];
    let mut iv = [0; 16];
    getrandom::fill(&mut salt).and_then(|()| getrandom::fill(&mut iv)).map_err(|e| text(&e))?;
    let how = pkcs5::pbes2::Parameters::pbkdf2_sha256_aes256cbc(ROUNDS, &salt, &iv).map_err(|e| text(&e))?;
    let made = PrivateKeyInfo::try_from(made.as_bytes()).map_err(|e| text(&e))?;
    let locked = made.encrypt_with_params(how, password).map_err(|e| text(&e))?;
    let pem = locked.to_pem(EncryptedPrivateKeyInfo::PEM_LABEL, LineEnding::LF).map_err(|e| text(&e))?;
    for path in [cert, key] {
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder).map_err(|e| text(&e))?;
        }
    }
    std::fs::write(key, pem.as_bytes()).map_err(|e| text(&e))?;
    restrict(key);
    let certificate = certificate.to_der().map_err(|_| "the certificate cannot be written".to_string())?;
    std::fs::write(cert, certificate).map_err(|e| {
        // half a pair would be refused at the next connect
        let _ = std::fs::remove_file(key);
        text(&e)
    })
}

/// A private key that was read with a password.
pub struct Unlocked {
    pub key: PrivateKey,
    /// The file has the key as it is: the password protects nothing.
    pub was_open: bool,
}

/// The private key in the PEM file `path`, decrypted with `password`. An error names the file and never the password.
pub fn unlock(path: &Path, password: &str) -> Result<Unlocked, String> {
    let fail = |why: &str| format!("private_key {}: {why}", path.display());
    let text = std::fs::read_to_string(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::InvalidData => fail(NO_KEY),
        _ => fail(&e.to_string()),
    })?;
    // what the traditional form of OpenSSL makes of a password is weak (one round of MD5)
    if text.contains("Proc-Type: 4,ENCRYPTED") {
        return Err(fail(&format!("it is encrypted in the old form of OpenSSL, which is not supported; {CONVERT}")));
    }
    // the file may have something else before and after the key, as `openssl pkcs12` writes it
    let label = EncryptedPrivateKeyInfo::PEM_LABEL;
    let end = format!("-----END {label}-----");
    let Some(start) = text.find(&format!("-----BEGIN {label}-----")) else {
        let key = PrivateKey::from_pem(text.as_bytes()).map_err(|_| fail(NO_KEY))?;
        return Ok(Unlocked { key, was_open: true });
    };
    let text = &text[start..];
    let text = &text[..text.find(&end).map_or(text.len(), |at| at + end.len())];
    let (_, locked) = SecretDocument::from_pem(text).map_err(|_| fail("the encrypted key is damaged"))?;
    // the library does not say which of the two it is
    let locked = EncryptedPrivateKeyInfo::try_from(locked.as_bytes()).map_err(|_| fail(&unknown()))?;
    let open = locked.decrypt(password).map_err(|e| match e {
        pkcs8::Error::EncryptedPrivateKey(
            pkcs5::Error::UnsupportedAlgorithm { .. } | pkcs5::Error::NoPbes1CryptSupport,
        ) => fail(&unknown()),
        _ => fail(WRONG),
    })?;
    // a wrong password can leave bytes that end like a decrypted text
    let pem = open.to_pem(PrivateKeyInfo::PEM_LABEL, LineEnding::LF).map_err(|_| fail(WRONG))?;
    let key = PrivateKey::from_pem(pem.as_bytes())
        .map_err(|_| fail("the password is wrong, or the key is not an RSA key, which OPC UA needs"))?;
    Ok(Unlocked { key, was_open: false })
}

const NO_KEY: &str = "not an RSA private key in a PEM file";
const WRONG: &str = "the password in private_key_password_env does not open it";
const CONVERT: &str = "convert it with: openssl pkcs8 -topk8 -v2 aes-256-cbc -in OLD.pem -out NEW.pem";

fn unknown() -> String {
    format!(
        "it is damaged, or encrypted in a way that is not supported (AES with PBKDF2-SHA256 or scrypt is); {CONVERT}"
    )
}

/// A private key is for its owner only.
fn restrict(key: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(key, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = key;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("opentag-ua-keys-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn a_missing_pair_is_generated_once_and_then_kept() {
        let d = scratch("gen");
        let (c, k) = (d.join("client/cert.der"), d.join("client/key.pem"));
        let (cs, ks) = (c.to_str().unwrap(), k.to_str().unwrap());
        ensure_keypair(cs, ks, "urn:opentag:test", None).unwrap();
        let (der, pem) = (std::fs::read(&c).unwrap(), std::fs::read(&k).unwrap());
        assert!(!der.is_empty() && pem.starts_with(b"-----BEGIN"));
        // the stack can read what was made
        assert!(CertificateStore::read_cert(&c).is_ok() && CertificateStore::read_pkey(&k).is_ok());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&k).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // a second call changes nothing
        ensure_keypair(cs, ks, "urn:opentag:test", None).unwrap();
        assert_eq!((std::fs::read(&c).unwrap(), std::fs::read(&k).unwrap()), (der, pem));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn half_a_pair_is_an_error_and_is_not_completed() {
        let d = scratch("half");
        std::fs::create_dir_all(&d).unwrap();
        let (c, k) = (d.join("cert.der"), d.join("key.pem"));
        std::fs::write(&c, b"x").unwrap();
        let e = ensure_keypair(c.to_str().unwrap(), k.to_str().unwrap(), "urn:t", None).unwrap_err();
        assert!(e.contains("private key") && e.contains("missing"), "{e}");
        assert!(!k.exists());
        std::fs::remove_file(&c).unwrap();
        std::fs::write(&k, b"x").unwrap();
        assert!(ensure_keypair(c.to_str().unwrap(), k.to_str().unwrap(), "urn:t", None)
            .unwrap_err()
            .contains("certificate"));
        assert!(!c.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Few rounds, so that a debug build is quick.
    fn lock_with(key: &PrivateKey, password: &str, how: pkcs5::pbes2::Parameters) -> String {
        let der = key.to_der().unwrap();
        let locked = PrivateKeyInfo::try_from(der.as_bytes()).unwrap().encrypt_with_params(how, password).unwrap();
        locked.to_pem(EncryptedPrivateKeyInfo::PEM_LABEL, LineEnding::LF).unwrap().to_string()
    }

    #[test]
    fn an_encrypted_key_opens_with_its_password_only_and_an_error_never_has_the_password() {
        let d = scratch("locked");
        std::fs::create_dir_all(&d).unwrap();
        let path = d.join("key.pem");
        let key = PrivateKey::new(2048).unwrap();
        let (salt, iv) = ([7; 16], [9; 16]);
        let pbkdf2 = pkcs5::pbes2::Parameters::pbkdf2_sha256_aes256cbc(1000, &salt, &iv).unwrap();
        let few = pkcs5::scrypt::Params::new(4, 8, 1, 32).unwrap();
        let scrypt = pkcs5::pbes2::Parameters::scrypt_aes256cbc(few, &salt, &iv).unwrap();
        for how in [pbkdf2, scrypt] {
            // as `openssl pkcs12` writes it, with text around the key
            let text = lock_with(&key, "right-0ne", how);
            std::fs::write(&path, format!("Bag Attributes\n    friendlyName: line\n{text}Bag Attributes\n")).unwrap();
            let open = unlock(&path, "right-0ne").unwrap();
            assert!(!open.was_open && open.key.to_der().unwrap().as_bytes() == key.to_der().unwrap().as_bytes());
            for wrong in ["Right-0ne", "x"] {
                let why = unlock(&path, wrong).err().unwrap();
                assert!(why.contains("does not open it") && why.contains("key.pem"), "{why}");
                assert!(!why.contains("ight-0ne"), "{why}");
            }
        }
        let open = key.to_der().unwrap().to_pem(PrivateKeyInfo::PEM_LABEL, LineEnding::LF).unwrap();
        std::fs::write(&path, open.as_bytes()).unwrap();
        assert!(unlock(&path, "any").unwrap().was_open, "a key without a password is read as before, and that is said");
        let old = "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-256-CBC,00\n\nAA==\n-----END RSA PRIVATE KEY-----\n";
        for (text, says) in [
            (old, "openssl pkcs8 -topk8"),
            ("-----BEGIN ENCRYPTED PRIVATE KEY-----\nczNjcmV0\n-----END ENCRYPTED PRIVATE KEY-----\n", "damaged"),
            ("OPENTAG_API_TOKEN=s3cret", "not an RSA private key in a PEM file"),
        ] {
            std::fs::write(&path, text).unwrap();
            let why = unlock(&path, "any").err().unwrap();
            assert!(why.contains(says) && !why.contains("s3cret"), "{why}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
