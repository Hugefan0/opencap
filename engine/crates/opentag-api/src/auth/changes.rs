//! Changing the accounts, and what ends when one of them is another one (RFC 0005 sections 2 and 6).

use std::cell::Cell;
use std::sync::Arc;

use opentag_core::accounts::{Account, Accounts, By, Edited, Note, Record, Refused, STATION_RENAME};
use opentag_core::config::audit::{Actor, AuditLog, Change};
use opentag_core::config::move_edit::StationAccess;
use opentag_core::config::writes::WriteFailure;
use opentag_core::config::{Role, Stations};
use opentag_core::sync::lock;

use super::problems::try_later;
use super::{Auth, Client, Who};
use crate::answer::Problem;
use crate::fields::Fields;
use crate::work::hashing;

/// Is told the name of an account that was deleted or disabled, or that got another role or, from somebody else, another password.
pub(super) type WhenChanged = Box<dyn Fn(&str) + Send + Sync>;

/// Writes the changes to this audit log.
pub(crate) fn record_in(audit: &AuditLog) -> impl Fn(&Actor, &Change) -> Result<(), String> + '_ {
    |actor, change| audit.record(actor, change).map(drop).map_err(|e| e.to_string())
}

/// The access that goes with a channel to its new name.
pub(crate) struct Access<'a> {
    auth: &'a Auth,
    audit: &'a AuditLog,
}

impl StationAccess for Access<'_> {
    fn having(&self, old: &str, new: &str) -> Result<usize, WriteFailure> {
        self.auth.accounts.having_station(old, new).map_err(cannot_follow)
    }

    fn follow(
        &self,
        actor: &Actor,
        old: &str,
        new: &str,
        record: &dyn Fn() -> Result<(), String>,
    ) -> Result<(), WriteFailure> {
        // the entry of the channel is written once, whatever else this has to write
        let is_recorded = Cell::new(false);
        let both = |who: &Actor, change: &Change| {
            record_in(self.audit)(who, change)?;
            if change.action == STATION_RENAME {
                record()?;
                is_recorded.set(true);
            }
            Ok(())
        };
        let done = self.auth.accounts.rename_station(actor, old, new, &both).map_err(cannot_follow)?;
        done.notes.iter().for_each(Note::log);
        if !is_recorded.get() {
            // the last account with access there is gone since it was counted
            record().map_err(|why| cannot_follow(Refused::NotRecorded(why)))?;
        }
        self.auth.have_changed(&done.changed);
        Ok(())
    }
}

fn cannot_follow(refused: Refused) -> WriteFailure {
    let status = if matches!(refused, Refused::StationTaken(_)) { 409 } else { 503 };
    let message = format!("the access to the station cannot go with the channel, so nothing was changed: {refused}");
    WriteFailure { status, message, errors: Vec::new() }
}

impl Auth {
    pub(crate) fn access<'a>(&'a self, audit: &'a AuditLog) -> Access<'a> {
        Access { auth: self, audit }
    }

    /// `tell` hears of every account that is changed from now on. It may wait for the disk.
    #[cfg_attr(not(feature = "writes"), allow(dead_code))]
    pub(crate) fn when_an_account_changes(&self, tell: impl Fn(&str) + Send + Sync + 'static) {
        lock(&self.when_changed).push(Box::new(tell));
    }

    /// Once a second, by the engine: takes over what the command line did, into the audit log as well, and ends what belongs to the
    /// accounts it changed. It waits for the disk.
    pub fn refresh(&self, audit: &AuditLog) {
        let was_open = self.is_open();
        let found = self.accounts.refresh(&record_in(audit));
        found.notes.iter().for_each(Note::log);
        for name in &found.changed {
            tracing::info!(account = %name, "api.account_changed_outside");
        }
        if !found.changed.is_empty() || was_open != self.is_open() {
            self.have_changed(&found.changed);
        }
    }

    /// Why no account can be changed over the API, `None` when one can: neither where the file cannot be written nor where the change
    /// cannot be recorded. It waits for the disk.
    pub fn why_fixed(&self, audit: &AuditLog) -> Option<Refused> {
        let not_recorded = || audit.check().err().map(|e| Refused::NotRecorded(e.to_string()));
        self.accounts.why_fixed().or_else(not_recorded)
    }

    /// Ends the sessions, the live feeds and the remembered passwords of accounts that are not what they were.
    fn end_what_is_over(&self) {
        self.sessions.keep(|account| self.accounts.is_current(account));
        self.remembered.keep(|account| self.accounts.is_current(account));
        self.changes.send_replace(());
    }

    /// The accounts of these names have been changed, by somebody else than themselves.
    pub(crate) fn have_changed(&self, names: &[String]) {
        self.end_what_is_over();
        for tell in lock(&self.when_changed).iter() {
            names.iter().for_each(|name| tell(name));
        }
    }

    /// Changes the accounts or the roles as `who`: `work` is a call of one method of [`Accounts`]. The answer is the account as it is
    /// then, if it was about one.
    pub(crate) async fn change(
        self: &Arc<Self>,
        who: Who,
        client: &Client,
        audit: &Arc<AuditLog>,
        work: impl FnOnce(&Accounts, &By<'_>, Record<'_>) -> Result<Edited, Refused> + Send + 'static,
    ) -> Result<Option<Account>, Problem> {
        let (auth, via, audit) = (self.clone(), client.via, audit.clone());
        let done = hashing("the change of the accounts", move || {
            let done = auth.as_who(&who, via, |by| work(&auth.accounts, by, &record_in(&audit)))?;
            done.notes.iter().for_each(Note::log);
            if done.is_changed {
                auth.have_changed(&done.changed);
            }
            Ok::<_, Refused>(done.account)
        });
        Ok(done.await??)
    }

    /// `PUT /api/v1/account/password`. The session that asks goes on, and everything else of the account ends. A wrong current
    /// password is a wrong try like any other: whoever got hold of a session cannot guess it any faster.
    pub(crate) async fn change_own_password(
        self: &Arc<Self>,
        who: Who,
        current: String,
        new: String,
        client: &Client,
        audit: &Arc<AuditLog>,
    ) -> Result<(), Problem> {
        if who.account().is_none() {
            return Err(Refused::OwnAccount.into());
        }
        let _others_wait = self.own_password.lock().await;
        let tried = self.throttle.begin(client.address, who.name()).map_err(try_later)?;
        let (auth, client, audit) = (self.clone(), *client, audit.clone());
        let done = hashing("the change of the password", move || {
            let mut own = match &who {
                Who::Session { key, .. } => Some(auth.sessions.changes_password(key)),
                Who::Basic(_) | Who::Desktop | Who::Anonymous => None,
            };
            let done = auth.as_who(&who, client.via, |by| {
                auth.accounts.change_own_password(by, &current, &new, &record_in(&audit))
            });
            match &done {
                Err(Refused::WrongCurrent) => auth.told.wrong(who.account(), &client),
                Err(Refused::SignedOut) => auth.throttle.take_back(&tried),
                Ok(_) | Err(_) => auth.throttle.was_right(&tried),
            }
            let done = done?;
            if let Some(own) = &mut own {
                own.account = done.account;
            }
            drop(own);
            done.notes.iter().for_each(Note::log);
            auth.end_what_is_over();
            Ok::<_, Refused>(())
        });
        done.await?.map_err(|refused| match refused {
            Refused::BadPassword(why) => Problem::invalid(&["body", "new"], why),
            refused => refused.into(),
        })
    }

    /// The `role` of a document, the name of one that is there, or its `stations`: access to them only.
    pub(crate) fn role_in(&self, fields: &mut Fields) -> Result<Option<Role>, Problem> {
        let role = fields.take("role", "the name of a role", |value| self.accounts.role(value.as_str()?))?;
        let Some(stations) = fields.take("stations", "an object", |value| Some(value.clone()))? else {
            return Ok(role);
        };
        if role.is_some() {
            return Err(Problem::invalid(&["body", "stations"], "an account has a role or stations, not both"));
        }
        let stations = Stations::from_json(&stations).map_err(|why| Problem::invalid(&["body", "stations"], why))?;
        Ok(Some(Role::at(stations)))
    }

    /// `work` as this person, who is asked for again when nobody else can change the accounts any more.
    fn as_who<T>(&self, who: &Who, via: &str, work: impl FnOnce(&By<'_>) -> Result<T, Refused>) -> Result<T, Refused> {
        match who {
            Who::Session { key, account } => {
                let signed_in = || self.sessions.is_open(key);
                work(&By::Account { who: account, via, signed_in: &signed_in })
            }
            Who::Basic(account) => work(&By::Account { who: account, via, signed_in: &|| true }),
            Who::Desktop => work(&By::Desktop { via }),
            Who::Anonymous => Err(Refused::Role),
        }
    }
}
