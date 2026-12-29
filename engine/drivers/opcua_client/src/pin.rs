//! `server_certificate`: the one certificate the server must have (D-803).
//!
//! It takes the place of the folder `trusted/`: the driver compares what the server's GetEndpoints answers with it before a secure
//! channel is opened, and the stack compares it again when the session is made, where the server proves that it has the key.

use opcua::crypto::X509;
use opcua::types::{EndpointDescription, StatusCode};

const BEGIN: &str = "-----BEGIN CERTIFICATE-----";

/// The certificate in `path`, PEM or DER, whatever the name of the file ends in.
pub fn read(path: &str) -> Result<X509, String> {
    let fail = |why: &str| format!("server_certificate {path}: {why}");
    let bytes = std::fs::read(path).map_err(|e| fail(&e.to_string()))?;
    let text = std::str::from_utf8(&bytes).unwrap_or_default();
    let read = match text.matches(BEGIN).count() {
        0 => X509::from_der(&bytes),
        1 => X509::from_pem(&bytes[text.find(BEGIN).unwrap_or(0)..]),
        n => return Err(fail(&format!("it has {n} certificates; name a file with the server's own and no other"))),
    };
    read.map_err(|_| fail("not a certificate (PEM or DER)"))
}

fn same(a: &X509, b: &X509) -> bool {
    matches!((a.to_der(), b.to_der()), (Ok(a), Ok(b)) if a == b)
}

/// The endpoints that show the pinned certificate. None of those that `wanted` picks does: the reason, with both thumbprints.
pub fn endpoints(
    offered: Vec<EndpointDescription>,
    wanted: impl Fn(&EndpointDescription) -> bool,
    pinned: &X509,
    path: &str,
) -> Result<Vec<EndpointDescription>, String> {
    let mut shown = None;
    let mut left = Vec::new();
    for endpoint in offered {
        let certificate = X509::from_byte_string(&endpoint.server_certificate).ok();
        if certificate.as_ref().is_some_and(|c| same(c, pinned)) {
            left.push(endpoint);
        } else if wanted(&endpoint) {
            shown =
                Some(certificate.map_or_else(|| "none that can be read".into(), |c| c.thumbprint().as_hex_string()));
        }
    }
    match shown {
        Some(shown) if !left.iter().any(&wanted) => Err(format!(
            "the server shows another certificate than server_certificate pins: it shows {shown}, and {path} is {}. If the server got a \
             new certificate, put that into the file; if not, somebody else answers",
            pinned.thumbprint().as_hex_string()
        )),
        _ => Ok(left),
    }
}

/// What a refused certificate means when the server's is pinned.
pub fn refusal(status: StatusCode, path: &str) -> String {
    format!(
        "{status} (a certificate was refused: the server must have the one in {path}, and that must be in its time and have the host name and \
         the application URI of the server; if it is the server that refused this client's certificate, trust that certificate in the \
         server's own list)"
    )
}
