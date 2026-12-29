//! One peer that is known by name: the other node of a redundant pair (D-807). An authority signs the certificates of many
//! computers, so "a certificate of this authority" says that somebody belongs to the plant and not that it is the peer. Here
//! both directions ask for the name: the side that connects as TLS always does, and the side that listens as well.

use std::sync::Arc;

use rustls::client::danger::HandshakeSignatureValid;
use rustls::client::verify_server_name;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::ParsedCertificate;
use rustls::{DigitallySignedStruct, DistinguishedName, Error, SignatureScheme};

use super::{check_key_is_private, Files, TlsAcceptor, TlsConnector};

/// The files of this side, and the name (or the address) that the certificate of the peer has as a *subject alternative
/// name*. The key has to be closed to the other users of the computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub files: Files,
    pub name: ServerName<'static>,
}

impl Peer {
    /// For the side that connects: `connect` it with [`Peer::name`].
    pub fn connector(&self) -> Result<TlsConnector, String> {
        check_key_is_private("private_key", &self.files.private_key)?;
        self.files.connector()
    }

    /// For the side that listens. It lets in the peer and nobody else.
    pub fn acceptor(&self) -> Result<TlsAcceptor, String> {
        check_key_is_private("private_key", &self.files.private_key)?;
        let name = self.name.clone();
        self.files.acceptor_with(|of_the_authority| Arc::new(Named { of_the_authority, name }))
    }
}

/// A client whose certificate the authority signed and has the name.
#[derive(Debug)]
struct Named {
    of_the_authority: Arc<dyn ClientCertVerifier>,
    name: ServerName<'static>,
}

impl ClientCertVerifier for Named {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.of_the_authority.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        let verified = self.of_the_authority.verify_client_cert(end_entity, intermediates, now)?;
        verify_server_name(&ParsedCertificate::try_from(end_entity)?, &self.name)?;
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.of_the_authority.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.of_the_authority.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.of_the_authority.supported_verify_schemes()
    }
}
