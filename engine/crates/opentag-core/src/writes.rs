//! The write path (RFC 0002, D-115). Compiled only with the `writes` cargo feature, which is in the default features of
//! `opentag-engine` and so in every release build (D-420). A build without it has no `Writer`, no pipeline and no
//! route.
//!
//! Compiled in is not switched on: a write needs the node (`writes.enabled` and the interface in `node.yaml`), the
//! device (its switch and pinned identity) and the tag (its grant) to allow it, and none of them does by default.
//!
//! - [`Writer`] is a capability a driver may have, separate from `Driver` (RFC 0002 §10). The only way to get a
//!   [`WriteFrame`] is the pipeline in [`service`], so a driver cannot be asked to write a value nobody approved.
//! - [`validate`]: type, range, inverse scaling, allowed set (RFC 0002 §5). [`interlock`]: `TAG == value && ...`.
//!   [`limits`]: the rate limits and the suspension (§6).
//! - [`service::WriteService`]: the one pipeline every request goes through, the confirmation and two-person
//!   state machine (§7), the kill switch (§13) and the maintenance windows (§8). Every attempt and outcome is
//!   audited before it matters (§11); an audit line that cannot be written stops the write.

pub mod interlock;
pub mod limits;
pub mod service;
pub mod validate;

use std::future::Future;
use std::pin::Pin;

use async_trait::async_trait;
use serde_json::{Map, Value as Json};

use crate::config::{Device, Scale};
use crate::value::{TagValue, Value};

/// Every refusal the pipeline can give. `as_str()` is the stable code in the API answer and the audit line, and
/// is in `reasons::WRITE` (a test checks both lists agree).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Code {
    NodeDisabled,
    Killswitch,
    Interface,
    DeviceDisabled,
    NoGrant,
    Role,
    Standby,
    UnknownDevice,
    UnknownTag,
    Type,
    Range,
    Scale,
    NotAllowed,
    BitInWord,
    Step,
    Stale,
    Interlock,
    InterlockUnknown,
    MaintenanceClosed,
    RateTag,
    RateDevice,
    RatePrincipal,
    RateNode,
    Suspended,
    Replay,
    BadRequest,
    Identity,
    Token,
    State,
    Expired,
    SamePrincipal,
    NotRequester,
    Account,
    AuditUnavailable,
    NoWriter,
    NotSent,
    DeviceRejected,
    UnknownOutcome,
    Cancelled,
}

impl Code {
    pub const ALL: [Code; 39] = [
        Code::NodeDisabled,
        Code::Killswitch,
        Code::Interface,
        Code::DeviceDisabled,
        Code::NoGrant,
        Code::Role,
        Code::Standby,
        Code::UnknownDevice,
        Code::UnknownTag,
        Code::Type,
        Code::Range,
        Code::Scale,
        Code::NotAllowed,
        Code::BitInWord,
        Code::Step,
        Code::Stale,
        Code::Interlock,
        Code::InterlockUnknown,
        Code::MaintenanceClosed,
        Code::RateTag,
        Code::RateDevice,
        Code::RatePrincipal,
        Code::RateNode,
        Code::Suspended,
        Code::Replay,
        Code::BadRequest,
        Code::Identity,
        Code::Token,
        Code::State,
        Code::Expired,
        Code::SamePrincipal,
        Code::NotRequester,
        Code::Account,
        Code::AuditUnavailable,
        Code::NoWriter,
        Code::NotSent,
        Code::DeviceRejected,
        Code::UnknownOutcome,
        Code::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Code::NodeDisabled => "write.node_disabled",
            Code::Killswitch => "write.killswitch",
            Code::Interface => "write.interface",
            Code::DeviceDisabled => "write.device_disabled",
            Code::NoGrant => "write.no_grant",
            Code::Role => "write.role",
            Code::Standby => "write.standby",
            Code::UnknownDevice => "write.unknown_device",
            Code::UnknownTag => "write.unknown_tag",
            Code::Type => "write.type",
            Code::Range => "write.range",
            Code::Scale => "write.scale",
            Code::NotAllowed => "write.not_allowed",
            Code::BitInWord => "write.bit_in_word",
            Code::Step => "write.step",
            Code::Stale => "write.stale",
            Code::Interlock => "write.interlock",
            Code::InterlockUnknown => "write.interlock_unknown",
            Code::MaintenanceClosed => "write.maintenance_closed",
            Code::RateTag => "write.rate_tag",
            Code::RateDevice => "write.rate_device",
            Code::RatePrincipal => "write.rate_principal",
            Code::RateNode => "write.rate_node",
            Code::Suspended => "write.suspended",
            Code::Replay => "write.replay",
            Code::BadRequest => "write.bad_request",
            Code::Identity => "write.identity",
            Code::Token => "write.token",
            Code::State => "write.state",
            Code::Expired => "write.expired",
            Code::SamePrincipal => "write.same_principal",
            Code::NotRequester => "write.not_requester",
            Code::Account => "write.account",
            Code::AuditUnavailable => "write.audit_unavailable",
            Code::NoWriter => "write.no_writer",
            Code::NotSent => "write.not_sent",
            Code::DeviceRejected => "write.device_rejected",
            Code::UnknownOutcome => "write.unknown_outcome",
            Code::Cancelled => "write.cancelled",
        }
    }

    /// The HTTP status of a refusal (`docs/plan/writes-phase1-design.md` §7): 403 role, account, layer or standby, 404 unknown
    /// device or tag, 409 state, 422 validation, 429 rate limit, 503 audit unavailable.
    pub fn http_status(self) -> u16 {
        use Code::*;
        match self {
            NodeDisabled | Killswitch | Interface | DeviceDisabled | NoGrant | Role | Standby | SamePrincipal
            | NotRequester | Account | Identity | Suspended => 403,
            UnknownDevice | UnknownTag => 404,
            Replay | Token | State | Expired | Cancelled => 409,
            Type | Range | Scale | NotAllowed | BitInWord | Step | Stale | Interlock | InterlockUnknown
            | MaintenanceClosed | BadRequest => 422,
            RateTag | RateDevice | RatePrincipal | RateNode => 429,
            AuditUnavailable => 503,
            NoWriter | NotSent | DeviceRejected | UnknownOutcome => 502,
        }
    }
}

/// A refusal: the code and a sentence for the person who asked.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub code: Code,
    pub message: String,
    /// The audit log has its line already: `write.done`, after `write.sending`, or `write.cancelled`.
    recorded: bool,
}

impl Refusal {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), recorded: false }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

/// What a driver sends: one approved value for one tag. There is no public constructor outside this module
/// tree: [`service`] builds it after every check passed, and a driver reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct WriteFrame {
    device: String,
    tag: String,
    address: String,
    dtype: crate::config::DType,
    raw: Value,
    scale: Option<Scale>,
}

impl WriteFrame {
    pub(crate) fn new(device: &Device, tag: &crate::config::Tag, raw: Value) -> Self {
        Self {
            device: device.id.clone(),
            tag: tag.name.clone(),
            address: tag.address.clone(),
            dtype: tag.dtype,
            raw,
            scale: tag.scale.as_deref().cloned(),
        }
    }

    /// A frame that no check approved, for the **tests** of a driver's `Writer` (they cannot run the pipeline
    /// without a device). Production code never calls it: `the_writer_capability_exists_only_in_the_writes_module`
    /// fails the build if a `src/` directory does.
    #[doc(hidden)]
    pub fn unchecked_for_tests(device: &Device, tag: &crate::config::Tag, raw: Value) -> Self {
        Self::new(device, tag, raw)
    }

    pub fn tag(&self) -> &str {
        &self.tag
    }
    /// The tag's address exactly as configured: a driver builds its frame only from this.
    pub fn address(&self) -> &str {
        &self.address
    }
    pub fn dtype(&self) -> crate::config::DType {
        self.dtype
    }
    /// The value as the device holds it (after inverse scaling).
    pub fn raw(&self) -> &Value {
        &self.raw
    }
}

/// What a [`Writer`] reports. A timeout after the frame went out is [`WriteOutcome::Unknown`], never a failure
/// (RFC 0002 §10): the read-back decides. There is no retry anywhere.
#[derive(Debug, Clone, PartialEq)]
pub enum WriteOutcome {
    /// The device acknowledged. `wire` is the protocol's status (`ok`, a function code, a CIP status).
    Written { wire: String },
    /// The device answered with an error (an exception code, a CIP status) that says that it did not write.
    Rejected { wire: String },
    /// Nothing went on the wire (not connected, the frame could not be built, the line stayed busy).
    NotSent { reason: String },
    /// The frame went out and no answer came, the connection was lost after sending, or the answer leaves it open.
    Unknown { reason: String },
}

/// The last look (D-753): whoever has the wire of the device asks once more whether the write may go out, directly before the
/// frame and with no `await` in between. An `Err` says that nothing may be sent, and why.
#[derive(Clone, Copy)]
pub struct Look<'a> {
    /// Everything that can be asked without the device, which is given as its sender knows it. A reload that is putting its devices in
    /// place can hold this up.
    pub checks: &'a (dyn Fn(&Device) -> Result<(), Refusal> + Send + Sync),
    /// What stops every write from one moment to the next: a switch, the role of the node, its lease. It waits for nobody.
    pub switches: &'a (dyn Fn() -> Result<(), Refusal> + Send + Sync),
}

impl Look<'_> {
    /// The switches come last: whatever held the checks up, a switch that was thrown by then counts.
    pub fn take(&self, device: &Device) -> Result<(), Refusal> {
        (self.checks)(device)?;
        (self.switches)()
    }
}

/// A frame that is ready to go out: nothing of it has been sent, and nothing is when this is dropped.
pub type Sending<'a> = Pin<Box<dyn Future<Output = WriteOutcome> + Send + 'a>>;

/// The write capability of a driver (RFC 0002 §10): separate from `Driver`, whose trait has no write method.
/// A driver exposes it through `Driver::as_writer` in a build with the `writes` feature.
#[async_trait]
pub trait Writer: Send {
    /// A reason this driver cannot write `tag` (its address is a bit in a word, an array, a read-only area ...), or
    /// `None`. Pure: nothing is sent. The pipeline asks before it validates a value.
    fn refusal(&self, _tag: &crate::config::Tag) -> Option<String> {
        None
    }

    /// One attempt, never retried. The frame carries the address of a tag the pipeline approved; anything else is
    /// refused before the socket.
    async fn write(&mut self, frame: &WriteFrame) -> WriteOutcome;

    /// Wait for everything the frame has to wait for before it can go out; what is returned sends it at once. The last look is
    /// taken in between ([`Look`]), so a driver whose [`write`](Self::write) waits for something first, such as a serial line that it
    /// shares, does that here. `Err`: it cannot be sent, and why.
    async fn prepare<'a>(&'a mut self, frame: &'a WriteFrame) -> Result<Sending<'a>, String> {
        Ok(self.write(frame))
    }
}

/// What the pipeline needs from the engine around it (implemented by the engine, and by tests).
#[async_trait]
pub trait WriteHost: Send + Sync + 'static {
    /// The running config of a device, grants included, and the revision of the project it is from, both of one moment: a reload comes
    /// before that or after it (D-754). While one is being applied this is what runs before it.
    fn running(&self, id: &str) -> (String, Option<Device>);
    /// The ids of the devices that run and have a tag with a write grant.
    fn devices_with_grants(&self) -> Vec<String>;
    /// The device alone, for whoever does not name its revision.
    fn device(&self, id: &str) -> Option<Device> {
        self.running(id).1
    }
    /// The tag's current value in the store, if whoever polls the device now has read it. After a reload the store still has what was
    /// read before, perhaps at another address or from another PLC, and no write may rest on that (D-754).
    fn tag_value(&self, device: &str, tag: &str) -> Option<TagValue>;
    /// False on a standby node (ADR-0012).
    fn is_active(&self) -> bool {
        true
    }
    /// The revision of the project that is loaded.
    fn config_revision(&self) -> String;
    /// The identity the device reports now over its open connection; `None` = not connected.
    async fn identity(&self, device: &str) -> Option<Map<String, Json>>;
    /// A reason the driver cannot write this tag's address (`BitInWord`: a bit inside a word, an array, a read-only
    /// area; `NoWriter`: the driver has no write capability), or `None`.
    fn address_refusal(&self, _device: &Device, _tag: &crate::config::Tag) -> Option<Refusal> {
        None
    }
    /// Send one approved frame through the device's channel (the wire lock) and its driver's [`Writer`]. It takes `look` when
    /// it has the wire, directly before the frame ([`Look`]). `Err`: the look, or something else it knows of, was against it.
    async fn send(&self, device: &str, frame: &WriteFrame, look: Look<'_>) -> Result<WriteOutcome, Refusal>;
    /// Read the tag right now (an immediate read of the device); `None` = could not.
    async fn read_back(&self, device: &str, tag: &str) -> Option<TagValue>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_code_is_a_reason() {
        assert_eq!(Code::ALL.len(), crate::reasons::WRITE.len());
        for c in Code::ALL {
            assert!(crate::reasons::WRITE.contains(&c.as_str()), "{} is not in reasons::WRITE", c.as_str());
            assert!(crate::reasons::is_reason(c.as_str()));
            assert!(matches!(c.http_status(), 403 | 404 | 409 | 422 | 429 | 502 | 503), "{}", c.as_str());
        }
        let mut names: Vec<&str> = Code::ALL.iter().map(|c| c.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), Code::ALL.len(), "two codes share a name");
    }
}
