//! A name and a password: is it right, and may it be looked at (RFC 0005 section 2)?

use std::sync::Arc;

use axum::http::StatusCode;
use opentag_core::accounts::Account;
#[cfg(feature = "writes")]
use opentag_core::accounts::Refused;
use opentag_core::config::audit::AuditLog;

use super::problems::{too_many_at_once, try_later, unauthorized};
use super::{Auth, Client, Who};
use crate::answer::Problem;
use crate::work::hashing;

/// How somebody signs in, as the audit log has it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum How {
    Login,
    Basic,
}

impl Auth {
    /// The account of a request with HTTP Basic. A pair that was right a moment ago costs nothing.
    pub(super) async fn basic(
        self: &Arc<Self>,
        name: String,
        password: String,
        client: &Client,
        audit: &Arc<AuditLog>,
    ) -> Result<Account, Problem> {
        let known = || self.remembered.find(&name, &password).filter(|account| self.accounts.is_current(account));
        if let Some(account) = known() {
            return Ok(account);
        }
        let _one = self.one_basic.lock().await;
        if let Some(account) = known() {
            return Ok(account);
        }
        self.check(name, password, How::Basic, client, audit).await
    }

    /// `POST /api/v1/login`: the secret of a new session, and whose it is.
    pub(crate) async fn sign_in(
        self: &Arc<Self>,
        name: String,
        password: String,
        client: &Client,
        audit: &Arc<AuditLog>,
    ) -> Result<(String, Account), Problem> {
        let _turn = self.throttle.turn(client.address, &name).await.ok_or_else(too_many_at_once)?;
        let account = self.check(name, password, How::Login, client, audit).await?;
        Ok((self.begin_session(&account)?, account))
    }

    /// The first account has just been made, and whoever made it is signed in. This waits for the disk.
    pub(crate) fn sign_in_first(
        &self,
        account: &Account,
        client: &Client,
        audit: &AuditLog,
    ) -> Result<String, Problem> {
        self.told.right(account, client, How::Login.name(), audit);
        self.begin_session(account)
    }

    pub(crate) fn sign_out(&self, who: &Who) {
        if let Who::Session { key, .. } = who {
            self.sessions.end(key);
            self.changes.send_replace(());
        }
    }

    fn begin_session(&self, account: &Account) -> Result<String, Problem> {
        self.sessions.begin(account.clone()).map_err(|e| {
            let text = format!("the system has no random numbers for a session: {e}");
            Problem::new(StatusCode::INTERNAL_SERVER_ERROR, text)
        })
    }

    /// The account of this name and password: 401 when it is wrong, 429 when it is not looked at. What follows from it is done also
    /// when nobody waits for the answer any more.
    async fn check(
        self: &Arc<Self>,
        name: String,
        password: String,
        how: How,
        client: &Client,
        audit: &Arc<AuditLog>,
    ) -> Result<Account, Problem> {
        let tried = self.throttle.begin(client.address, &name).map_err(try_later)?;
        let (auth, client, audit) = (self.clone(), *client, audit.clone());
        let found = hashing("the sign-in", move || {
            let found = auth.accounts.check(&name, &password);
            match &found {
                Some(account) => {
                    auth.throttle.was_right(&tried);
                    if how == How::Basic {
                        auth.remembered.remember(&name, &password, account.clone());
                    }
                    auth.told.right(account, &client, how.name(), &audit);
                }
                None => auth.told.wrong(auth.accounts.find(&name).as_ref(), &client),
            }
            found
        });
        found.await?.ok_or_else(|| unauthorized("wrong_password", "the user name or the password is wrong"))
    }
}

impl Auth {
    /// Whoever is signed in types the password once more, for what a screen that was left open must not allow. A wrong one is a wrong
    /// try like any other.
    #[cfg(feature = "writes")]
    pub(crate) async fn asks_again(
        self: &Arc<Self>,
        who: &Who,
        password: String,
        client: &Client,
    ) -> Result<(), Problem> {
        let account = who.account().cloned().ok_or(Refused::OwnAccount)?;
        let tried = self.throttle.begin(client.address, &account.name).map_err(try_later)?;
        let (auth, client) = (self.clone(), *client);
        let is_right = hashing("the password", move || {
            let is_right = auth.accounts.check(&account.name, &password).is_some();
            if is_right {
                auth.throttle.was_right(&tried);
            } else {
                auth.told.wrong(Some(&account), &client);
            }
            is_right
        });
        if is_right.await? {
            Ok(())
        } else {
            Err(Refused::WrongCurrent.into())
        }
    }
}

impl How {
    fn name(self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::Basic => "basic",
        }
    }
}
