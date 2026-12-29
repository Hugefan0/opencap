//! What the clients of the OPC UA server write (RFC 0002 section 9): the server says who asks and with which value, the write pipeline
//! does the rest.

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use serde_json::{Map, Value};

use opentag_core::config::{Device, OpcUaServerCfg, Role, Tag};
use opentag_core::sync::rlock;
use opentag_core::writes::service::{is_granted_over_opcua, Caller, Principal, State, Via, WriteService};
use opentag_core::writes::{Code, Refusal, WriteHost};
use opentag_north_opcua::clientwrite::{Client, Refused, TagWriter, Why};

use super::Poller;

/// The role of a name, built in or the node's own, as it is now.
pub type RoleOf = Arc<dyn Fn(&str) -> Option<Role> + Send + Sync>;

/// The way of the OPC UA server to the write pipeline of its engine.
pub(super) struct Writer {
    engine: Weak<Poller>,
    /// The settings that the server was started with: its users and their roles.
    started_with: Arc<OpcUaServerCfg>,
}

impl Writer {
    /// `None` where the settings do not let the OPC UA server write.
    pub fn of(engine: &Poller, cfg: &OpcUaServerCfg) -> Option<Arc<dyn TagWriter>> {
        let writes = engine.writes_cfg();
        let is_on = writes.enabled && writes.interfaces.iter().any(|i| i == "opcua_server");
        is_on.then(|| {
            Arc::new(Self { engine: engine.me.clone(), started_with: Arc::new(cfg.clone()) }) as Arc<dyn TagWriter>
        })
    }

    fn role(&self, name: &str) -> Option<Role> {
        let engine = self.engine.upgrade()?;
        engine.write_roles.get().and_then(|role_of| role_of(name))
    }

    fn pipeline(&self) -> Option<(Arc<WriteService>, RoleOf)> {
        let engine = self.engine.upgrade()?;
        Some((engine.write_service.get()?.clone(), engine.write_roles.get()?.clone()))
    }
}

/// A client and the role that it writes with.
struct Asking {
    client: Arc<Client>,
    role: Option<Role>,
    role_of: RoleOf,
    engine: Weak<Poller>,
    started_with: Arc<OpcUaServerCfg>,
}

impl Asking {
    fn role_now(client: &Client, role_of: &RoleOf) -> Option<Role> {
        client.role().and_then(|name| role_of(name))
    }
}

impl std::fmt::Debug for Asking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.client.fmt(f)
    }
}

impl Caller for Asking {
    fn stands(&self) -> Result<(), Refusal> {
        self.client.stands().map_err(|Refused { why, message }| {
            Refusal::new(if why == Why::Denied { Code::Account } else { Code::Cancelled }, message)
        })?;
        // a reload stops this server only after the channels: until then a user who has lost their role is still in it
        let is_current = |engine: Arc<Poller>| rlock(&engine.loaded).poller.opcua_server == *self.started_with;
        if !self.engine.upgrade().is_some_and(is_current) {
            return Err(Refusal::new(
                Code::Cancelled,
                "the settings of the OPC UA server have changed, and it starts again",
            ));
        }
        if self.role.is_some() && Self::role_now(&self.client, &self.role_of) == self.role {
            return Ok(());
        }
        Err(Refusal::new(Code::Account, format!("the role of {} has changed or is gone", self.client.name())))
    }

    fn identity(&self) -> Map<String, Value> {
        self.client.identity().clone()
    }
}

#[async_trait]
impl TagWriter for Writer {
    fn is_writable(&self, device: &Device, tag: &Tag) -> bool {
        is_granted_over_opcua(None, device, tag)
            && self.engine.upgrade().is_some_and(|engine| engine.address_refusal(device, tag).is_none())
    }

    fn may_write(&self, role: &str, device: &Device, tag: &Tag) -> bool {
        self.role(role).is_some_and(|role| is_granted_over_opcua(Some(&role), device, tag))
    }

    async fn write(
        &self,
        client: Arc<Client>,
        device: &str,
        tag: &str,
        value: Result<Value, Refused>,
    ) -> Result<(), Refused> {
        let Some((pipeline, role_of)) = self.pipeline() else {
            return Err(Refused::new(Why::NotNow, "the node starts or stops"));
        };
        let role = Asking::role_now(&client, &role_of);
        let (engine, started_with) = (self.engine.clone(), self.started_with.clone());
        let asking = Asking { client: client.clone(), role, role_of, engine, started_with };
        let who = Principal {
            name: client.name().into(),
            person: 0,
            // who has none may do nothing with it: the server has refused them, or the check below does
            role: role.unwrap_or(Role::Viewer),
            client: client.application().into(),
            via: Via::OpcUa(Arc::new(asking)),
        };
        let value = match (value, &role) {
            (Ok(_), None) => {
                Err(Refused::new(Why::Denied, "there is no role of the name in the settings of the server"))
            }
            (value, _) => value,
        };
        let done = match value {
            Ok(value) => pipeline.write_at_once(&who, device, tag, &value).await,
            Err(Refused { why, message }) => {
                Err(pipeline.turn_away(&who, device, tag, Refusal::new(code_of(why), message)))
            }
        };
        match done {
            Ok(State::Written) => Ok(()),
            Ok(State::ReadBackMismatch) => {
                Err(Refused::new(Why::NotTaken, "it was written, and the device has another value after it"))
            }
            Ok(_) => Err(Refused::new(Why::NoAnswer, "the outcome is unknown")),
            Err(refusal) => Err(Refused::new(why_of(refusal.code), refusal.message)),
        }
    }
}

/// The reason in the audit log for what the server itself refuses.
fn code_of(why: Why) -> Code {
    match why {
        Why::NotWritable => Code::NoGrant,
        Why::Type => Code::Type,
        Why::NotSupported => Code::BadRequest,
        _ => Code::Role,
    }
}

fn why_of(code: Code) -> Why {
    match code {
        Code::NoGrant
        | Code::NoWriter
        | Code::BitInWord
        | Code::DeviceDisabled
        | Code::NodeDisabled
        | Code::Interface => Why::NotWritable,
        Code::UnknownDevice | Code::UnknownTag => Why::Gone,
        Code::Role | Code::Account | Code::Suspended | Code::SamePrincipal | Code::NotRequester => Why::Denied,
        Code::Type => Why::Type,
        Code::BadRequest => Why::NotSupported,
        Code::Range | Code::Scale | Code::NotAllowed | Code::Step => Why::Range,
        Code::Killswitch
        | Code::Standby
        | Code::MaintenanceClosed
        | Code::Interlock
        | Code::InterlockUnknown
        | Code::Stale
        | Code::Identity
        | Code::State
        | Code::Token
        | Code::Expired
        | Code::Replay
        | Code::Cancelled => Why::NotNow,
        Code::RateTag | Code::RateDevice | Code::RatePrincipal | Code::RateNode => Why::TooMany,
        Code::AuditUnavailable => Why::NotRecorded,
        Code::NotSent => Why::NotSent,
        Code::DeviceRejected => Why::Rejected,
        Code::UnknownOutcome => Why::NoAnswer,
    }
}
