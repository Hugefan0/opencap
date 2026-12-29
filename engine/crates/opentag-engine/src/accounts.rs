//! The user accounts of a running engine (RFC 0005): what is in front of its API. The rules are in `opentag_core::accounts`, and what a
//! request needs is in `opentag_api`; here they are put together with the node.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use opentag_api::{Auth, Reach};
use opentag_core::accounts::{how_to_make_an_admin, Accounts, Cost, Note, Place};
use opentag_core::config::audit::AuditLog;
use opentag_core::config::ApiCfg;
use opentag_core::secrets;
use tokio::task::{spawn_blocking, JoinHandle};
use tracing::{error, warn};

use crate::config_cmd::audit_what_was_done_here;

/// How often the engine looks what the command line did to the accounts.
const LOOK_EVERY: Duration = Duration::from_secs(1);

pub fn open(config: &Path, api: &ApiCfg) -> Arc<Accounts> {
    let place = Place::new(config, api.users_file.as_deref());
    Arc::new(Accounts::open(place, api.manage_users, Cost::STANDARD))
}

/// Who may ask an API that listens at `address`. `secret` is what the program that started the engine signs in with.
pub fn auth(accounts: &Arc<Accounts>, address: SocketAddr, secret: Option<&str>) -> Arc<Auth> {
    let auth = Auth::new(accounts.clone(), Reach::of(address));
    Arc::new(match secret {
        Some(secret) => auth.with_desktop(secret),
        None => auth,
    })
}

/// The accounts that the engine makes itself when it starts, of the API tokens and of `OPENTAG_ADMIN_PASSWORD`. What there is to say
/// about it goes into the log.
pub async fn make_those_of_the_start(accounts: &Arc<Accounts>, api: &ApiCfg, audit: &Arc<AuditLog>) {
    let (accounts, api, audit) = (accounts.clone(), api.clone(), audit.clone());
    let start = spawn_blocking(move || {
        let record = |actor: &_, change: &_| audit.record(actor, change).map(drop).map_err(|e| e.to_string());
        let notes = accounts.start(&api, &secrets::value, &record);
        notes.iter().for_each(Note::log);
    });
    if let Err(e) = start.await {
        error!(error = %e, "accounts.start_failed");
    }
}

/// An API on the network that nobody can sign in to answers next to nothing. The engine reads its PLCs all the same.
pub fn warn_when_locked(accounts: &Accounts, auth: &Auth, audit: &AuditLog, address: SocketAddr, config: &Path) {
    let now = accounts.overview();
    if Reach::of(address) == Reach::Network && now.accounts == 0 && now.problem.is_none() {
        let how = how_to_make_an_admin(config);
        let mut detail = format!(
            "there is no user account, so the API is locked: over the network it answers /health and /metrics only. {how}"
        );
        if auth.why_fixed(audit).is_none() {
            detail += &format!(", or open the web UI there at http://localhost:{}", address.port());
        }
        warn!(bind = %address.ip(), detail, "api.no_accounts");
    }
}

/// Takes over what the command line did to the accounts, once a second, and ends what belongs to those that changed. What it did to the
/// configuration goes into the audit log.
pub fn watch(auth: Arc<Auth>, audit: Arc<AuditLog>, config: PathBuf) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let (auth, audit, config) = (auth.clone(), audit.clone(), config.clone());
            let look = move || {
                auth.refresh(&audit);
                audit_what_was_done_here(&config, &audit);
            };
            if let Err(e) = spawn_blocking(look).await {
                error!(error = %e, "accounts.refresh_failed");
            }
            tokio::time::sleep(LOOK_EVERY).await;
        }
    })
}

/// Who may write to a PLC at this moment, for the last look before a write is sent (RFC 0005 section 6): an account that nobody else has
/// changed or made anew since, that is enabled, has the role it had and does not have to choose its password. `is_child`: the program
/// that started the engine is an admin as well.
#[cfg(feature = "writes")]
pub fn people(accounts: Arc<Accounts>, is_child: bool) -> opentag_core::writes::service::People {
    Arc::new(move |who| {
        if who.name == opentag_api::DESKTOP {
            return is_child && who.role == opentag_core::config::Role::Admin;
        }
        let account = accounts.find(&who.name);
        account
            .is_some_and(|now| now.person == who.person && now.enabled && !now.change_password && now.role == who.role)
    })
}

#[cfg(all(test, feature = "writes"))]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use opentag_core::accounts::{By, NewAccount, Patch};
    use opentag_core::config::audit::AuditFilter;
    use opentag_core::config::grants::WritesCfg;
    use opentag_core::config::{Device, ManageUsers, Role};
    use opentag_core::value::{now_utc, Quality, TagValue, Value};
    use opentag_core::writes::service::{NewRequest, Principal, Via, WriteService};
    use opentag_core::writes::{Code, Look, Refusal, WriteFrame, WriteHost, WriteOutcome};
    use serde_json::{json, Map, Value as Json};
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
    use tokio::sync::oneshot;

    use super::*;
    use opentag_core::time::Timestamp;

    const CLI: By<'static> = By::CommandLine { user: "root", now: Timestamp::UNIX_EPOCH };

    /// The accounts of ada (admin), olga and omar (operators), in a folder of the test's own.
    struct Node {
        dir: PathBuf,
        accounts: Arc<Accounts>,
    }

    impl Node {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("opentag-people-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let accounts = Arc::new(Accounts::open(Place::new(&dir, None), ManageUsers::Api, Cost::FOR_TESTS));
            let node = Self { dir, accounts };
            for (name, role) in [("ada", Role::Admin), ("olga", Role::Operator), ("omar", Role::Operator)] {
                node.create(name, role);
            }
            node
        }

        fn create(&self, name: &str, role: Role) {
            let password = "a long password".into();
            let new = NewAccount { name: name.into(), role, password, change_password: Some(false) };
            self.accounts.create(&CLI, &new, &|_, _| Ok(())).unwrap();
        }

        fn change(&self, name: &str, patch: Patch) {
            self.accounts.change(&CLI, name, &patch, &|_, _| Ok(())).unwrap();
        }

        fn delete(&self, name: &str) {
            self.accounts.delete(&CLI, name, &|_, _| Ok(())).unwrap();
        }

        fn password(&self, name: &str, password: &str) {
            let password = Some(password.into());
            self.change(name, Patch { password, change_password: Some(false), ..Patch::default() });
        }

        fn own_password(&self, name: &str) {
            let who = self.accounts.find(name).unwrap();
            let me = By::Account { who: &who, via: "api", signed_in: &|| true };
            let done = self.accounts.change_own_password(&me, "a long password", "one of my own", &|_, _| Ok(()));
            done.unwrap();
        }

        /// Whoever signs in with this name now.
        fn who(&self, name: &str) -> Principal {
            let account = self.accounts.find(name);
            let (person, role) = account.map_or((0, Role::Operator), |account| (account.person, account.role));
            Principal { name: name.into(), person, role, client: "192.0.2.7".into(), via: Via::Rest }
        }
    }

    impl Drop for Node {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn a_write_needs_an_account_that_is_enabled_and_has_its_role_and_a_password_of_its_own() {
        let node = Node::new("needs");
        let people = people(node.accounts.clone(), false);
        let may = |name: &str, role: Role| people(&Principal { role, ..node.who(name) });
        assert!(may("olga", Role::Operator) && may("ada", Role::Admin));
        assert!(
            !may("olga", Role::Admin)
                && !may("ada", Role::Operator)
                && !may("eve", Role::Operator)
                && !may("desktop", Role::Admin)
        );
        for (patch, may_then) in [
            (Patch { role: Some(Role::Viewer), ..Patch::default() }, false),
            (Patch { role: Some(Role::Operator), ..Patch::default() }, true),
            (Patch { enabled: Some(false), ..Patch::default() }, false),
            (Patch { enabled: Some(true), change_password: Some(true), ..Patch::default() }, false),
            (Patch { change_password: Some(false), ..Patch::default() }, true),
        ] {
            node.change("olga", patch.clone());
            assert_eq!(may("olga", Role::Operator), may_then, "{:?} {:?}", patch.role, patch.enabled);
        }
        node.delete("olga");
        assert!(!may("olga", Role::Operator));

        let of_a_child = super::people(node.accounts.clone(), true);
        let desktop = |role: Role| Principal { role, ..node.who("desktop") };
        assert!(of_a_child(&desktop(Role::Admin)) && !of_a_child(&desktop(Role::Operator)));
    }

    /// A name for the messages, and what is done to the account of a name.
    type Change = (&'static str, fn(&Node, &str));

    /// What somebody else can do to an account so that it looks as it did.
    const MADE_ANEW: [Change; 4] = [
        ("another password", |node, name| node.password(name, "from somebody else")),
        ("deleted and made again", |node, name| {
            let role = node.accounts.find(name).unwrap().role;
            node.delete(name);
            node.create(name, role);
        }),
        ("disabled and enabled", |node, name| {
            for enabled in [Some(false), Some(true)] {
                node.change(name, Patch { enabled, ..Patch::default() });
            }
        }),
        ("another role and back", |node, name| {
            for role in [Some(Role::Viewer), Some(Role::Operator)] {
                node.change(name, Patch { role, ..Patch::default() });
            }
        }),
    ];

    #[test]
    fn an_account_that_looks_as_it_did_is_not_the_one_that_asked() {
        for (what, change) in MADE_ANEW {
            for is_elsewhere in [false, true] {
                let mut node = Node::new("anew");
                let people = people(node.accounts.clone(), false);
                let [olga, omar] = ["olga", "omar"].map(|name| node.who(name));
                let engine = node.accounts.clone();
                if is_elsewhere {
                    // the command line is a process of its own, and the engine sees the end of what it did
                    node.accounts =
                        Arc::new(Accounts::open(Place::new(&node.dir, None), ManageUsers::Api, Cost::FOR_TESTS));
                }
                change(&node, "olga");
                node.accounts = engine;
                node.accounts.refresh(&|_, _| Ok(()));
                assert!(!people(&olga) && people(&node.who("olga")) && people(&omar), "{what}, {is_elsewhere}");
            }
        }
        let node = Node::new("own");
        let people = people(node.accounts.clone(), false);
        let olga = node.who("olga");
        node.own_password("olga");
        node.accounts.refresh(&|_, _| Ok(()));
        assert!(people(&olga), "who chooses another password stays the same person");
    }

    const PLC: &str = "Plant/PLC1";
    const ANOTHER_OLGA: fn(&Node, &str) = MADE_ANEW[1].1;

    /// A device that takes its time: each question to it waits until the test answers it, or listens no more. The checks of a write ask
    /// for the identity, and other writes wait for the frame that is on its way.
    struct Slow {
        two_person: bool,
        questions: UnboundedSender<oneshot::Sender<()>>,
        sent: AtomicUsize,
    }

    impl Slow {
        async fn answer(&self) {
            let (question, answer) = oneshot::channel();
            if self.questions.send(question).is_ok() {
                let _ = answer.await;
            }
        }
    }

    #[async_trait]
    impl WriteHost for Slow {
        fn running(&self, _: &str) -> (String, Option<Device>) {
            // from JSON, as every grant comes
            let confirm = if self.two_person { "two_person" } else { "none" };
            let grant = json!({"roles": ["operator", "admin"], "interfaces": ["rest"], "min": 0, "max": 100,
                               "confirm": confirm, "read_back": false});
            let tag = json!({"name": "SETPOINT", "address": "400001", "dtype": "int16", "write": grant});
            let device = json!({"id": PLC, "channel": "Plant", "name": "PLC1", "driver": "simulator", "host": "192.0.2.10",
                                "port": 502, "writes": {"enabled": true, "identity": "none"}, "tags": [tag]});
            (self.config_revision(), serde_json::from_value(device).unwrap())
        }
        fn devices_with_grants(&self) -> Vec<String> {
            vec![PLC.into()]
        }
        fn tag_value(&self, _: &str, _: &str) -> Option<TagValue> {
            Some(TagValue::new(Some(Value::Int(50)), Quality::Good, Some(now_utc())))
        }
        fn config_revision(&self) -> String {
            "one".into()
        }
        async fn identity(&self, _: &str) -> Option<Map<String, Json>> {
            self.answer().await;
            None
        }
        async fn send(&self, device: &str, _: &WriteFrame, look: Look<'_>) -> Result<WriteOutcome, Refusal> {
            look.take(&self.device(device).unwrap())?;
            self.answer().await;
            self.sent.fetch_add(1, Ordering::SeqCst);
            Ok(WriteOutcome::Written { wire: "ok".into() })
        }
        async fn read_back(&self, _: &str, _: &str) -> Option<TagValue> {
            None
        }
    }

    struct Rig {
        node: Node,
        device: Arc<Slow>,
        questions: UnboundedReceiver<oneshot::Sender<()>>,
        writes: Arc<WriteService>,
        audit: Arc<AuditLog>,
    }

    impl Rig {
        fn new(name: &str, two_person: bool) -> Self {
            let node = Node::new(name);
            let (sender, questions) = unbounded_channel();
            let device = Arc::new(Slow { two_person, questions: sender, sent: AtomicUsize::new(0) });
            let audit = Arc::new(AuditLog::new(Some(node.dir.join("audit.jsonl"))));
            let cfg = WritesCfg { enabled: true, interfaces: vec!["rest".into()], ..WritesCfg::default() };
            let (people, kill_file) = (people(node.accounts.clone(), false), node.dir.join("writes.disabled"));
            let writes = WriteService::new(device.clone(), people, audit.clone(), cfg, kill_file, None);
            Self { node, device, questions, writes, audit }
        }

        /// Whoever has this name asks for a write.
        fn ask(&self, name: &str) -> JoinHandle<Result<Json, Refusal>> {
            let (writes, who) = (self.writes.clone(), self.node.who(name));
            let (device, tag) = (PLC.into(), "SETPOINT".into());
            let idempotency_key = format!("{name} {}", who.person);
            let request = NewRequest { device, tag, value: json!(60), idempotency_key, client_time: now_utc() };
            tokio::spawn(async move { writes.request(&who, request).await })
        }

        /// The next question to the device. It is answered when this is dropped.
        async fn question(&mut self) -> oneshot::Sender<()> {
            self.questions.recv().await.unwrap()
        }

        fn sent(&self) -> usize {
            self.device.sent.load(Ordering::SeqCst)
        }
    }

    #[tokio::test]
    async fn a_request_in_its_checks_is_not_that_of_whoever_has_the_account_by_then() {
        for (what, change) in MADE_ANEW {
            for two_person in [false, true] {
                let mut rig = Rig::new("checks", two_person);
                let request = rig.ask("olga");
                let question = rig.question().await;
                change(&rig.node, "olga");
                drop(question);
                rig.questions.close();
                assert_eq!(request.await.unwrap().unwrap_err().code, Code::Account, "{what}");
                assert!(rig.sent() == 0 && rig.writes.list(Some("pending")).is_empty(), "{what}");
            }
        }
    }

    #[tokio::test]
    async fn a_request_that_is_cancelled_late_takes_none_of_the_new_account_along() {
        let mut rig = Rig::new("late", true);
        let old = rig.ask("olga");
        let of_the_old = rig.question().await;
        ANOTHER_OLGA(&rig.node, "olga");
        let new = rig.ask("olga");
        drop(rig.question().await);
        let new = new.await.unwrap().unwrap();
        drop(of_the_old);
        assert_eq!(old.await.unwrap().unwrap_err().code, Code::Account);
        assert_eq!(rig.writes.get(new["request_id"].as_str().unwrap()).unwrap()["state"], "pending");
    }

    #[tokio::test]
    async fn a_write_that_waits_for_the_device_is_not_sent_for_whoever_has_the_account_by_then() {
        let own: Change = ("a password of her own", |node, name| node.own_password(name));
        for (what, change) in MADE_ANEW.into_iter().chain([own]) {
            let mut rig = Rig::new("waits", false);
            let first = rig.ask("omar");
            // its checks, before it has the device to itself and after
            for _ in 0..2 {
                drop(rig.question().await);
            }
            let on_the_wire = rig.question().await;
            let second = rig.ask("olga");
            drop(rig.question().await);
            let requests = AuditFilter { action: Some("write.request".into()), ..AuditFilter::default() };
            while rig.audit.tail(10, 0, &requests).len() < 2 {
                tokio::task::yield_now().await;
            }
            change(&rig.node, "olga");
            drop(on_the_wire);
            rig.questions.close();
            assert_eq!(first.await.unwrap().unwrap()["state"], "written", "{what}");
            let second = second.await.unwrap();
            if what == own.0 {
                assert_eq!((second.unwrap()["state"].as_str(), rig.sent()), (Some("written"), 2), "{what}");
            } else {
                assert_eq!((second.unwrap_err().code, rig.sent()), (Code::Account, 1), "{what}");
            }
        }
    }
}
