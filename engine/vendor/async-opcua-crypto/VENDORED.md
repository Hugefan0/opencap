# Vendored async-opcua-crypto

- Upstream: https://github.com/freeopcua/async-opcua, crate `async-opcua-crypto` 0.19.0 from crates.io (commit 9ad28fc), licence
  MPL-2.0 (`LICENSE.MPL`). The changed file stays under it.
- Copied: `src` without `src/tests` and without the two lines of `src/lib.rs` that name them. `Cargo.toml` is written new with the same dependencies.
- **Changes to the sources** (D-803), each marked with `OpenTag:`, all in `src/certificate_store.rs`:
  - `CertificateStore::set_own_private_key`: a private key from memory. Upstream 0.19 reads the key from a file at every connect,
    so a key that is kept encrypted would have to be written to the disk without its password.
  - `CertificateStore::set_pinned_cert`: one certificate that the other end must have, instead of the folder `trusted/`. The checks of
    the certificate itself moved into a function of their own (`validate_contents`), so both ways use them.
- **To be removed** with the update to async-opcua 0.20, which has both (`set_own_key_pair`, `CertificateValidator`).
- `cargo deny` does not match security advisories against a crate from a path: look at https://rustsec.org for `async-opcua-crypto`
  when the dependencies are updated.
- To see the change: `git log -p -- engine/vendor/async-opcua-crypto/src`; the first commit has the sources as published.
