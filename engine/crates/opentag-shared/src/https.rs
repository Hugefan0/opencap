//! An HTTP client that trusts whom the computer trusts. Behind the feature `https`.

use std::sync::Arc;
use std::time::Duration;

use ureq::tls::{Certificate, RootCerts, TlsConfig};
pub use ureq::Agent;

/// A client for the server at `base_url`, which has `limit` for a whole answer. Every status is an answer and no error, and a
/// redirect is one too: it would lead away from the server that was meant, with the token of the request.
///
/// The certificates come from the trust store of the operating system, so that a private CA works here as it does in the
/// browser. `none` is called when there are none in it, with the number of errors there were: then no `https://` address
/// works.
pub fn agent(base_url: &str, limit: Duration, none: impl FnOnce(usize)) -> Agent {
    // reading the trust store takes some milliseconds
    let encrypted = base_url.starts_with("https://");
    let tls =
        if encrypted { TlsConfig::builder().root_certs(system_roots(none)).build() } else { TlsConfig::default() };
    agent_with(limit, tls)
}

/// [`agent`] for a server that is trusted for another reason, or that wants a certificate from the client.
pub fn agent_with(limit: Duration, tls: TlsConfig) -> Agent {
    let _ = rustls::crypto::ring::default_provider().install_default(); // fails when the program has one, which is as good
    let config = Agent::config_builder().timeout_global(Some(limit)).http_status_as_error(false).max_redirects(0);
    config.tls_config(tls).build().into()
}

/// The authorities that the operating system trusts; `none` as for [`agent`].
pub fn system_roots(none: impl FnOnce(usize)) -> RootCerts {
    let roots = rustls_native_certs::load_native_certs();
    if roots.certs.is_empty() {
        none(roots.errors.len());
    }
    let certs: Vec<_> = roots.certs.iter().map(|c| Certificate::from_der(c.as_ref()).to_owned()).collect();
    RootCerts::Specific(Arc::new(certs))
}
