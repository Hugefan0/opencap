//! User authentication: the stack's default authenticator (users from the configuration, anonymous only on an
//! endpoint that lists it) wrapped to count and log every refusal (`opcua_auth_failures_total`, IF-07). The log
//! line names the user and the endpoint, never a password.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use opcua::crypto::Thumbprint;
use opcua::server::address_space::AccessLevel;
use opcua::server::authenticator::{AuthManager, CoreServerPermissions, DefaultAuthenticator, Password, UserToken};
use opcua::server::{ServerEndpoint, ServerUserToken};
use opcua::types::{Error, NodeId, UserTokenPolicy};
use tracing::{debug, warn};

use crate::clientwrite::{user_id, ClientWrites};
use crate::status::OpcUaStatus;
use crate::trace;

pub struct Authenticator {
    inner: DefaultAuthenticator,
    status: OpcUaStatus,
    /// Who may write (`None`: nobody, the server is read-only).
    writes: Option<Arc<ClientWrites>>,
}

impl Authenticator {
    pub(crate) fn new(
        users: BTreeMap<String, ServerUserToken>,
        status: OpcUaStatus,
        writes: Option<Arc<ClientWrites>>,
    ) -> Self {
        Self { inner: DefaultAuthenticator::new(users), status, writes }
    }

    /// The token with which the session goes on: it says as well whether a user who may write is connected securely enough to.
    fn activated(&self, endpoint: &ServerEndpoint, token: UserToken) -> UserToken {
        match &self.writes {
            Some(writes) => writes.token(token, endpoint.message_security_mode()),
            None => token,
        }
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
        r.map(|token| self.activated(endpoint, token))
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
        r.map(|token| self.activated(endpoint, token))
    }

    fn user_token_policies(&self, endpoint: &ServerEndpoint) -> Vec<UserTokenPolicy> {
        self.inner.user_token_policies(endpoint)
    }

    fn effective_user_access_level(&self, token: &UserToken, level: AccessLevel, node: &NodeId) -> AccessLevel {
        match &self.writes {
            Some(writes) => writes.level(token, level, node),
            None => level,
        }
    }

    fn core_permissions(&self, token: &UserToken) -> CoreServerPermissions {
        self.inner.core_permissions(&UserToken(user_id(token).to_string()))
    }
}
