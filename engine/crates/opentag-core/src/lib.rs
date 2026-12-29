//! opentag engine core: configuration (`project.json` and `node.yaml`), value model, tag store and change-event bus,
//! health, scheduler, driver trait, channel worker and the write path.
//!
//! See `docs/architecture/` for the design and `docs/decisions.md` for the reason behind each behaviour rule. What goes
//! on the wire and into the payloads is pinned by the vectors in `tests/conformance/`.

pub mod accounts;
pub mod chunks;
pub mod client_rates;
pub mod config;
pub mod decode;
pub mod device_time;
pub mod discover;
pub mod driver;
pub mod dtypes;
pub mod dynamic;
pub mod estimate;
pub mod eventlog;
pub mod health;
pub mod metrics;
pub mod net;
pub mod params;
mod path;
pub mod push;
pub mod pyfmt;
pub mod reasons;
pub mod registry;
pub mod scheduler;
pub mod secrets;
pub mod store;
pub mod system_tags;
pub mod text;
pub mod time;
pub mod turn;
pub mod value;
mod wire;
pub mod worker;
#[cfg(feature = "writes")]
pub mod writes;

pub use opentag_shared::{files, sync};

/// `opentag-<version>`: the `FirmVersion` of the payloads, and the version `/health` and a config export show.
pub const FIRM_VERSION: &str = concat!("opentag-", env!("CARGO_PKG_VERSION"));
