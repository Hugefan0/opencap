//! The `If-Match` check of a change to the configuration: it names the revision it was made against.

/// Why a write was not made.
#[derive(Debug, PartialEq, Eq)]
pub enum WriteError {
    /// No `If-Match` header (428).
    PreconditionRequired,
    /// `If-Match` names a revision that is not the current one (412).
    PreconditionFailed { current: String },
}

impl WriteError {
    pub fn status(&self) -> u16 {
        match self {
            Self::PreconditionRequired => 428,
            Self::PreconditionFailed { .. } => 412,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::PreconditionRequired => "If-Match required: send the revision from your last read \
                 (GET /api/v1/project/status gives the current one)"
                .into(),
            Self::PreconditionFailed { current } => {
                format!("the configuration changed since you read it (the revision is now {current}); read it again")
            }
        }
    }
}

/// The revision an `If-Match` header names: quotes and a weak `W/` prefix are dropped, as for the ETag.
pub fn if_match_revision(header: Option<&str>) -> Option<String> {
    let h = header?.trim();
    let h = h.strip_prefix("W/").unwrap_or(h).trim().trim_matches('"').trim();
    (!h.is_empty()).then(|| h.to_string())
}

/// 428 without `If-Match`, 412 when it is not `current`. `*` is not accepted: a write names the
/// revision it was made against.
pub fn check_if_match(header: Option<&str>, current: &str) -> Result<(), WriteError> {
    match if_match_revision(header) {
        None => Err(WriteError::PreconditionRequired),
        Some(r) if r == current => Ok(()),
        Some(_) => Err(WriteError::PreconditionFailed { current: current.to_string() }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn if_match_is_428_without_and_412_when_stale() {
        assert_eq!(check_if_match(None, "abc"), Err(WriteError::PreconditionRequired));
        assert_eq!(check_if_match(Some("  "), "abc"), Err(WriteError::PreconditionRequired));
        assert_eq!(
            check_if_match(Some("\"old\""), "abc"),
            Err(WriteError::PreconditionFailed { current: "abc".into() })
        );
        assert_eq!(check_if_match(Some("*"), "abc").unwrap_err().status(), 412);
        for ok in ["abc", "\"abc\"", "W/\"abc\"", " \"abc\" "] {
            assert_eq!(check_if_match(Some(ok), "abc"), Ok(()), "{ok}");
        }
        assert_eq!(WriteError::PreconditionRequired.status(), 428);
    }
}
