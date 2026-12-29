//! What an encrypted connection trusts, and what it shows of itself: the files that a connection names with `ca_file`,
//! `certificate` and `private_key`, for the clients that take them ready made (HTTP and NATS).
//!
//! The files are read when a connection is made, so a renewed certificate needs no restart, and an error names the file and
//! never what is in it. Whatever is wrong with one of them, there is no connection: none is ever tried without it.

use std::io::ErrorKind;
use std::sync::Arc;

use opentag_datalogger::sink::ca_file;
use opentag_tls::Identity;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{ring, verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};

/// The settings, as the configuration's check leaves them: at most one of `ca_file` and `trust`, a certificate with its key.
#[derive(Debug, Clone, Default)]
pub struct Tls {
    /// Verify the server with the authorities in this file and no other; without it with those of the operating system.
    pub ca_file: Option<String>,
    /// `trust_server_certificate`: do not verify it at all.
    pub trust: bool,
    pub certificate: Option<String>,
    pub private_key: Option<String>,
}

impl Tls {
    /// The certificate for a server that asks for one.
    pub fn identity(&self) -> Result<Option<Identity>, String> {
        let (Some(certificate), Some(key)) = (&self.certificate, &self.private_key) else { return Ok(None) };
        opentag_tls::identity(certificate, key).map(Some)
    }

    /// The authorities of `ca_file`.
    pub fn authorities(&self) -> Result<Option<Vec<CertificateDer<'static>>>, String> {
        self.ca_file.as_deref().map(ca_file::certificates).transpose()
    }

    /// All of it for a client that is built on rustls.
    pub fn client_config(&self) -> Result<ClientConfig, String> {
        let provider = Arc::new(ring::default_provider());
        let builder = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?;
        let builder = if self.trust {
            builder.dangerous().with_custom_certificate_verifier(Arc::new(AnyServer(provider)))
        } else {
            builder.with_root_certificates(ca_file::roots(self.ca_file.as_deref())?)
        };
        match self.identity()? {
            Some((chain, key)) => builder.with_client_auth_cert(chain, key).map_err(|e| e.to_string()),
            None => Ok(builder.with_no_client_auth()),
        }
    }
}

/// A key as PEM text, for a client that does not take it in another form.
pub fn key_as_pem(key: &PrivateKeyDer<'_>) -> Result<String, String> {
    use base64::Engine as _;
    let kind = match key {
        PrivateKeyDer::Pkcs8(_) => "PRIVATE KEY",
        PrivateKeyDer::Pkcs1(_) => "RSA PRIVATE KEY",
        PrivateKeyDer::Sec1(_) => "EC PRIVATE KEY",
        _ => return Err("private_key: a key of this kind is not supported".into()),
    };
    let body = base64::engine::general_purpose::STANDARD.encode(key.secret_der());
    Ok(format!("-----BEGIN {kind}-----\n{body}\n-----END {kind}-----\n"))
}

/// An error of an encrypted connection with what a person can do about it, where the words of the TLS library do not say that.
/// `ended`: how the connection ended, when the operating system reported it.
pub fn explained(error: String, ended: Option<ErrorKind>) -> String {
    use ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset};
    let hint = if error.contains("UnknownIssuer") {
        "no authority that this connection trusts has signed the certificate of the server: name the file of the right one in ca_file"
    } else if error.contains("CertificateRequired") {
        "the server asks for a certificate of the client: set certificate and private_key"
    } else if ["UnknownCA", "BadCertificate", "CertificateUnknown", "CertificateExpired", "CertificateRevoked"]
        .iter()
        .any(|alert| error.contains(&format!("fatal alert: {alert}")))
    {
        "the server does not accept the certificate that this connection shows, or wants one"
    } else if matches!(ended, Some(BrokenPipe | ConnectionAborted | ConnectionReset)) {
        // the server says why, but what it said is lost when we were still sending
        "the server ended the connection: it may want a certificate of the client, or not accept the one that this connection shows"
    } else {
        return error;
    };
    format!("{error} ({hint})")
}

/// `trust_server_certificate`: whoever answers is the server. That it has the key of the certificate it shows is still
/// checked.
#[derive(Debug)]
struct AnyServer(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyServer {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
