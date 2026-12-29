//! Certificates for a test: an authority and what it signs, made while the test runs, in a folder that goes with it. Nothing
//! here is ever kept, and no key is in the repository.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rcgen::{
    date_time_ymd, BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig, SupportedProtocolVersion};

/// A certificate and its key as files.
#[derive(Debug, Clone)]
pub struct Signed {
    pub certificate: String,
    pub private_key: String,
}

/// An authority of its own. Two of them do not know each other.
pub struct Authority {
    dir: PathBuf,
    issuer: Issuer<'static, KeyPair>,
    pub ca_file: String,
}

impl Drop for Authority {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Authority {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("opentag-test-pki-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a folder for the certificates of the test");
        let mut params = CertificateParams::default();
        params.distinguished_name.push(DnType::CommonName, format!("OpenTag test authority {n}"));
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let key = KeyPair::generate().expect("a key");
        let cert = params.self_signed(&key).expect("a certificate");
        let ca_file = dir.join("ca.pem");
        std::fs::write(&ca_file, cert.pem()).expect("ca.pem");
        Self { ca_file: ca_file.display().to_string(), dir, issuer: Issuer::new(params, key) }
    }

    /// A certificate for `127.0.0.1` and `localhost`, good for either side of a connection. `name` is its common name and
    /// that of the files.
    pub fn sign(&self, name: &str) -> Signed {
        self.sign_for(name, &["127.0.0.1", "localhost"])
    }

    /// A certificate for the `hosts`.
    pub fn sign_for(&self, name: &str, hosts: &[&str]) -> Signed {
        self.sign_with(name, hosts, |_| ())
    }

    /// A certificate for the `hosts` that was good until some years ago.
    pub fn sign_expired(&self, name: &str, hosts: &[&str]) -> Signed {
        self.sign_with(name, hosts, |params| {
            (params.not_before, params.not_after) = (date_time_ymd(2020, 1, 1), date_time_ymd(2021, 1, 1));
        })
    }

    fn sign_with(&self, name: &str, hosts: &[&str], change: impl FnOnce(&mut CertificateParams)) -> Signed {
        let hosts: Vec<String> = hosts.iter().map(|h| h.to_string()).collect();
        let mut params = CertificateParams::new(hosts).expect("names of hosts");
        params.distinguished_name.push(DnType::CommonName, name);
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth];
        params.use_authority_key_identifier_extension = true;
        change(&mut params);
        let key = KeyPair::generate().expect("a key");
        let cert = params.signed_by(&key, &self.issuer).expect("a certificate");
        let write = |ending: &str, text: String| {
            let path = self.dir.join(format!("{name}.{ending}"));
            std::fs::write(&path, text).expect("a file of the certificate");
            path.display().to_string()
        };
        let private_key = write("key", key.serialize_pem());
        // as an administrator would keep it: some users of the files want it that way
        #[cfg(unix)]
        std::fs::set_permissions(&private_key, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .expect("a private key");
        Signed { certificate: write("pem", cert.pem()), private_key }
    }

    /// The settings of a simulated device that shows `own` and wants a certificate of this authority, with one version of TLS.
    /// Made here and not with `opentag-tls`, so that a mistake there cannot cancel itself out.
    pub fn server(&self, own: &Signed, version: &'static SupportedProtocolVersion) -> Arc<ServerConfig> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from_pem_file(&self.ca_file).expect("ca.pem")).expect("an authority");
        let clients = WebPkiClientVerifier::builder_with_provider(roots.into(), provider.clone());
        let config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[version])
            .expect("a version of TLS")
            .with_client_cert_verifier(clients.build().expect("a verifier"))
            .with_single_cert(
                vec![CertificateDer::from_pem_file(&own.certificate).expect("a certificate")],
                PrivateKeyDer::from_pem_file(&own.private_key).expect("a key"),
            )
            .expect("a certificate with its key");
        Arc::new(config)
    }

    /// The settings of a server that shows `own` and asks nobody for a certificate, with every version of TLS there is.
    pub fn open_server(own: &Signed) -> Arc<ServerConfig> {
        let config = ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("the versions of TLS")
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from_pem_file(&own.certificate).expect("a certificate")],
                PrivateKeyDer::from_pem_file(&own.private_key).expect("a key"),
            );
        Arc::new(config.expect("a certificate with its key"))
    }

    /// The settings of a client of the same kind; without `own` it shows no certificate.
    pub fn client(&self, own: Option<&Signed>, version: &'static SupportedProtocolVersion) -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from_pem_file(&self.ca_file).expect("ca.pem")).expect("an authority");
        let config = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[version])
            .expect("a version of TLS")
            .with_root_certificates(roots);
        let Some(own) = own else { return Arc::new(config.with_no_client_auth()) };
        let config = config.with_client_auth_cert(
            vec![CertificateDer::from_pem_file(&own.certificate).expect("a certificate")],
            PrivateKeyDer::from_pem_file(&own.private_key).expect("a key"),
        );
        Arc::new(config.expect("a certificate with its key"))
    }
}

impl Default for Authority {
    fn default() -> Self {
        Self::new()
    }
}
