//! TLS for protocols in which both sides show a certificate, as IEC 62351-3 asks of IEC 60870-5-104 (D-772): TLS 1.2 and
//! 1.3 with rustls, which has no renegotiation, no compression and no weak cipher that could be switched on by mistake.
//!
//! The settings name files. What is in them is read when a connection is made, so a renewed certificate needs no restart, and
//! it is in no setting, no export and no message.

mod files;
mod peer;

use std::sync::Arc;

use rustls::client::WebPkiServerVerifier;
use rustls::crypto::ring::default_provider;
use rustls::server::danger::ClientCertVerifier;
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig};

pub use files::{certificates, check_key_is_private, identity, private_key, secret_text, Identity};
pub use peer::Peer;
pub use rustls::pki_types::ServerName;
pub use tokio_rustls::{TlsAcceptor, TlsConnector};

/// The three files of one side. All of them are needed: neither side talks to one that shows no certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    /// The authorities that sign the certificate of the other side, and nobody else: not those of the operating system.
    pub ca_file: String,
    /// The certificate of this side, followed by the ones between it and the authority.
    pub certificate: String,
    pub private_key: String,
}

impl Files {
    fn roots(&self) -> Result<Arc<RootCertStore>, String> {
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(certificates("ca_file", &self.ca_file)?);
        Ok(Arc::new(roots))
    }

    fn unusable(&self, e: &rustls::Error) -> String {
        format!("certificate {} with private_key {}: {e}", self.certificate, self.private_key)
    }

    /// For the side that connects.
    pub fn connector(&self) -> Result<TlsConnector, String> {
        let provider = Arc::new(default_provider());
        let verifier = WebPkiServerVerifier::builder_with_provider(self.roots()?, provider.clone())
            .build()
            .map_err(|e| format!("ca_file {}: {e}", self.ca_file))?;
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_webpki_verifier(verifier)
            .with_client_auth_cert(
                certificates("certificate", &self.certificate)?,
                private_key("private_key", &self.private_key)?,
            )
            .map_err(|e| self.unusable(&e))?;
        Ok(TlsConnector::from(Arc::new(config)))
    }

    /// For the side that listens. A client without a certificate of `ca_file` is refused.
    pub fn acceptor(&self) -> Result<TlsAcceptor, String> {
        self.acceptor_with(|verifier| verifier)
    }

    /// The same, where `stricter` may ask more of a client than a certificate of `ca_file`.
    fn acceptor_with(
        &self,
        stricter: impl FnOnce(Arc<dyn ClientCertVerifier>) -> Arc<dyn ClientCertVerifier>,
    ) -> Result<TlsAcceptor, String> {
        let provider = Arc::new(default_provider());
        let verifier = WebPkiClientVerifier::builder_with_provider(self.roots()?, provider.clone())
            .build()
            .map_err(|e| format!("ca_file {}: {e}", self.ca_file))?;
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_client_cert_verifier(stricter(verifier))
            .with_single_cert(
                certificates("certificate", &self.certificate)?,
                private_key("private_key", &self.private_key)?,
            )
            .map_err(|e| self.unusable(&e))?;
        Ok(TlsAcceptor::from(Arc::new(config)))
    }
}

/// `make` on a thread that may wait: a file can be on a share whose server is away. `files` are [`Files`] or a [`Peer`].
pub async fn read_files<F: Clone + Send + 'static, T: Send + 'static>(
    files: &F,
    make: fn(&F) -> Result<T, String>,
) -> Result<T, String> {
    let files = files.clone();
    tokio::task::spawn_blocking(move || make(&files)).await.map_err(|e| e.to_string())?
}
