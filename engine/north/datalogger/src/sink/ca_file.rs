//! The authorities that sign the certificate of a server: those of the connection's `ca_file`, or the operating system's. For
//! the log destinations and the sinks of the streams.
//!
//! The path comes from whoever writes the settings, and an error is shown to them: it says what is wrong with the file and
//! never what is in it, as the messages of the PEM parser do.

use rustls::pki_types::CertificateDer;
use rustls::RootCertStore;

/// Every certificate of a PEM file, or the one of a DER file.
pub fn certificates(path: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    opentag_tls::certificates("ca_file", path)
}

/// What a server is verified with: the authorities in `ca_file` alone, or without it those of the operating system.
pub fn roots(ca_file: Option<&str>) -> Result<RootCertStore, String> {
    let mut roots = RootCertStore::empty();
    match ca_file {
        Some(path) => drop(roots.add_parsable_certificates(certificates(path)?)),
        None => drop(roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs)),
    }
    if roots.is_empty() {
        return Err("no certificate authority to verify the server with".into());
    }
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_names_the_file_and_never_shows_what_is_in_it() {
        let dir = std::env::temp_dir().join(format!("opentag-ca-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let certificate = |body: &str| format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n");
        for (name, text, why) in [
            ("hosts", "OPENTAG_API_TOKEN=s3cret\n".to_string(), "not a certificate"),
            ("line.pem", "-----BEGIN s3cret\nOPENTAG_API_TOKEN=s3cret\n".into(), "not a valid PEM file"),
            ("open.pem", "-----BEGIN s3cret-----\nOPENTAG_API_TOKEN=s3cret\n".into(), "not a valid PEM file"),
            ("base64.pem", certificate("s3cret!"), "not a valid PEM file"),
            ("other.pem", certificate("czNjcmV0"), "not a certificate"),
            ("key.pem", "-----BEGIN PRIVATE KEY-----\nczNjcmV0\n-----END PRIVATE KEY-----\n".into(), "no certificate"),
            ("empty.pem", String::new(), "no certificate"),
        ] {
            let path = dir.join(name).display().to_string();
            std::fs::write(&path, text).unwrap();
            for error in [certificates(&path).unwrap_err(), roots(Some(&path)).unwrap_err()] {
                assert!(error.starts_with(&format!("ca_file {path}: {why}")), "{error}");
                assert!(!error.contains("s3cret") && !error.contains("TOKEN") && !error.contains("115, 51"), "{error}");
            }
        }
        for (path, why) in [(dir.join("missing.pem"), ""), (dir.clone(), "not a file of certificates")] {
            let error = certificates(&path.display().to_string()).unwrap_err();
            assert!(error.contains(&format!("ca_file {}: {why}", path.display())), "{error}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
