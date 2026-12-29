//! The HTTP sink (RFC 0006 §6): a request per message to the connection's `base_url` and the rendered path.
//!
//! The certificates that a connection names are read when its client is made, and again after a request that did not go
//! through: a renewed file is used without a restart, and one that cannot be used lets the messages wait (D-800).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use opentag_core::config::streams::{http_header_reserved, HttpAuth, HttpConnection, HttpSink, SinkSpec};
use opentag_core::sync::lock;
use opentag_shared::https;
use tracing::warn;
use ureq::tls::{Certificate, ClientCert, PrivateKey, RootCerts, TlsConfig};

use super::tls::{explained, key_as_pem, Tls};
use super::{millis, no_answer, Secrets};
use crate::streams::out::{Item, SendError, Sender};

pub struct HttpSender {
    cfg: HttpConnection,
    /// `base_url` without a `/` at its end.
    base: String,
    /// The client with the connections that it keeps open; `None` until it is needed.
    agent: Mutex<Option<ureq::Agent>>,
    secrets: Secrets,
}

impl HttpSender {
    pub fn new(cfg: &HttpConnection, secrets: Secrets) -> HttpSender {
        let base = cfg.base_url.trim_end_matches('/').to_string();
        HttpSender { base, cfg: cfg.clone(), agent: Mutex::default(), secrets }
    }

    fn agent(&self) -> Result<ureq::Agent, String> {
        let mut kept = lock(&self.agent);
        if kept.is_none() {
            *kept = Some(agent(&self.cfg, millis(self.cfg.timeout_ms))?);
        }
        Ok(kept.clone().expect("it was made"))
    }

    /// The next request reads the files of the connection again: one of them can be the reason that this one failed.
    fn read_files_again(&self) {
        if self.cfg.ca_file.is_some() || self.cfg.certificate.is_some() {
            *lock(&self.agent) = None;
        }
    }

    fn explained(&self, e: &ureq::Error) -> String {
        let ended = match e {
            ureq::Error::Io(e) if self.cfg.encrypted() => Some(e.kind()),
            _ => None,
        };
        explained(e.to_string(), ended)
    }

    fn authorization(&self) -> Result<Option<String>, String> {
        Ok(match self.cfg.auth {
            HttpAuth::None => None,
            HttpAuth::BearerEnv => Some(format!("Bearer {}", self.secrets.required(&self.cfg.token_env)?)),
            HttpAuth::BasicEnv => {
                let user = self.cfg.username.as_deref().unwrap_or_default();
                let pair = format!("{user}:{}", self.secrets.required(&self.cfg.password_env)?);
                Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(pair)))
            }
        })
    }
}

/// A client that waits for a whole answer as long as `limit`.
fn agent(cfg: &HttpConnection, limit: Duration) -> Result<ureq::Agent, String> {
    let tls = Tls {
        ca_file: cfg.ca_file.clone(),
        trust: cfg.trust_server_certificate,
        certificate: cfg.certificate.clone(),
        private_key: cfg.private_key.clone(),
    };
    if !cfg.encrypted() {
        return Ok(https::agent_with(limit, TlsConfig::default()));
    }
    let owned = |c: &rustls::pki_types::CertificateDer<'_>| Certificate::from_der(c).to_owned();
    let mut config = TlsConfig::builder();
    config = match tls.authorities()? {
        Some(authorities) => config.root_certs(RootCerts::Specific(Arc::new(authorities.iter().map(owned).collect()))),
        None if tls.trust => config.disable_verification(true),
        None => config.root_certs(https::system_roots(|errors| warn!(errors, "stream.no_system_roots"))),
    };
    if let Some((chain, key)) = tls.identity()? {
        let key = PrivateKey::from_pem(key_as_pem(&key)?.as_bytes())
            .map_err(|_| "private_key: the key cannot be used".to_string())?;
        config =
            config.client_cert(Some(ClientCert::new_with_certs(&chain.iter().map(owned).collect::<Vec<_>>(), key)));
    }
    Ok(https::agent_with(limit, config.build()))
}

/// nginx answers a client whose certificate is missing or has run out with a 400, the status of a bad message. It is known by
/// the page that comes with it.
fn wants_a_certificate(answer: &mut ureq::http::Response<ureq::Body>) -> bool {
    const PAGES: [&str; 2] =
        ["<title>400 The SSL certificate error</title>", "<title>400 No required SSL certificate was sent</title>"];
    answer.status() == 400 && {
        let page = answer.body_mut().with_config().limit(16 * 1024).read_to_string().unwrap_or_default();
        PAGES.iter().any(|title| page.contains(title))
    }
}

const WANTS_A_CERTIFICATE: &str =
    "HTTP 400: the web server does not accept the certificate that this connection shows, or wants one";

/// What an answer means (RFC 0006 §6): 2xx accepted; 401, 403, 408, 425, 429 and 5xx wait (a wrong token or a busy
/// service is not the message's fault); any other 4xx and a redirect reject the message for good.
fn classify(status: u16) -> Result<(), SendError> {
    match status {
        200..=299 => Ok(()),
        401 | 403 | 408 | 425 | 429 | 500..=599 => Err(SendError::Retry(format!("HTTP {status}"))),
        300..=399 => Err(SendError::Declined(format!("HTTP {status}: redirects are not followed"))),
        _ => Err(SendError::Declined(format!("HTTP {status}"))),
    }
}

impl Sender for HttpSender {
    fn send(&self, item: &Item, sink: &SinkSpec) -> Result<(), SendError> {
        let SinkSpec::Http(HttpSink { method, headers, .. }) = sink else { return Err(item.orphaned()) };
        let url = format!("{}/{}", self.base, item.target.trim_start_matches('/'));
        let mut request = ureq::http::Request::builder().method(method.as_str()).uri(&url);
        // the stream's own and the message's headers never replace what the connection and the engine set (a shape
        // that returns an Authorization header must not add a second one)
        let content_type = item.env.content_type.as_ref();
        for (name, value) in headers.iter().chain(item.env.headers.iter().map(|(k, v)| (k, v))) {
            let ours = content_type.is_some() && name.eq_ignore_ascii_case("content-type");
            if !ours && !http_header_reserved(name) {
                request = request.header(name, value);
            }
        }
        if let Some(content_type) = content_type {
            request = request.header("Content-Type", content_type);
        }
        request = request.header("Idempotency-Key", &item.key);
        if let Some(authorization) = self.authorization().map_err(SendError::Retry)? {
            request = request.header("Authorization", authorization);
        }
        let request = request
            .body(item.payload.clone())
            .map_err(|e| SendError::Reject(format!("not a valid request ({url}): {e}")))?;
        match self.agent().map_err(SendError::Retry)?.run(request) {
            Ok(mut answer) => {
                if self.cfg.encrypted() && wants_a_certificate(&mut answer) {
                    self.read_files_again();
                    return Err(SendError::Retry(WANTS_A_CERTIFICATE.into()));
                }
                classify(answer.status().as_u16())
            }
            Err(e) => {
                self.read_files_again();
                Err(SendError::Retry(self.explained(&e)))
            }
        }
    }

    /// Asks the base address with HEAD, which changes nothing. Whatever comes back, there is a server.
    fn probe(&self, limit: Duration) -> Result<String, String> {
        let mut request = ureq::http::Request::head(&self.cfg.base_url);
        let authorization = self.authorization()?;
        let logs_in = authorization.is_some();
        if let Some(authorization) = authorization {
            request = request.header("Authorization", authorization);
        }
        let request = request.body(()).map_err(|e| format!("not a valid request: {e}"))?;
        let agent = agent(&self.cfg, limit)?;
        let status = match agent.run(request) {
            Ok(answer) => answer.status().as_u16(),
            Err(ureq::Error::Timeout(_)) => return Err(no_answer(limit)),
            Err(e) => return Err(self.explained(&e)),
        };
        // an answer to HEAD has no text, and that is what tells this 400 from another
        if status == 400 && self.cfg.encrypted() {
            if let Ok(mut answer) = agent.get(&self.cfg.base_url).call() {
                if wants_a_certificate(&mut answer) {
                    return Err(WANTS_A_CERTIFICATE.into());
                }
            }
        }
        match status {
            401 | 403 if logs_in => Err(format!("the server is there and refuses the login (HTTP {status})")),
            401 | 403 => Err(format!("the server is there and wants a login (HTTP {status})")),
            300..=399 => Ok(format!(
                "the server answers with a redirect (HTTP {status}); a stream does not follow one: use the address it leads to"
            )),
            500..=599 => Ok(format!("the server is there and reports an error of its own (HTTP {status})")),
            _ => Ok(format!("the server answers (HTTP {status})")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;
    use crate::streams::out::Envelope;
    use crate::streams::samples::{read, Drain};

    /// A web server on a loopback port: answers each request with the next status of `statuses` (the last one
    /// repeats) and records `METHOD path | headers | body`.
    fn server(statuses: Vec<u16>) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for (n, c) in l.incoming().enumerate() {
                let Ok(mut c) = c else { break };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head_end, want) = loop {
                    let k = c.read(&mut chunk).unwrap_or(0);
                    if k == 0 {
                        break (buf.len(), 0);
                    }
                    buf.extend_from_slice(&chunk[..k]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| {
                                l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        break (i + 4, len);
                    }
                };
                while buf.len() < head_end + want {
                    let k = c.read(&mut chunk).unwrap_or(0);
                    if k == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..k]);
                }
                let text = String::from_utf8_lossy(&buf).into_owned();
                let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
                let mut lines = head.lines();
                let first = lines.next().unwrap_or("");
                let req = first.split(' ').take(2).collect::<Vec<_>>().join(" ");
                let hs: Vec<String> = lines.map(str::to_string).collect();
                log.lock().unwrap().push(format!("{req} | {} | {body}", hs.join(";")));
                let status = statuses[n.min(statuses.len() - 1)];
                let _ = c.write_all(
                    format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes(),
                );
            }
        });
        (format!("http://{addr}/api/"), seen)
    }

    fn sender(base: &str) -> HttpSender {
        with(json!({"base_url": base, "timeout_ms": 1000}))
    }

    fn with(connection: serde_json::Value) -> HttpSender {
        let secrets = Secrets::of([("ERP_TOKEN".to_string(), "s3cret".to_string())].into());
        HttpSender::new(&read(connection), secrets)
    }

    fn sink() -> SinkSpec {
        read(json!({"type": "http", "connection": "erp", "path": "p"}))
    }

    #[test]
    fn answers_are_judged_as_the_rfc_says() {
        for ok in [200, 201, 204, 299] {
            assert!(classify(ok).is_ok());
        }
        for retry in [401, 403, 408, 425, 429, 500, 502, 503] {
            assert!(matches!(classify(retry), Err(SendError::Retry(_))), "{retry}");
        }
        for reject in [301, 302, 400, 404, 409, 413, 422] {
            assert!(matches!(classify(reject), Err(SendError::Declined(_))), "{reject}");
        }
    }

    #[tokio::test]
    async fn http_waits_on_a_5xx_rejects_a_4xx_and_keeps_the_order() {
        let (base, seen) = server(vec![503, 503, 200, 422, 200]);
        let sink =
            json!({"type": "http", "connection": "erp", "path": "v1/in", "method": "PUT", "headers": {"X-Site": "a"}});
        let d = Drain::new("http", sink);
        let env = Envelope { content_type: Some("application/json".into()), ..Item::sample("", b"").env };
        for i in 0..3 {
            d.out.put("v1/in?n=1", &env, format!("{{\"i\":{i}}}").as_bytes()).unwrap();
        }
        d.empty(Arc::new(sender(&base))).await;
        let seen = seen.lock().unwrap().clone();
        // message 0: 503, 503, then 200; message 1: 422 (rejected, not retried); message 2: 200
        assert_eq!(seen.len(), 5, "{seen:#?}");
        assert!(seen[0].starts_with("PUT /api/v1/in?n=1 |"), "{}", seen[0]);
        let low = seen[0].to_lowercase();
        assert!(low.contains("x-site: a") && low.contains("content-type: application/json"), "{low}");
        assert!(low.contains("idempotency-key: s:inst:"), "{low}");
        assert!(
            seen[0].ends_with("| {\"i\":0}") && seen[3].ends_with("| {\"i\":1}") && seen[4].ends_with("| {\"i\":2}"),
            "{seen:#?}"
        );
        assert_eq!(d.out.delivered(), 2);
        assert_eq!(d.stats.rejected.load(Ordering::Relaxed), 1);
        assert_eq!(d.dead.count("s"), 1);
        assert!(d.dead.list("s", 5)[0]["reason"].as_str().unwrap().contains("422"));
        assert_eq!(d.out.connected(), Some(true));
    }

    #[tokio::test]
    async fn an_answer_of_no_for_good_proves_the_connection_works() {
        // the service is down (503), then comes back answering 422 to the only message
        let (base, _seen) = server(vec![503, 422]);
        let d = Drain::new("http", json!({"type": "http", "connection": "erp", "path": "p"}));
        d.queue(&["x"]);
        d.empty(Arc::new(sender(&base))).await;
        assert_eq!(d.dead.count("s"), 1);
        assert_eq!((d.out.connected(), d.out.last_error()), (Some(true), None));
    }

    #[test]
    fn a_connection_refused_is_a_retry() {
        let sender = sender("http://127.0.0.1:1");
        assert!(matches!(sender.send(&Item::sample("p", b"x"), &sink()), Err(SendError::Retry(_))));
    }

    #[test]
    fn bearer_and_basic_auth_come_from_the_variable_never_the_config() {
        let (base, seen) = server(vec![200]);
        let bearer = |variable: &str| {
            with(json!({"base_url": base, "auth": "bearer_env", "token_env": variable}))
                .send(&Item::sample("p", b"x"), &sink())
        };
        let e = bearer("OTHER_TOKEN").unwrap_err();
        assert!(matches!(&e, SendError::Retry(m) if m.contains("OTHER_TOKEN is not set")), "{e:?}");
        assert!(seen.lock().unwrap().is_empty(), "nothing was sent without the token");
        bearer("ERP_TOKEN").unwrap();
        assert!(seen.lock().unwrap()[0].to_lowercase().contains("authorization: bearer s3cret"));
        let basic = json!({"base_url": base, "auth": "basic_env", "username": "u",
                           "password_env": "ERP_TOKEN"});
        with(basic).send(&Item::sample("p", b"x"), &sink()).unwrap();
        assert!(seen.lock().unwrap()[1].contains("Basic dTpzM2NyZXQ="), "u:s3cret");
    }

    #[test]
    fn a_server_is_tried_with_a_harmless_method_and_any_answer_will_do_but_a_refused_login() {
        let (base, seen) = server(vec![204, 404, 405, 503, 302, 401, 403]);
        let limit = Duration::from_secs(5);
        for (status, says) in [(204, "answers"), (404, "answers"), (405, "answers"), (503, "error"), (302, "redirect")]
        {
            let found = sender(&base).probe(limit).unwrap();
            assert!(found.contains(says) && found.contains(&format!("HTTP {status}")), "{found}");
        }
        assert!(sender(&base).probe(limit).unwrap_err().contains("wants a login (HTTP 401)"));
        let secrets = Secrets::of([("T".to_string(), "s3cret".to_string())].into());
        let cfg = read(json!({"base_url": base, "auth": "bearer_env", "token_env": "T"}));
        let refused = HttpSender::new(&cfg, secrets).probe(limit).unwrap_err();
        assert!(refused.contains("refuses the login (HTTP 403)"), "{refused}");
        let seen = seen.lock().unwrap();
        assert!(seen.iter().all(|asked| asked.starts_with("HEAD /api/ |") && asked.ends_with("| ")), "{seen:#?}");
        assert!(seen[6].to_lowercase().contains("authorization: bearer s3cret"));
    }

    #[test]
    fn a_header_from_a_message_cannot_add_a_second_authorization_or_key() {
        let (base, seen) = server(vec![200]);
        let mut item = Item::sample("p", b"x");
        item.env.content_type = Some("text/plain".into());
        item.env.headers = [
            ("Authorization", "Bearer forged"),
            ("idempotency-key", "forged"),
            ("Content-Type", "text/forged"),
            ("X-Ok", "1"),
        ]
        .map(|(k, v)| (k.into(), v.into()))
        .into();
        let bearer = json!({"base_url": base, "auth": "bearer_env", "token_env": "ERP_TOKEN"});
        with(bearer).send(&item, &sink()).unwrap();
        let low = seen.lock().unwrap()[0].to_lowercase();
        assert_eq!(low.matches("authorization:").count(), 1, "{low}");
        assert!(low.contains("authorization: bearer s3cret") && low.contains("idempotency-key: s:node:7"), "{low}");
        assert!(
            low.contains("content-type: text/plain") && !low.contains("forged") && low.contains("x-ok: 1"),
            "{low}"
        );
    }
}
