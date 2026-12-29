//! Why a change of the accounts was not made. The text is for people; [`Refused::reason`] is the word for programs (RFC 0005
//! section 4).

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// Whoever asks is signed in no more, or their account is another one by now.
    SignedOut,
    /// Whoever asks may not change accounts.
    Role,
    /// `api.manage_users: command_line`.
    CommandLineOnly,
    /// No account has this name.
    Unknown(String),
    NameTaken(String),
    /// The first login, and there are accounts.
    NotTheFirst,
    /// It would take the only enabled admin away.
    LastAdmin,
    /// There is no enabled admin, and there would still be none.
    FirstAdmin,
    /// Over the API nobody deletes or disables themselves or gives themselves another role.
    OwnAccount,
    WrongCurrent,
    /// It is about permissions that whoever asks does not have; their names.
    NotTheirs(Vec<&'static str>),
    UnknownRole(String),
    RoleTaken(String),
    /// A role that is built in stays as it is.
    BuiltIn(String),
    /// These accounts have the role.
    RoleInUse(Vec<String>),
    /// Nobody changes the role they have themselves.
    OwnRole,
    /// Accounts have access at a station of this name already, which the project does not have yet.
    StationTaken(String),
    BadRole(String),
    BadName(String),
    BadPassword(String),
    /// The file cannot be read or understood; why, with its path.
    Unreadable(String),
    /// The file cannot be written; why, with its path.
    ReadOnly(String),
    /// Somebody else has been changing the accounts for too long; the path of the lock.
    Busy(String),
    /// The audit log cannot be written.
    NotRecorded(String),
}

impl Refused {
    /// What an answer of the API gives as its `reason`, where the RFC has one.
    pub fn reason(&self) -> Option<&'static str> {
        Some(match self {
            Self::SignedOut => "session_ended",
            Self::Role => "role",
            Self::CommandLineOnly => "command_line",
            Self::NameTaken(_) => "name_taken",
            Self::LastAdmin => "last_admin",
            Self::FirstAdmin => "first_admin",
            Self::OwnAccount => "own_account",
            Self::WrongCurrent => "wrong_current",
            Self::NotTheirs(_) => "not_yours",
            Self::UnknownRole(_) => "unknown_role",
            Self::RoleTaken(_) => "role_taken",
            Self::BuiltIn(_) => "built_in",
            Self::RoleInUse(_) => "role_in_use",
            Self::OwnRole => "own_role",
            Self::StationTaken(_) => "station_taken",
            Self::Unreadable(_) => "accounts_unreadable",
            Self::ReadOnly(_) | Self::Busy(_) => "accounts_read_only",
            Self::NotRecorded(_) => "not_recorded",
            Self::Unknown(_) | Self::NotTheFirst | Self::BadName(_) | Self::BadPassword(_) | Self::BadRole(_) => {
                return None;
            }
        })
    }
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SignedOut => f.write_str("the session has ended, or the account was changed: sign in again"),
            Self::Role => f.write_str("changing accounts and roles needs the permission users.manage"),
            Self::CommandLineOnly => f.write_str(
                "accounts are changed with `opentag-engine user` on the computer of the engine only (api.manage_users in node.yaml)",
            ),
            Self::Unknown(name) => write!(f, "there is no account {name:?}"),
            Self::NameTaken(name) => write!(f, "there is an account {name} already"),
            Self::NotTheFirst => f.write_str("there are accounts already: sign in"),
            Self::LastAdmin => f.write_str("this is the only enabled admin: there has to be another one first"),
            Self::FirstAdmin => f.write_str("there is no enabled admin: make one before anything else"),
            Self::OwnAccount => f.write_str("nobody can do this to their own account: another admin has to"),
            Self::WrongCurrent => f.write_str("the current password is not right"),
            Self::NotTheirs(names) => write!(
                f,
                "nobody gives, changes or takes away what they may not do themselves: {}. `opentag-engine user` can, on the computer of \
                 the engine",
                names.join(", ")
            ),
            Self::UnknownRole(name) => write!(f, "there is no role {name:?}"),
            Self::RoleTaken(name) => write!(f, "there is a role {name} already"),
            Self::BuiltIn(name) => write!(f, "{name} is built in and stays as it is: make another role"),
            Self::RoleInUse(who) => write!(f, "accounts have this role: {}. Give them another one first", who.join(", ")),
            Self::OwnRole => f.write_str("nobody can change the role they have themselves: somebody else has to"),
            Self::StationTaken(name) => write!(
                f,
                "accounts have access to a station {name:?} already, though there is none: take that away first, or choose another name"
            ),
            Self::BadRole(why) => f.write_str(why),
            Self::BadName(why) | Self::BadPassword(why) => f.write_str(why),
            Self::Unreadable(why) | Self::ReadOnly(why) => f.write_str(why),
            Self::Busy(lock) => {
                write!(f, "another program has been changing the accounts for some seconds ({lock}): try again")
            }
            // also for who only looks whether they could be changed
            Self::NotRecorded(why) => {
                write!(f, "the accounts cannot be changed while the audit log cannot be written: {why}")
            }
        }
    }
}

impl std::error::Error for Refused {}
