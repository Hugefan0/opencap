//! User authentication: the stack's default authenticator (users from the configuration, anonymous only on an
//! endpoint that lists it) wrapped to count and log every refusal (`opcua_auth_failures_total`, IF-07). The log
//! line names the user and the endpoint, never a password.

use std::collections::BTreeMap;

use async_trait::async_trait;
use opcua::crypto::Thumbprint;
use opcua::server::authenticator::{AuthManager, CoreServerPermissions, DefaultAuthenticator, Password, UserToken};
use opcua::server::{ServerEndpoint, ServerUserToken};
use opcua::types::{Error, UserTokenPolicy};
use tracing::{debug, warn};

use crate::status::OpcUaStatus;
use crate::trace;

pub struct Authenticator {
    inner: DefaultAuthenticator,
    status: OpcUaStatus,
}

impl Authenticator {
    pub fn new(users: BTreeMap<String, ServerUserToken>, status: OpcUaStatus) -> Self {
        Self { inner: DefaultAuthenticator::new(users), status }
    }

    /// Says to a running protocol trace who activates a session and with what result: the name, never a password.
    fn traced(who: &str, result: Result<(), &Error>) {
        if trace::global().active() {
            let status = result.map_or_else(|e| trace::shown(e.status()), |()| "Good".to_string());
            debug!(target: trace::TARGET, user = who, status = status.as_str(), "opcua_trace.login");
        }
    }

    fn refused(&self, what: &str, who: &str, endpoint: &ServerEndpoint) {
        self.status.auth_failed();
        warn!(identity = what, user = who, endpoint = %endpoint.path, "opcua_server.login_refused");
    }
}

#[async_trait]
impl AuthManager for Authenticator {
    async fn authenticate_anonymous_token(&self, endpoint: &ServerEndpoint) -> Result<(), Error> {
        let r = self.inner.authenticate_anonymous_token(endpoint).await;
        Self::traced("ANONYMOUS", r.as_ref().map(|_| ()));
        if r.is_err() {
            self.refused("anonymous", "", endpoint);
        }
        r
    }

    async fn authenticate_username_identity_token(
        &self,
        endpoint: &ServerEndpoint,
        username: &str,
        password: &Password,
    ) -> Result<UserToken, Error> {
        let r = self.inner.authenticate_username_identity_token(endpoint, username, password).await;
        Self::traced(username, r.as_ref().map(|_| ()));
        if r.is_err() {
            self.refused("username", username, endpoint);
        }
        r
    }

    async fn authenticate_x509_identity_token(
        &self,
        endpoint: &ServerEndpoint,
        signing_thumbprint: &Thumbprint,
    ) -> Result<UserToken, Error> {
        let r = self.inner.authenticate_x509_identity_token(endpoint, signing_thumbprint).await;
        Self::traced(r.as_ref().map_or("x509", |token| &token.0), r.as_ref().map(|_| ()));
        if r.is_err() {
            self.refused("x509", &signing_thumbprint.as_hex_string(), endpoint);
        }
        r
    }

    fn user_token_policies(&self, endpoint: &ServerEndpoint) -> Vec<UserTokenPolicy> {
        self.inner.user_token_policies(endpoint)
    }

    fn core_permissions(&self, token: &UserToken) -> CoreServerPermissions {
        self.inner.core_permissions(token)
    }
}
