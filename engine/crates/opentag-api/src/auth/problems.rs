//! The refusals of the accounts as answers: each has a `reason` for programs beside its `detail` for people (RFC 0005 section 4).

use std::time::Duration;

use axum::http::{header, HeaderValue, StatusCode};
use opentag_core::accounts::Refused;

use crate::answer::Problem;

/// What a 401 asks for. No browser knows it, so none shows a dialog of its own and keeps what is typed there.
const CHALLENGE: HeaderValue = HeaderValue::from_static("OpenTag");

pub(super) fn unauthorized(reason: &str, text: impl Into<String>) -> Problem {
    Problem::because(StatusCode::UNAUTHORIZED, reason, text).with_header(header::WWW_AUTHENTICATE, CHALLENGE)
}

pub(super) fn session_ended() -> Problem {
    Refused::SignedOut.into()
}

pub(super) fn no_accounts(text: &str) -> Problem {
    Problem::because(StatusCode::FORBIDDEN, "no_accounts", text)
}

pub(super) fn try_later(wait: Duration) -> Problem {
    let seconds = wait.as_millis().div_ceil(1000) as u64;
    wait_for(seconds, format!("there were too many wrong passwords from this address: try again in {seconds} s"))
}

pub(super) fn too_many_at_once() -> Problem {
    wait_for(1, "too many logins of this user name wait for each other at this address: try again in 1 s".into())
}

fn wait_for(seconds: u64, text: String) -> Problem {
    Problem::because(StatusCode::TOO_MANY_REQUESTS, "try_later", text).with_header(header::RETRY_AFTER, seconds.into())
}

impl From<Refused> for Problem {
    fn from(refused: Refused) -> Self {
        let text = refused.to_string();
        let status = match &refused {
            Refused::SignedOut => return unauthorized("session_ended", text),
            Refused::BadName(_) => return Self::invalid(&["body", "name"], text),
            Refused::BadRole(_) => return Self::invalid(&["body", "name"], text),
            Refused::BadPassword(_) => return Self::invalid(&["body", "password"], text),
            Refused::Role | Refused::CommandLineOnly | Refused::NotTheirs(_) => StatusCode::FORBIDDEN,
            Refused::Unknown(_) | Refused::UnknownRole(_) => StatusCode::NOT_FOUND,
            Refused::NameTaken(_)
            | Refused::NotTheFirst
            | Refused::LastAdmin
            | Refused::FirstAdmin
            | Refused::OwnAccount
            | Refused::RoleTaken(_)
            | Refused::BuiltIn(_)
            | Refused::RoleInUse(_)
            | Refused::OwnRole
            | Refused::StationTaken(_) => StatusCode::CONFLICT,
            Refused::WrongCurrent => StatusCode::UNPROCESSABLE_ENTITY,
            Refused::Unreadable(_) | Refused::ReadOnly(_) | Refused::Busy(_) | Refused::NotRecorded(_) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
        };
        match refused.reason() {
            Some(reason) => Self::because(status, reason, text),
            None => Self::new(status, text),
        }
    }
}
