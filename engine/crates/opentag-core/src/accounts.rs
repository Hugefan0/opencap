//! User accounts (RFC 0005): who may sign in to the web UI and the API, and as what.
//!
//! [`Accounts`] is what a running engine holds, and what the command line opens for one change. They share the file `users.json`
//! under a lock, so each is told what the other did:
//!
//! - `name` and `password` have the rules for the two, `edit` those for changing an account: what a change does and who may do it.
//! - `file` is what `users.json` says, `place` where it is and whose.
//! - `start` makes accounts of the API tokens of before and of `OPENTAG_ADMIN_PASSWORD`; `tokens_left` is what to say about a token
//!   that is still in `node.yaml` or in the environment, and `facts` what decides which of the sentences are true.
//!
//! Sessions, the waiting after wrong passwords and the routes belong to the API and are not here.

mod edit;
mod facts;
mod file;
pub mod name;
mod note;
pub mod password;
mod place;
mod refused;
mod registry;
mod start;
pub mod tokens_left;

pub use edit::{By, NewAccount, Patch, STATION_RENAME};
pub use file::{Account, OwnRole};
pub use note::Note;
pub use password::Cost;
pub use place::{Place, LOCK_WAIT, USERS_FILE};
pub use refused::Refused;
pub use registry::{Accounts, Edited, Overview, Record, Refreshed};
pub use start::ADMIN_PASSWORD_ENV;

/// For every message about a node without an admin.
pub fn how_to_make_an_admin(config_dir: &std::path::Path) -> String {
    let dir = config_dir.display();
    format!("Make one on this computer: opentag-engine user add <name> --role admin --config {dir}")
}
