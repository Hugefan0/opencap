//! `/api/v1/ws`: the live values over a WebSocket. What goes over it is in [`live`](crate::live); here is who may open it.
//!
//! The rules are those of every read, checked before the upgrade. A browser cannot send a header of its own with a WebSocket, so it
//! offers its session as a second subprotocol, `opentag.session.<session>`, next to `opentag.v1`. And it sends the `Origin` of its
//! page, which must be the API's own or one of `api.cors_origins` (D-067). The feed ends with the session, or with the account when
//! it was opened with HTTP Basic (RFC 0005 section 2).

use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::{Extension, Router};

use crate::answer::Problem;
use crate::auth::{is_our_origin, Client, Credentials};
use crate::guard::may_ask;
use crate::live;
use crate::state::App;

pub(crate) const PATH: &str = "/api/v1/ws";
const PROTOCOL: &str = "opentag.v1";
const SESSION_PREFIX: &str = "opentag.session.";
/// How a page offered its token before there were accounts.
const BEARER_PREFIX: &str = "opentag.bearer.";

pub(crate) fn routes() -> Router<App> {
    Router::new().route("/api/v1/ws", get(open))
}

async fn open(
    State(app): State<App>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, Problem> {
    if !is_our_origin(&headers, &app.cors_origins) {
        let text = "this Origin may not open the live feed";
        return Err(Problem::because(StatusCode::FORBIDDEN, "origin", text));
    }
    let who = app.auth.who_asks(credentials(&headers), &headers, true, &client, &app.audit).await?;
    may_ask(&Method::GET, PATH, &who)?;
    let not_one = "this is a WebSocket endpoint: send an Upgrade request";
    let upgrade = upgrade.map_err(|_| Problem::new(StatusCode::BAD_REQUEST, not_one))?;
    let hub = app.live.clone();
    let full = || {
        let text = format!("at most {} live connections", hub.max_connections());
        Problem::new(StatusCode::SERVICE_UNAVAILABLE, text)
    };
    let place = hub.place().ok_or_else(full)?;
    let (name, only) = (who.name().to_string(), who.role().sees_only());
    let ended = async move { app.auth.until_ended(who).await };
    Ok(upgrade
        .protocols([PROTOCOL])
        .max_message_size(live::MAX_MESSAGE)
        .max_frame_size(live::MAX_MESSAGE)
        .on_upgrade(move |socket| live::serve(hub, socket, name, only, ended, place)))
}

/// Those of the headers, unless a subprotocol has a session.
fn credentials(headers: &HeaderMap) -> Credentials {
    let sent = Credentials::of(headers);
    if matches!(sent, Credentials::Session(_)) {
        return sent;
    }
    let offered = headers.get(header::SEC_WEBSOCKET_PROTOCOL).and_then(|v| v.to_str().ok()).unwrap_or("");
    let offered = offered.split(',').map(str::trim);
    if let Some(session) = offered.clone().find_map(|protocol| protocol.strip_prefix(SESSION_PREFIX)) {
        return Credentials::Session(session.to_string());
    }
    if offered.into_iter().any(|protocol| protocol.starts_with(BEARER_PREFIX)) {
        return Credentials::Token;
    }
    sent
}

#[cfg(test)]
mod tests {
    use std::slice;

    use super::*;

    #[test]
    fn a_session_comes_out_of_the_subprotocol() {
        let of = |protocols: &str, more: &[(header::HeaderName, &str)]| {
            let mut headers = HeaderMap::new();
            headers.insert(header::SEC_WEBSOCKET_PROTOCOL, protocols.parse().unwrap());
            headers.extend(more.iter().map(|(name, value)| (name.clone(), value.parse().unwrap())));
            credentials(&headers)
        };
        let session = |secret: &str| Credentials::Session(secret.into());
        let proxy = (header::AUTHORIZATION, "Basic YTpi");
        assert!(of("opentag.v1, opentag.session.abc", &[]) == session("abc"));
        assert!(
            of("opentag.session.abc,opentag.v1", slice::from_ref(&proxy)) == session("abc"),
            "a proxy with a login"
        );
        assert!(of("opentag.v1, opentag.session.", slice::from_ref(&proxy)) == session(""), "one that no session is");
        let own = (header::HeaderName::from_static("x-opentag-session"), "own");
        assert!(of("opentag.v1, opentag.session.abc", &[own]) == session("own"));
        assert!(matches!(of("opentag.v1", slice::from_ref(&proxy)), Credentials::Basic { .. }));
        assert!(of("opentag.v1, opentag.bearer.dG9r", &[proxy]) == Credentials::Token, "a page of the old web UI");
        assert!(of("opentag.v1", &[]) == Credentials::Nothing);
    }
}
