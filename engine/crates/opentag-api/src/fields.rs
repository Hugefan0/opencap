//! The fields of a small JSON document, for the routes that have no model in the configuration: the login, the accounts and the
//! search for devices. No answer from here says what was in a field, which can be a password.

use serde_json::{Map, Value};

use crate::answer::Problem;
use crate::extract::JsonBody;

/// What is left of the document: each field is taken once.
pub(crate) struct Fields(Map<String, Value>);

impl Fields {
    pub fn of(body: &[u8]) -> Result<Self, Problem> {
        match JsonBody::parse(body)? {
            Value::Object(fields) => Ok(Self(fields)),
            _ => Err(Problem::invalid(&["body"], "send a JSON object")),
        }
    }

    /// `None` for a field that is left out or `null`; 422 when `parse` does not take it, which wants `what`.
    pub fn take<T>(
        &mut self,
        name: &str,
        what: &str,
        parse: impl FnOnce(&Value) -> Option<T>,
    ) -> Result<Option<T>, Problem> {
        match self.0.remove(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => {
                let taken = parse(&value).map(Some);
                taken.ok_or_else(|| Problem::invalid(&["body", name], format!("{name} has to be {what}")))
            }
        }
    }

    pub fn text(&mut self, name: &str) -> Result<Option<String>, Problem> {
        self.take(name, "text", |value| value.as_str().map(str::to_string))
    }

    pub fn flag(&mut self, name: &str) -> Result<Option<bool>, Problem> {
        self.take(name, "true or false", Value::as_bool)
    }

    /// Every field has been taken: one that nobody knows could be a typing error in what matters.
    pub fn end(self) -> Result<(), Problem> {
        match self.0.keys().next() {
            None => Ok(()),
            Some(name) => Err(Problem::invalid(&["body", name], "there is no such field here")),
        }
    }
}

/// 422 for a field that is not there.
pub(crate) fn required<T>(name: &str, value: Option<T>) -> Result<T, Problem> {
    value.ok_or_else(|| Problem::invalid_as("missing", &["body", name], format!("{name} is required")))
}
