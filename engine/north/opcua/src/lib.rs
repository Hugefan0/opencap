//! OPC UA server for the opentag tag store (#50, D-123): the tags as a read-only, KEPServerEX-style
//! address space, on async-opcua (MPL-2.0).
//!
//! ```text
//! Objects/<channel>/<device>/<group>/.../<tag>     ns=2;s=<channel>.<device>.<group>...<tag>
//! ```
//!
//! A tag name's dots are its tag-group path (`LTI002.Pv` -> folder `LTI002`, variable `Pv`), as in
//! KEPServerEX, so an existing client only changes the endpoint URL. The tag namespace is the first
//! one registered after the server's own, so it is `ns=2`.
//!
//! Values are copied from the tag store when the change bus reports them; the SourceTimestamp is the
//! store's `source_ts`; the StatusCode follows ADR-0006 ([`values::status_code`]).
//!
//! Read-only (ADR-0008) unless the engine gives it a way to write ([`OpcUaNorth::with_writer`], RFC 0002 phase 2, [`clientwrite`]): then
//! the tags with a grant for this server are `CurrentWrite` too, for the users whose role the grant names. Every other variable is
//! `CurrentRead`, and the server refuses method calls, history updates and node management for every session (tests in `tests/`).
//!
//! The alarms of the node are served as OPC UA Alarms and Conditions events, with `ConditionRefresh`, when the plugin is
//! given the alarm service ([`OpcUaNorth::with_alarms`], [`conditions`]); acknowledging stays on the alarm page and API.

pub mod address;
pub mod auth;
pub mod client_rates;
pub mod clientwrite;
pub mod conditions;
pub mod config;
pub mod dynamic;
mod lost;
pub mod manager;
pub mod pki;
pub mod server;
pub mod status;
pub mod trace;
pub mod translate;
pub mod trust;
pub mod values;

pub use server::OpcUaNorth;
pub use status::OpcUaStatus;

/// The agent name and plugin kind.
pub const KIND: &str = "opcua";
