//! An empty stand-in for the `webpki-roots` crate (see `README.md` next to this crate, D-602).
//!
//! The real crate is the Mozilla list of certificate authorities, published under `CDLA-Permissive-2.0`, which the project's
//! licence policy (ADR-0007, `engine/deny.toml`) has not accepted. `mysql_async`'s only rustls feature depends on it, to build
//! the default root store of its TLS connector. The engine never uses that default: `streams_mysql` always sets
//! `disable_built_in_roots(true)` and gives the connector the operating system's trust store (`rustls-native-certs`) or the
//! connection's `ca_file`. This list is therefore empty, and it must stay empty: a crate that took trust anchors from
//! here would trust no server at all, which is the safe failure.

use rustls_pki_types::TrustAnchor;

/// No trust anchors. The real crate's constant of the same name has the roots of the Mozilla CA programme.
pub const TLS_SERVER_ROOTS: &[TrustAnchor<'static>] = &[];
