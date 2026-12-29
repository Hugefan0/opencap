//! The server's certificate trust list, the way KEPServerEX's OPC UA Configuration Manager shows it: the server's own
//! certificate, the trusted client certificates and the rejected ones (every client that was refused is saved in
//! `rejected/`). Trusting moves a certificate from `rejected/` to `trusted/`, rejecting moves it back, deleting
//! removes it; the stack reads both folders on every session, so no restart is needed (D-398).
//!
//! A certificate is found by the SHA-1 thumbprint of its content, never by its file name: a file named like another
//! certificate does not take its place.

use std::path::{Path, PathBuf};

use opcua::crypto::{CertificateStore, X509};
use serde_json::{json, Value as Json};

use opentag_core::config::OpcUaServerCfg;
use opentag_core::time::{Digits, Timestamp};

/// Where the server keeps its PKI: `pki_dir`, else a folder of the temporary directory (a server with no
/// `pki_dir` generates nothing worth keeping, and `trusted_certs_dir` is mirrored into it, see [`mirror_trusted`]).
pub fn pki_root(cfg: &OpcUaServerCfg) -> PathBuf {
    match cfg.pki_dir.as_deref().filter(|d| !d.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => std::env::temp_dir().join("opentag-opcua-pki"),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum TrustError {
    /// No certificate with this thumbprint in the folder the action needs.
    NotFound,
    /// The thumbprint is not 40 hex digits.
    BadThumbprint,
    Io(String),
}

impl std::fmt::Display for TrustError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TrustError::NotFound => write!(f, "no such certificate"),
            TrustError::BadThumbprint => write!(f, "a thumbprint is 40 hexadecimal digits"),
            TrustError::Io(e) => write!(f, "{e}"),
        }
    }
}

/// A certificate on disk.
struct Found {
    path: PathBuf,
    cert: Option<X509>,
    error: Option<String>,
}

fn read_dir(dir: &Path) -> Vec<Found> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<Found> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| {
            let n = e.file_name().to_string_lossy().to_ascii_lowercase();
            n.ends_with(".der") || n.ends_with(".crt") || n.ends_with(".cer") || n.ends_with(".pem")
        })
        .map(|e| {
            let path = e.path();
            let parsed = std::fs::read(&path).map_err(|e| e.to_string()).and_then(|bytes| {
                let pem = path.extension().is_some_and(|x| x.eq_ignore_ascii_case("pem"));
                let r = if pem { X509::from_pem(&bytes) } else { X509::from_der(&bytes) };
                r.map_err(|_| "not a certificate".to_string())
            });
            match parsed {
                Ok(cert) => Found { path, cert: Some(cert), error: None },
                Err(error) => Found { path, cert: None, error: Some(error) },
            }
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// The CN of a certificate (the stack returns it as `CN=name`).
fn common_name(c: &X509) -> Option<String> {
    c.common_name().ok().map(|n| n.strip_prefix("CN=").unwrap_or(&n).to_string())
}

fn thumbprint(c: &X509) -> String {
    c.thumbprint().as_hex_string()
}

fn describe(f: &Found, state: &str) -> Json {
    let file = f.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match &f.cert {
        Some(c) => {
            let now = Timestamp::now();
            // the certificate gives chrono's type; its seconds are taken without naming it (D-785)
            let nb = c.not_before().ok().and_then(|t| Timestamp::from_unix(t.timestamp(), 0));
            let na = c.not_after().ok().and_then(|t| Timestamp::from_unix(t.timestamp(), 0));
            json!({
                "thumbprint": thumbprint(c),
                "subject": c.subject_name(),
                "common_name": common_name(c),
                "not_before": nb.map(|t| t.rfc3339(Digits::Secs)),
                "not_after": na.map(|t| t.rfc3339(Digits::Secs)),
                "expired": na.is_some_and(|t| t < now),
                "not_yet_valid": nb.is_some_and(|t| t > now),
                "file": file,
                "state": state,
            })
        }
        None => json!({"thumbprint": null, "file": file, "state": state, "error": f.error}),
    }
}

/// `{own, trusted: [...], rejected: [...]}` of the PKI folder (missing folders are empty lists).
pub fn list(pki: &Path) -> Json {
    let own = read_dir(&pki.join("own")).into_iter().filter(|f| f.cert.is_some()).map(|f| describe(&f, "own")).next();
    let trusted: Vec<Json> = read_dir(&pki.join("trusted")).iter().map(|f| describe(f, "trusted")).collect();
    let rejected: Vec<Json> = read_dir(&pki.join("rejected")).iter().map(|f| describe(f, "rejected")).collect();
    json!({"pki_dir": pki.display().to_string(), "own": own, "trusted": trusted, "rejected": rejected})
}

fn valid_thumbprint(t: &str) -> Result<String, TrustError> {
    let t = t.trim().to_ascii_lowercase();
    if t.len() == 40 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(t)
    } else {
        Err(TrustError::BadThumbprint)
    }
}

fn find(dir: &Path, thumb: &str) -> Option<Found> {
    read_dir(dir).into_iter().find(|f| f.cert.as_ref().is_some_and(|c| thumbprint(c) == thumb))
}

fn io(e: std::io::Error) -> TrustError {
    TrustError::Io(e.to_string())
}

/// Move the certificate from `from/` to `to/`; an equal certificate already in `to/` is replaced by the move.
fn relocate(pki: &Path, thumbprint: &str, from: &str, to: &str) -> Result<Json, TrustError> {
    let thumb = valid_thumbprint(thumbprint)?;
    let found = find(&pki.join(from), &thumb).ok_or(TrustError::NotFound)?;
    let dest_dir = pki.join(to);
    std::fs::create_dir_all(&dest_dir).map_err(io)?;
    // the stack looks a certificate up by this exact file name: a file moved under another name is not trusted
    let cert = found.cert.as_ref().ok_or(TrustError::NotFound)?;
    let dest = dest_dir.join(CertificateStore::cert_file_name(cert));
    // the same certificate under another file name would be a second copy
    if let Some(dup) = find(&dest_dir, &thumb) {
        if dup.path != dest {
            std::fs::remove_file(&dup.path).map_err(io)?;
        }
    }
    // copy then delete: a rename fails across devices and leaves nothing half done
    std::fs::copy(&found.path, &dest).map_err(io)?;
    std::fs::remove_file(&found.path).map_err(io)?;
    Ok(describe(&Found { path: dest, cert: found.cert, error: None }, to))
}

/// Trust a refused client certificate (`rejected/` -> `trusted/`).
pub fn trust(pki: &Path, thumbprint: &str) -> Result<Json, TrustError> {
    relocate(pki, thumbprint, "rejected", "trusted")
}

/// Stop trusting a client certificate (`trusted/` -> `rejected/`): the next session with it is refused.
pub fn reject(pki: &Path, thumbprint: &str) -> Result<Json, TrustError> {
    relocate(pki, thumbprint, "trusted", "rejected")
}

/// Delete a client certificate from the trusted or the rejected list (a client that connects again lands in
/// `rejected/` again). The server's own certificate cannot be deleted here.
pub fn remove(pki: &Path, thumbprint: &str) -> Result<(), TrustError> {
    let thumb = valid_thumbprint(thumbprint)?;
    for dir in ["rejected", "trusted"] {
        if let Some(f) = find(&pki.join(dir), &thumb) {
            return std::fs::remove_file(f.path).map_err(io);
        }
    }
    Err(TrustError::NotFound)
}

/// Give every certificate in `<pki>/trusted` the file name the stack looks for (`<CN> [<thumbprint>].der`). An
/// administrator who copies a client certificate in by hand under any other name would otherwise be refused with
/// `BadCertificateUntrusted` and no hint why. Returns the number of files renamed.
pub fn normalize_trusted(pki: &Path) -> usize {
    let dir = pki.join("trusted");
    let mut renamed = 0;
    for f in read_dir(&dir) {
        let Some(c) = &f.cert else { continue };
        let want = dir.join(CertificateStore::cert_file_name(c));
        if want == f.path {
            continue;
        }
        let Ok(der) = c.to_der() else { continue };
        if (want.exists() || std::fs::write(&want, der).is_ok()) && std::fs::remove_file(&f.path).is_ok() {
            renamed += 1;
        }
    }
    renamed
}

/// Make `<pki>/trusted` hold exactly the certificates of `source` (`trusted_certs_dir`): copy the new ones, delete
/// those that are gone. The stack has a fixed PKI layout, so a separate trusted folder is mirrored into it. Returns
/// the number of files changed.
pub fn mirror_trusted(source: &Path, pki: &Path) -> usize {
    let dest = pki.join("trusted");
    let _ = std::fs::create_dir_all(&dest);
    let wanted = read_dir(source);
    let mut changed = 0;
    let keep: Vec<String> = wanted.iter().filter_map(|f| f.cert.as_ref().map(thumbprint)).collect();
    for f in &wanted {
        let Some(c) = &f.cert else { continue };
        if find(&dest, &thumbprint(c)).is_none() {
            if let Ok(der) = c.to_der() {
                if std::fs::write(dest.join(CertificateStore::cert_file_name(c)), der).is_ok() {
                    changed += 1;
                }
            }
        }
    }
    for f in read_dir(&dest) {
        let gone = f.cert.as_ref().is_some_and(|c| !keep.contains(&thumbprint(c)));
        if gone && std::fs::remove_file(&f.path).is_ok() {
            changed += 1;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use opcua::crypto::{X509Data, X509};

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("opentag-trust-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn cert(cn: &str) -> (X509, String) {
        let mut data = X509Data::sample_cert();
        data.common_name = cn.into();
        let (c, _) = X509::cert_and_pkey(&data).unwrap();
        let t = thumbprint(&c);
        (c, t)
    }

    #[test]
    fn trust_reject_and_delete_move_a_certificate_by_its_thumbprint() {
        let pki = scratch("moves");
        let (c, t) = cert("client-a");
        std::fs::create_dir_all(pki.join("rejected")).unwrap();
        // the file name lies about the certificate: only the content counts
        std::fs::write(pki.join("rejected").join("whatever.der"), c.to_der().unwrap()).unwrap();
        let l = list(&pki);
        assert_eq!(l["rejected"][0]["thumbprint"], t);
        assert_eq!(l["rejected"][0]["common_name"], "client-a");
        assert_eq!(trust(&pki, "00").unwrap_err(), TrustError::BadThumbprint);
        assert_eq!(trust(&pki, &"0".repeat(40)).unwrap_err(), TrustError::NotFound);
        assert_eq!(trust(&pki, &t.to_uppercase()).unwrap()["state"], "trusted");
        // the file now has the name the stack looks for, whatever it was called before
        let name = CertificateStore::cert_file_name(&c);
        assert!(pki.join("trusted").join(&name).exists(), "{name}");
        assert!(!pki.join("rejected").join("whatever.der").exists());
        let l = list(&pki);
        assert_eq!((l["trusted"].as_array().unwrap().len(), l["rejected"].as_array().unwrap().len()), (1, 0));
        assert_eq!(reject(&pki, &t).unwrap()["state"], "rejected");
        assert_eq!(list(&pki)["trusted"].as_array().unwrap().len(), 0);
        remove(&pki, &t).unwrap();
        assert_eq!(remove(&pki, &t).unwrap_err(), TrustError::NotFound);
        let _ = std::fs::remove_dir_all(&pki);
    }

    #[test]
    fn a_certificate_copied_in_by_hand_gets_the_name_the_stack_looks_for() {
        let pki = scratch("normalize");
        let (c, _) = cert("hand");
        std::fs::create_dir_all(pki.join("trusted")).unwrap();
        std::fs::write(pki.join("trusted").join("hand copied.pem.der"), c.to_der().unwrap()).unwrap();
        assert_eq!(normalize_trusted(&pki), 1);
        assert_eq!(normalize_trusted(&pki), 0);
        assert!(pki.join("trusted").join(CertificateStore::cert_file_name(&c)).exists());
        assert_eq!(list(&pki)["trusted"].as_array().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&pki);
    }

    #[test]
    fn a_trusted_dir_is_mirrored_into_the_pki() {
        let (src, pki) = (scratch("src"), scratch("mirror"));
        let (a, ta) = cert("a");
        let (b, tb) = cert("b");
        std::fs::write(src.join("a.der"), a.to_der().unwrap()).unwrap();
        assert_eq!(mirror_trusted(&src, &pki), 1);
        assert_eq!(mirror_trusted(&src, &pki), 0, "nothing new, nothing done");
        std::fs::write(src.join("b.der"), b.to_der().unwrap()).unwrap();
        std::fs::remove_file(src.join("a.der")).unwrap();
        assert_eq!(mirror_trusted(&src, &pki), 2);
        let l = list(&pki);
        let thumbs: Vec<&str> =
            l["trusted"].as_array().unwrap().iter().map(|c| c["thumbprint"].as_str().unwrap()).collect();
        assert_eq!(thumbs, [tb.as_str()]);
        assert_ne!(ta, tb);
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&pki);
    }
}
