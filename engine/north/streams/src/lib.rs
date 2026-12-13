//! Output streams (RFC 0006). This crate starts with the pure parts, none of which does I/O or reads a device:
//!
//! - [`pattern`]: the select patterns (`*`, `**`, `?`, `group:`, `device:`, `event:`);
//! - [`catalog`]: the tags a stream can see, the resolved selection and the `tag -> streams` index;
//! - [`trigger`]: the trigger state machines (`on_change` with deadband and heartbeat, `interval`, `quality_change`,
//!   `event`, `batch`, `any_of`), driven by a clock the caller passes in, so tests are exact and fast;
//! - [`frame`]: the frame a trigger hands to the shape step and its JSON form;
//! - [`template`]: level 1 shaping, `{{ }}` templates (restricted in-house renderer, D-216); [`units`]: the unit table.
//!
//! No stream, script or derived tag can write to a PLC: this crate depends on `opencap-core` only, never on a driver
//! crate, `opencap-plctag-sys` or the `writes` feature (`tests/no_write_path.rs`).

pub mod catalog;
pub mod derived;
pub mod engine;
pub mod frame;
pub mod jq;
pub mod pattern;
pub mod preview;
pub mod script;
pub mod shape;
pub mod template;
pub mod trigger;
pub mod units;
