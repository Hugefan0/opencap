//! The query of a request.

use std::collections::HashMap;
use std::ops::RangeInclusive;

use axum::extract::{FromRequestParts, Query};
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};

use opentag_core::config::reader::{CollectionQuery, MAX_LIMIT};

use crate::answer::Problem;

/// The parameters of a request, by name. As an argument of a handler it takes the query; it never refuses one.
pub(crate) struct Params(HashMap<String, Vec<String>>);

impl<S: Send + Sync> FromRequestParts<S> for Params {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Response> {
        let query = Query::<Vec<(String, String)>>::from_request_parts(parts, state).await;
        let Query(sent) = query.map_err(IntoResponse::into_response)?;
        let mut params = HashMap::<_, Vec<_>>::new();
        for (name, value) in sent {
            params.entry(name).or_default().push(value);
        }
        Ok(Self(params))
    }
}

/// 422 for a parameter; `kind` says what sort of mistake it is.
pub(crate) fn refused(name: &str, kind: &str, msg: impl Into<String>) -> Problem {
    Problem::invalid_as(kind, &["query", name], msg)
}

impl Params {
    /// The value as it was sent, also when it is empty; the last one of a parameter that is there more than once.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name)?.last().map(String::as_str)
    }

    /// Every value of a parameter that may be there more than once.
    pub fn all(&self, name: &str) -> Vec<&str> {
        self.0.get(name).into_iter().flatten().map(String::as_str).collect()
    }

    /// The value, if it is not empty.
    pub fn text(&self, name: &str) -> Option<&str> {
        self.get(name).filter(|value| !value.is_empty())
    }

    /// `true` and `1` are yes, everything else is no.
    pub fn flag(&self, name: &str) -> bool {
        matches!(self.get(name), Some("true" | "1"))
    }

    /// A whole number in `range`, `None` when it is left out.
    pub fn number(&self, name: &str, range: RangeInclusive<i64>) -> Result<Option<i64>, Problem> {
        let Some(value) = self.text(name) else { return Ok(None) };
        match value.parse() {
            Ok(n) if range.contains(&n) => Ok(Some(n)),
            _ => {
                let msg = format!("Input should be a whole number between {} and {}", range.start(), range.end());
                Err(refused(name, "value_error", msg))
            }
        }
    }

    /// [`Params::number`] as the routes of the configuration refuse one: they tell a text from a number out of `range`.
    pub fn int(&self, name: &str, range: RangeInclusive<usize>) -> Result<Option<usize>, Problem> {
        let Some(value) = self.get(name) else { return Ok(None) };
        match value.parse() {
            Ok(n) if range.contains(&n) => Ok(Some(n)),
            Ok(_) => {
                let msg = format!("Input should be between {} and {}", range.start(), range.end());
                Err(refused(name, "value_error", msg))
            }
            Err(_) => Err(refused(name, "int_parsing", "Input should be a valid integer")),
        }
    }

    /// `q`, `sort`, `order`, `limit`, `offset` of a list of the configuration (API-17, API-18).
    pub fn collection(&self) -> Result<CollectionQuery, Problem> {
        let q = self.text("q");
        if q.is_some_and(|q| q.chars().count() > 200) {
            return Err(refused("q", "string_too_long", "String should have at most 200 characters"));
        }
        let descending = match self.get("order") {
            None | Some("asc") => false,
            Some("desc") => true,
            Some(_) => return Err(refused("order", "literal_error", "Input should be 'asc' or 'desc'")),
        };
        let limit = self.int("limit", 1..=MAX_LIMIT)?;
        let offset = self.get("offset").map_or(Ok(0), str::parse);
        let offset =
            offset.map_err(|_| refused("offset", "int_parsing", "Input should be a valid non-negative integer"))?;
        Ok(CollectionQuery {
            q: q.map(str::to_string),
            sort: self.text("sort").map(str::to_string),
            descending,
            limit,
            offset,
        })
    }
}
