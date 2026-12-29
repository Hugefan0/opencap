//! Output streams (RFC 0006) and derived tags. The pure parts, none of which does I/O or reads a device:
//!
//! - [`pattern`]: the select patterns (`*`, `**`, `?`, `group:`, `device:`, `event:`);
//! - [`catalog`]: the tags a stream can see, the resolved selection and the `tag -> streams` index;
//! - [`trigger`]: the trigger state machines (`on_change` with deadband and heartbeat, `interval`, `quality_change`,
//!   `event`, `batch`, `any_of`), driven by a clock the caller passes in, so tests are exact and fast;
//! - [`frame`]: the frame a trigger hands to the shape step and its JSON form;
//! - [`template`]: level 1 shaping, `{{ }}` templates (restricted in-house renderer, D-216); [`units`]: the unit table;
//! - [`fields`]: named, typed fields instead of a program (D-683); [`table`]: the INSERT and the parameters of a SQL sink;
//! - [`shape`]: what every level of shaping returns, and level 1 itself; [`preview`]: the dry run of a stream;
//! - [`copy`]: the MQTT output of the node as streams (`copy_of`).
//!
//! The parts that run:
//!
//! - [`engine`]: the north plugin that turns the tag store's changes into messages and hands them to a sink;
//! - [`jq`] and [`script`]: levels 2 and 3 of the shape, each program on a thread of its own or in the script host;
//! - [`script_state`]: `ctx.state` kept in a file per stream;
//! - [`derived`]: the derived tags, with the script host that both use.
//!
//! What sends the messages is not here: MQTT goes through the link of `opentag-north`, and the senders for HTTP, files,
//! databases, Kafka and NATS are in `opentag-engine` (`streams/sinks/`).
//!
//! No stream, script or derived tag can write to a PLC: this crate depends on `opentag-core` and `opentag-north`, never on
//! a driver crate, `opentag-plctag-sys` or the `writes` feature (`no_write_path.rs` of `opentag-north`).

pub mod catalog;
pub mod copy;
pub mod derived;
pub mod engine;
pub mod fields;
pub mod frame;
pub mod jq;
pub mod pattern;
pub mod preview;
pub mod script;
pub mod script_state;
pub mod shape;
mod state_file;
pub mod table;
pub mod template;
pub mod trigger;
pub mod units;
