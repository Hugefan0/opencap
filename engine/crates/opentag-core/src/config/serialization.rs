//! Channels that share one medium (CH-14, D-768): the name of their group, and who has the next turn. The turns are in
//! `crate::turn`. Pure.

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

/// The setting of a channel that names its group.
pub const GROUP: &str = "serialization_group";
const MAX_CHARS: usize = 64;

/// `serialization_mode` of a node: which channel of a group has the next turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerializationMode {
    /// One after the other.
    #[default]
    LoadBalanced,
    /// First the one with a read-once or a write under way.
    Priority,
}

impl SerializationMode {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// What is wrong with the name of a group: two channels are in one group when the names are the same, so a name that only looks
/// the same is refused.
pub(super) fn fault(group: &str) -> Option<String> {
    let bad = group.is_empty()
        || group.trim() != group
        || group.chars().count() > MAX_CHARS
        || group.chars().any(char::is_control);
    bad.then(|| {
        format!(
            "{GROUP} must be 1 to {MAX_CHARS} characters without a space at either end (got {})",
            crate::pyfmt::py_repr_str(group)
        )
    })
}

/// [`fault`] for an edit that sets or changes the group. A value of the wrong JSON type is left to the model.
pub(super) fn edit_fault(new: &Json, old: Option<&Json>) -> Option<String> {
    let changed = old.is_none_or(|o| o.get(GROUP) != new.get(GROUP));
    new[GROUP].as_str().filter(|_| changed).and_then(fault)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_group_has_a_name_that_can_be_told_from_another() {
        for (name, ok) in [("Radio 1", true), ("", false), ("Radio ", false), (" ", false), ("a\nb", false)] {
            assert_eq!(fault(name).is_none(), ok, "{name:?}");
        }
        assert!(fault(&"x".repeat(64)).is_none() && fault(&"x".repeat(65)).is_some());
        let old = json!({"serialization_group": "x "});
        assert!(edit_fault(&old, Some(&old)).is_none(), "an edit is judged on what it changes");
        assert!(edit_fault(&old, None).is_some());
        assert!(edit_fault(&json!({"serialization_group": null}), Some(&old)).is_none());
    }
}
