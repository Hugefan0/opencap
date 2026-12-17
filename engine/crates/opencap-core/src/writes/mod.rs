//! The write path (RFC 0002 phase 1, D-115). Compiled only with the `writes` cargo feature, which is not in
//! `default` and not in the release build: a build without it has no `Writer`, no pipeline and no route.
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
    AuditUnavailable,
    NoWriter,
    NotSent,
    DeviceRejected,
    UnknownOutcome,
    Cancelled,
}

impl Code {
    pub const ALL: [Code; 38] = [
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
            Code::AuditUnavailable => "write.audit_unavailable",
            Code::NoWriter => "write.no_writer",
            Code::NotSent => "write.not_sent",
            Code::DeviceRejected => "write.device_rejected",
            Code::UnknownOutcome => "write.unknown_outcome",
            Code::Cancelled => "write.cancelled",
        }
    }

    /// The HTTP status of a refusal (design note §7): 403 role, layer or standby, 404 unknown device or tag,
    /// 409 state, 422 validation, 429 rate limit, 503 audit unavailable.
    pub fn http_status(self) -> u16 {
        use Code::*;
        match self {
            NodeDisabled | Killswitch | Interface | DeviceDisabled | NoGrant | Role | Standby | SamePrincipal
            | NotRequester | Identity | Suspended => 403,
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
}

impl Refusal {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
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

    pub fn device(&self) -> &str {
        &self.device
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
    pub fn scale(&self) -> Option<&Scale> {
        self.scale.as_ref()
    }
}

/// What a [`Writer`] reports. A timeout after the frame went out is [`WriteOutcome::Unknown`], never a failure
/// (RFC 0002 §10): the read-back decides. There is no retry anywhere.
#[derive(Debug, Clone, PartialEq)]
pub enum WriteOutcome {
    /// The device acknowledged. `wire` is the protocol's status (`ok`, a function code, a CIP status).
    Written { wire: String },
    /// The device answered with an error (an exception code, a CIP status): it did not write.
    Rejected { wire: String },
    /// Nothing went on the wire (not connected, the frame could not be built).
    NotSent { reason: String },
    /// The frame went out and no answer came, or the connection was lost after sending.
    Unknown { reason: String },
}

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
}

/// What the pipeline needs from the engine around it (implemented by the poller, and by tests).
#[async_trait]
pub trait WriteHost: Send + Sync + 'static {
    /// The running config of a device, grants included.
    fn device(&self, id: &str) -> Option<Device>;
    /// The tag's current value in the store.
    fn tag_value(&self, device: &str, tag: &str) -> Option<TagValue>;
    /// False on a standby node (ADR-0012).
    fn is_active(&self) -> bool {
        true
    }
    fn config_revision(&self) -> String;
    /// The identity the device reports now over its open connection; `None` = not connected.
    async fn identity(&self, device: &str) -> Option<Map<String, Json>>;
    /// A reason the driver cannot write this tag's address (`BitInWord`: a bit inside a word, an array, a read-only
    /// area; `NoWriter`: the driver has no write capability), or `None`.
    fn address_refusal(&self, _device: &Device, _tag: &crate::config::Tag) -> Option<Refusal> {
        None
    }
    /// Send one approved frame through the device's channel (the wire lock) and its driver's [`Writer`].
    async fn send(&self, device: &str, frame: &WriteFrame) -> WriteOutcome;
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
