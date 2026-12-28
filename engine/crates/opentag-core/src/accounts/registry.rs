//! The accounts of one node, shared by everything that asks who somebody is. What is in force is in memory; the file is where it
//! comes from and goes to.
//!
//! Whoever writes the file holds its lock from reading it to having what was written in memory, so the engine and the command line
//! do not undo what the other did. A change is made in this order: lock, read, change, write beside the file, audit log, rename.

use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::Duration;

use super::edit::{still_there, By, Deed, NewAccount, Patch};
use super::facts::Facts;
use super::file::{Account, Done, OwnRole, Users};
use super::name;
use super::note::Note;
use super::password::{self, Cost, Hash};
use super::place::{Place, Seen};
use super::refused::Refused;
use super::start::{decided, Start};
use super::tokens_left;
use crate::config::audit::{Actor, Change};
use crate::config::ui_env::forget_env;
use crate::config::{ApiCfg, ManageUsers, Role};
use crate::sync::lock;

/// Writes one line to the audit log. `Err` stops the change.
pub type Record<'a> = &'a dyn Fn(&Actor, &Change) -> Result<(), String>;

/// It can be shared between threads. Nothing here waits for a thread of the pollers, but a call that says it takes long does.
pub struct Accounts {
    place: Place,
    manage: ManageUsers,
    cost: Cost,
    /// What the password for a name nobody has is compared with, so that it takes as long.
    nobody: Hash,
    /// Held from the reading of the file until what was read, or was written then, is in `state`. A look at the file in between would
    /// take the change of this object for one of somebody else.
    turn: Mutex<()>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// What the file said when it could be read last, and what the engine made at its start. [`State::users`] is what is in force. An
    /// entry of the command line that is in here has had its effect on the account it names.
    known: Users,
    problem: Option<String>,
    /// The file as it was when it was read.
    seen: Seen,
    /// The highest [`Account::person`] so far.
    persons: u64,
    /// The accounts the engine made at its start, as long as they are not in the file, and why they are not.
    start: Option<Start>,
    not_saved: Option<Refused>,
    /// What of the start, and what of the command line, is in the audit log already although the file does not show it.
    recorded: Vec<Deed>,
    taken: Vec<Done>,
    /// There is something in the file for the audit log, or for the file, that did not work the last time.
    again: bool,
    /// The names of the accounts that are different or gone since [`Accounts::refresh`] last told.
    changed: Vec<String>,
    said: Vec<Note>,
}

/// What there is, for a page that asks somebody to sign in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overview {
    pub accounts: usize,
    pub has_admin: bool,
    /// Why the file cannot be read. Nobody can sign in, and this is not the same as "no accounts".
    pub problem: Option<String>,
    /// Some account has the token it was made of as its password still.
    pub tokens_are_passwords: bool,
}

/// What a change did.
#[derive(Debug, Clone)]
pub struct Edited {
    /// The account as it is now, `None` when it was deleted.
    pub account: Option<Account>,
    /// `false`: it was that way already, and nothing was written or recorded.
    pub is_changed: bool,
    /// The accounts that are others by now, to be told as [`Refreshed::changed`] is.
    pub changed: Vec<String>,
    pub notes: Vec<Note>,
}

/// What [`Accounts::refresh`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Refreshed {
    /// The names of the accounts that are different or gone, by a change this object did not make. Somebody who is let in as one of
    /// them is asked for again with [`Accounts::is_current`].
    pub changed: Vec<String>,
    pub notes: Vec<Note>,
}

impl Accounts {
    /// Reads the file. That it cannot be read is no error here: [`Self::overview`] tells.
    pub fn open(place: Place, manage: ManageUsers, cost: Cost) -> Self {
        let accounts = Self {
            place,
            manage,
            cost,
            nobody: Hash::of_nobody(cost),
            turn: Mutex::default(),
            state: Mutex::default(),
        };
        let (seen, read) = (accounts.place.seen(), accounts.place.read());
        accounts.state().take_over(read, seen);
        accounts
    }

    pub fn place(&self) -> &Place {
        &self.place
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// A copy, so that nothing else is asked while the state is locked.
    pub(super) fn users(&self) -> Users {
        self.state().users().clone()
    }

    /// The account of this name, in whatever case it is typed.
    pub fn find(&self, name: &str) -> Option<Account> {
        self.state().users().find(name).cloned()
    }

    /// All of them, by name.
    pub fn list(&self) -> Vec<Account> {
        let mut all = self.users().accounts;
        all.sort_by_key(|a| a.name.to_ascii_lowercase());
        all
    }

    pub fn overview(&self) -> Overview {
        let state = self.state();
        let users = state.users();
        Overview {
            accounts: users.accounts.len(),
            has_admin: users.has_admin(),
            problem: state.problem.clone(),
            tokens_are_passwords: users.accounts.iter().any(Account::password_was_token),
        }
    }

    /// May the first login of the web UI make an account? Who asks and from where is for the caller to know.
    pub fn offers_first_login(&self) -> bool {
        let state = self.state();
        state.problem.is_none() && state.known.accounts.is_empty() && self.manage == ManageUsers::Api
    }

    /// And can it make one? Without a try it is only known when the start could not write what it made.
    pub fn can_make_the_first_login(&self) -> bool {
        let is_kept = matches!(self.state().not_saved, None | Some(Refused::Busy(_)));
        is_kept && self.offers_first_login()
    }

    /// Why the API can change no account, `None` when it can. It makes a new file beside the one there is to find out, and takes it
    /// away again.
    pub fn why_fixed(&self) -> Option<Refused> {
        if self.manage == ManageUsers::CommandLine {
            return Some(Refused::CommandLineOnly);
        }
        let known = {
            let state = self.state();
            state.problem.clone().map(Refused::Unreadable).or_else(|| state.not_saved.clone())
        };
        // whoever has the lock lets go of it soon, and a change waits for that
        let is_reason = |why: &Refused| !matches!(why, Refused::Busy(_));
        known.filter(is_reason).or_else(|| self.try_to_write().err().filter(is_reason))
    }

    /// As a change does, but for putting the new file in its place.
    fn try_to_write(&self) -> Result<(), Refused> {
        let _held = self.place.lock(Duration::ZERO)?;
        self.place.prepare(&self.users()).map(drop)
    }

    /// The account with this name and password, if it is enabled. It takes as long when there is none, and that is long: a thread
    /// that also does something else has no time for it.
    pub fn check(&self, name: &str, password: &str) -> Option<Account> {
        let found = self.find(name);
        let is_right = found.as_ref().map_or(&self.nobody, |a| &a.password).is_of(password);
        found.filter(|a| is_right && a.enabled)
    }

    /// May somebody who was let in as `who` go on? Not when the account is gone, disabled, or has another role or password, nor when
    /// somebody else changed it and it looks the same by now.
    pub fn is_current(&self, who: &Account) -> bool {
        self.current(who).is_some()
    }

    /// The account of somebody who was let in as `who` and may go on, as it is in force.
    pub fn current(&self, who: &Account) -> Option<Account> {
        self.state().users().find(&who.name).filter(|now| who.may_go_on_as(now)).cloned()
    }

    /// At the start of the engine: makes the accounts of the API tokens and of `OPENTAG_ADMIN_PASSWORD`, and puts into the audit
    /// log what the command line did. An engine of the desktop app calls [`Self::refresh`] only. It hashes, so it takes long.
    pub fn start(&self, api: &ApiCfg, env: &dyn Fn(&str) -> Option<String>, record: Record<'_>) -> Vec<Note> {
        let mut users = self.users();
        let plan = Start::plan(api, env, &users, self.place.config_dir(), self.cost);
        let own = plan.apply(&mut users).0;
        self.state().start = Some(plan);
        let of_tokens = |facts: &Facts<'_>| tokens_left::sentences(facts, api, env);
        let notes = self.settle(self.place.lock_wait(), record, &of_tokens);
        // nobody is let in yet, and what the engine does itself is no change of somebody else
        self.state().changed.retain(|name| !own.iter().any(|deed| deed.account == *name));
        notes
    }

    /// Once a second: is there something new in the file? It costs one look at the file's date when there is not.
    pub fn refresh(&self, record: Record<'_>) -> Refreshed {
        let seen = self.place.seen();
        let is_same = {
            let state = self.state();
            seen.is_some() && seen == state.seen && !state.again
        };
        // no time to wait for a lock: the next look is in a second
        let notes = if is_same { Vec::new() } else { self.settle(Duration::ZERO, record, &|_| Vec::new()) };
        Refreshed { changed: std::mem::take(&mut self.state().changed), notes }
    }

    /// Takes over what is in the file, and puts there and into the audit log what is not yet. While this object changes an account it
    /// does nothing: the change takes over all there is. `more` is there to say once it is known what could be written.
    fn settle(&self, wait: Duration, record: Record<'_>, more: &dyn Fn(&Facts<'_>) -> Vec<String>) -> Vec<Note> {
        let _turn = match self.turn.try_lock() {
            Ok(turn) => turn,
            Err(TryLockError::Poisoned(turn)) => turn.into_inner(),
            Err(TryLockError::WouldBlock) => return Vec::new(),
        };
        let (seen, file) = (self.place.seen(), self.place.read());
        let has_work = |file: &Users| !file.done.is_empty() || self.state().start.is_some();
        if !file.as_ref().is_ok_and(has_work) {
            let mut state = self.state();
            state.take_over(file, seen);
            return state.say(Vec::new());
        }

        // kept until what was written is in memory
        let held = self.place.lock(wait);
        let (seen, file) = (self.place.seen(), self.place.read());
        let file = match file {
            Ok(file) => file,
            Err(why) => {
                let mut state = self.state();
                state.take_over(Err(why), seen);
                return state.say(Vec::new());
            }
        };
        let mut users = file.clone();
        let (start, mut recorded, mut taken) = {
            let state = self.state();
            (state.start.clone(), state.recorded.clone(), state.taken.clone())
        };
        let (deeds, mut notes) = match &start {
            Some(start) => start.apply(&mut users),
            None => Default::default(),
        };
        let outcome = match held.as_ref().err() {
            Some(busy @ Refused::Busy(_)) => Err(busy.clone()),
            // a folder that cannot be written has no lock, and nobody to keep out
            cannot_write => {
                record_all(&mut users.done, &deeds, &mut taken, &mut recorded, record).and_then(|()| match cannot_write
                {
                    _ if users == file => Ok(()),
                    Some(why) => Err(why.clone()),
                    None => self.write(&users),
                })
            }
        };

        let (is_written, why_not) = (outcome.is_ok() && users != file, outcome.err());
        let facts = Facts {
            place: &self.place,
            file: if is_written { &users } else { &file },
            in_force: &users,
            why_not: why_not.as_ref(),
            is_unrecorded: !not_among(&file.done, &taken).is_empty(),
        };
        notes.extend(facts.notes());
        notes.extend(start.iter().flat_map(|start| start.without_account(&facts)));
        notes.extend(more(&facts).into_iter().map(Note::warning));

        let mut state = self.state();
        // whatever it was: a disk gets room again, and somebody may let the engine write there
        state.again = why_not.is_some();
        match why_not {
            None => state.is_saved(),
            Some(why) => {
                (state.recorded, state.taken) = (recorded, taken);
                state.not_saved = start.map(|_| why);
            }
        }
        let is_seen = !is_written && !state.again;
        state.recognise(&mut users, &file.done);
        if !is_written {
            users.done = file.done;
        }
        state.put(users, if is_seen { seen } else { None });
        state.say(notes)
    }

    fn write(&self, users: &Users) -> Result<(), Refused> {
        self.place.prepare(users)?.put().map_err(|e| self.place.not_written(&e))
    }

    /// Makes an account. It hashes, so it takes long.
    pub fn create(&self, by: &By<'_>, new: &NewAccount, record: Record<'_>) -> Result<Edited, Refused> {
        // before the work; it is asked again under the lock
        by.may_manage(&self.users(), self.manage)?;
        name::check(&new.name).map_err(Refused::BadName)?;
        password::check(&new.password, &new.name).map_err(Refused::BadPassword)?;
        let hash = Hash::of(&new.password, self.cost);
        self.edit(by, &new.name, record, |users| {
            by.may_manage(users, self.manage)?;
            users.create(new, hash, by).map(Some)
        })
    }

    /// The first account of the node, made in the web UI on the same computer: an admin. `record` can also write what belongs to it.
    pub fn first_login(&self, name: &str, password: &str, via: &str, record: Record<'_>) -> Result<Edited, Refused> {
        let is_first = |users: &Users| if users.accounts.is_empty() { Ok(()) } else { Err(Refused::NotTheFirst) };
        is_first(&self.users())?;
        let by = By::FirstLogin { via };
        name::check(name).map_err(Refused::BadName)?;
        password::check(password, name).map_err(Refused::BadPassword)?;
        by.may_manage(&Users::default(), self.manage)?;
        let hash = Hash::of(password, self.cost);
        let new = NewAccount { name: name.into(), role: Role::Admin, password: String::new(), change_password: None };
        self.edit(&by, name, record, |users| {
            is_first(users)?;
            users.create(&new, hash, &by).map(Some)
        })
    }

    /// Changes the role, the state or the password of an account. With a password it hashes, so it takes long.
    pub fn change(&self, by: &By<'_>, name: &str, patch: &Patch, record: Record<'_>) -> Result<Edited, Refused> {
        let users = self.users();
        by.may_manage(&users, self.manage)?;
        // the file may know more than what is in force, so what is found out here is only good for the same account there
        let there = users.find(name);
        let mut is_same = None;
        let mut password = None;
        if let Some(new) = &patch.password {
            password::check(new, there.map_or(name, |a| &a.name)).map_err(Refused::BadPassword)?;
            is_same = there.map(|a| (&a.password, a.password.is_of(new)));
            password = Some(Hash::of(new, self.cost));
        }
        self.edit(by, name, record, |users| {
            by.may_manage(users, self.manage)?;
            if let (Some(new), Some(now)) = (&patch.password, users.find(name)) {
                let known = is_same.filter(|(hash, _)| **hash == now.password).map(|(_, is_same)| is_same);
                if known.unwrap_or_else(|| now.password.is_of(new)) {
                    return Err(same_password());
                }
            }
            users.change(name, patch, password, by)
        })
    }

    /// Somebody gives themselves another password. The account is another one after it: whoever asked goes on as
    /// [`Edited::account`], and everybody else who is let in as it ends. It hashes, so it takes long.
    pub fn change_own_password(
        &self,
        by: &By<'_>,
        current: &str,
        new: &str,
        record: Record<'_>,
    ) -> Result<Edited, Refused> {
        let By::Account { who, signed_in, .. } = by else { return Err(Refused::OwnAccount) };
        still_there(&self.users(), who, signed_in)?;
        if !who.password.is_of(current) {
            return Err(Refused::WrongCurrent);
        }
        password::check(new, &who.name).map_err(Refused::BadPassword)?;
        if new == current {
            return Err(same_password());
        }
        let hash = Hash::of(new, self.cost);
        self.edit(by, &who.name, record, |users| {
            still_there(users, who, signed_in)?;
            users.choose_password(who, hash).map(Some)
        })
    }

    /// The role of this name, built in or not.
    pub fn role(&self, name: &str) -> Option<Role> {
        self.state().users().role(name)
    }

    /// The roles that are not built in, by name.
    pub fn own_roles(&self) -> Vec<OwnRole> {
        let mut roles = self.users().roles;
        roles.sort_by(|a, b| a.role.as_str().cmp(b.role.as_str()));
        roles
    }

    /// Makes the role `new`.
    pub fn create_role(&self, by: &By<'_>, new: &OwnRole, record: Record<'_>) -> Result<Edited, Refused> {
        self.edit(by, NO_ACCOUNT, record, |users| {
            by.may_manage(users, self.manage)?;
            users.create_role(new, by).map(Some)
        })
    }

    /// `new` in the place of the role of its name. The accounts that have it are others after it, as with another role.
    pub fn change_role(&self, by: &By<'_>, new: &OwnRole, record: Record<'_>) -> Result<Edited, Refused> {
        self.edit(by, NO_ACCOUNT, record, |users| {
            by.may_manage(users, self.manage)?;
            users.change_role(new, by)
        })
    }

    pub fn delete_role(&self, by: &By<'_>, name: &str, record: Record<'_>) -> Result<Edited, Refused> {
        self.edit(by, NO_ACCOUNT, record, |users| {
            by.may_manage(users, self.manage)?;
            users.delete_role(name, by).map(Some)
        })
    }

    /// How many accounts have access at the station `old`, when it can go to `new`.
    pub fn having_station(&self, old: &str, new: &str) -> Result<usize, Refused> {
        let count = self.users().having_station(old, new)?;
        if count > 0 {
            // `api.manage_users: command_line` is about who gives access, and nobody gets any
            self.try_to_write().or_else(|why| if matches!(why, Refused::Busy(_)) { Ok(()) } else { Err(why) })?;
        }
        Ok(count)
    }

    /// The channel `old` is called `new`: whoever has access there keeps it. [`Edited::is_changed`] is `false` when nobody has.
    pub fn rename_station(&self, actor: &Actor, old: &str, new: &str, record: Record<'_>) -> Result<Edited, Refused> {
        self.edit(&By::Project { actor }, NO_ACCOUNT, record, |users| users.rename_station(old, new))
    }

    pub fn delete(&self, by: &By<'_>, name: &str, record: Record<'_>) -> Result<Edited, Refused> {
        by.may_manage(&self.users(), self.manage)?;
        self.edit(by, name, record, |users| {
            by.may_manage(users, self.manage)?;
            users.delete(name, by).map(Some)
        })
    }

    /// Reads the file, changes the account `name` with `work` and writes it, while nobody else can. `work` gives `None` when there is
    /// nothing to do.
    fn edit(
        &self,
        by: &By<'_>,
        name: &str,
        record: Record<'_>,
        work: impl FnOnce(&mut Users) -> Result<Option<Deed>, Refused>,
    ) -> Result<Edited, Refused> {
        // a user who cannot read the file must not leave a lock file behind that the engine cannot open
        self.place.read().map_err(Refused::Unreadable)?;
        let _held = self.place.lock(self.place.lock_wait())?;
        let _turn = lock(&self.turn);
        let seen = self.place.seen();
        let mut users = self.place.read().map_err(Refused::Unreadable)?;
        let (start, recorded, taken) = {
            let state = self.state();
            (state.start.clone(), state.recorded.clone(), state.taken.clone())
        };
        let mut deeds = Vec::new();
        if let Some(start) = start {
            deeds = start.apply(&mut users).0;
            deeds.retain(|deed| !recorded.contains(deed));
        }
        // before the change: whoever is somebody else by what the command line did changes nothing
        let done = users.done.clone();
        self.state().recognise(&mut users, &done);
        let was = users.find(name).cloned();
        let Some(deed) = work(&mut users)? else {
            let mut state = self.state();
            state.put(users, seen);
            return Ok(Edited {
                account: state.known.find(name).cloned(),
                is_changed: false,
                changed: Vec::new(),
                notes: Vec::new(),
            });
        };

        if users.find(name).is_some() != was.is_some() {
            decided(&mut users, name, self.place.config_dir());
        }
        users.done = not_among(&users.done, &taken).into_iter().cloned().collect();
        if let By::CommandLine { user, now } = by {
            users.done.push(Done::new(deed.clone(), user, *now));
        }
        let prepared = self.place.prepare(&users)?;
        for made in deeds {
            record(&engine(), &made.entry()).map_err(Refused::NotRecorded)?;
            self.state().recorded.push(made);
        }
        if !matches!(by, By::CommandLine { .. }) {
            record(&by.actor(), &deed.entry()).map_err(Refused::NotRecorded)?;
        }
        prepared.put().map_err(|e| self.place.not_written(&e))?;

        let notes = self.forget_token(was.as_ref(), users.find(name)).into_iter().collect();
        let mut state = self.state();
        state.is_saved();
        state.again = !users.done.is_empty();
        state.put(users, None);
        let account = state.known.find(name).cloned();
        // whoever changed it tells; what else was new in the file is still to be told
        let changed = match name {
            NO_ACCOUNT => std::mem::take(&mut state.changed),
            name => {
                state.changed.retain(|changed| !name::is_same(changed, name));
                vec![name.to_string()]
            }
        };
        Ok(Edited { account, is_changed: true, changed, notes })
    }

    /// The token an account was made of is not its password any more: takes it out of the engine's own `opentag.ui.env`, if it is
    /// there.
    fn forget_token(&self, was: Option<&Account>, now: Option<&Account>) -> Option<Note> {
        let was = was.filter(|_| now.is_none_or(|now| !now.password_was_token()))?;
        let variable = was.token_env.as_deref()?;
        let gone = forget_env(self.place.config_dir(), variable, &|value| was.password.is_of(value));
        let why = gone.err()?;
        Some(Note::warning(format!("the old password of {} is still in the clear as {variable}: {why}", was.name)))
    }
}

/// What is changed is a role. No account has this name.
const NO_ACCOUNT: &str = "";

/// Whoever does what the engine does by itself.
fn engine() -> Actor {
    Actor { who: "engine".into(), role: Role::Admin.as_str().into(), via: "engine".into() }
}

fn same_password() -> Refused {
    Refused::BadPassword("the account has this password already: choose another one".into())
}

/// What of `done` is not among the `known` ones, in its order. An entry has the time in seconds, so two that look the same are two:
/// somebody was disabled, enabled and disabled within one second.
fn not_among<'a>(done: &'a [Done], known: &[Done]) -> Vec<&'a Done> {
    let mut known: Vec<&Done> = known.iter().collect();
    let is_new = |done: &&Done| match known.iter().position(|known| known == done) {
        Some(at) => {
            known.remove(at);
            false
        }
        None => true,
    };
    done.iter().filter(is_new).collect()
}

/// Writes to the audit log what is not there yet: first what the command line did (taking it out of `done`), then the `deeds` of the
/// engine.
fn record_all(
    done: &mut Vec<Done>,
    deeds: &[Deed],
    taken: &mut Vec<Done>,
    recorded: &mut Vec<Deed>,
    record: Record<'_>,
) -> Result<(), Refused> {
    let earlier = taken.clone();
    for new in not_among(done, &earlier) {
        let (actor, change) = new.entry();
        record(&actor, &change).map_err(Refused::NotRecorded)?;
        taken.push(new.clone());
    }
    done.clear();
    for deed in deeds {
        if !recorded.contains(deed) {
            record(&engine(), &deed.entry()).map_err(Refused::NotRecorded)?;
            recorded.push(deed.clone());
        }
    }
    Ok(())
}

impl State {
    /// What is in force. Nobody at all while the file cannot be read.
    fn users(&self) -> &Users {
        static NOBODY: Users = Users { accounts: Vec::new(), roles: Vec::new(), tokens: None, done: Vec::new() };
        if self.problem.is_some() {
            &NOBODY
        } else {
            &self.known
        }
    }

    /// Takes over what was read, when nothing is to be written.
    fn take_over(&mut self, read: Result<Users, String>, seen: Seen) {
        match read {
            Ok(mut users) => {
                let done = users.done.clone();
                self.recognise(&mut users, &done);
                self.put(users, seen);
            }
            Err(why) => {
                let gone: Vec<String> = self.users().accounts.iter().map(|a| a.name.clone()).collect();
                gone.into_iter().for_each(|name| self.has_changed(name));
                (self.problem, self.seen) = (Some(why), seen);
            }
        }
    }

    /// Says of the accounts of `users` who is the person they were. The others are left without a number, also those that look the
    /// same but are named in `done`, what the command line did by what the file says: disabled and enabled again, for example. An
    /// entry counts once, however long it stays in the file.
    fn recognise(&self, users: &mut Users, done: &[Done]) {
        let new = not_among(done, &self.known.done);
        for now in users.accounts.iter_mut().filter(|now| now.person == 0) {
            let before = self.known.find(&now.name).filter(|before| before.is_unchanged(now));
            let is_about = |done: &&Done| match done.action.starts_with("role.") {
                true => done.account == now.role.as_str(),
                false => name::is_same(&done.account, &now.name),
            };
            if let Some(before) = before.filter(|_| !new.iter().any(is_about)) {
                now.person = before.person;
            }
        }
    }

    /// `users` is in force from now on. Who has no number is somebody new.
    fn put(&mut self, mut users: Users, seen: Seen) {
        for now in users.accounts.iter_mut().filter(|now| now.person == 0) {
            self.persons += 1;
            now.person = self.persons;
        }
        let before = self.users().accounts.clone();
        (self.known, self.problem, self.seen) = (users, None, seen);
        for before in before {
            let is_same = |now: &Account| before.person == now.person && before.is_unchanged(now);
            if !self.known.find(&before.name).is_some_and(is_same) {
                self.has_changed(before.name);
            }
        }
    }

    fn has_changed(&mut self, name: String) {
        if !self.changed.contains(&name) {
            self.changed.push(name);
        }
    }

    /// The file has everything that is in force.
    fn is_saved(&mut self) {
        (self.start, self.not_saved, self.again) = (None, None, false);
        self.recorded.clear();
        self.taken.clear();
    }

    /// What of these notes, and of the problem there is, was not said the last time.
    fn say(&mut self, mut notes: Vec<Note>) -> Vec<Note> {
        notes.extend(self.problem.iter().map(|why| Note::warning(format!("nobody can sign in: {why}"))));
        let new = notes.iter().filter(|note| !self.said.contains(note)).cloned().collect();
        self.said = notes;
        new
    }
}
