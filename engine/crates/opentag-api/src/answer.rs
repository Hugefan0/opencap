//! What a handler answers with: a document, or a [`Problem`].

use std::convert::Infallible;
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use hyper::body::{Frame, SizeHint};
use serde::Serialize;
use serde_json::{json, Value};

use opentag_core::chunks::Chunks;
use opentag_core::config::reader::{apply_query, CollectionQuery, ReadError};
use opentag_core::config::writes::WriteFailure;

/// What a handler gives back. The `Err` is an answer too, with its status and its text: a handler leaves with `?`.
pub(crate) type Answer = Result<Response, Problem>;

/// An answer that is not what was asked for: a refusal or a failure. A failure of the engine or of the configuration
/// becomes one by its `From`, which is with the routes that can meet it.
#[derive(Debug)]
pub(crate) struct Problem(Box<Response>);

impl Problem {
    /// `{"detail": text}`.
    pub fn new(status: StatusCode, text: impl Into<String>) -> Self {
        Self::with_body(status, json!({"detail": text.into()}))
    }

    /// `{"detail": text, "reason": reason}`: the text is for people, the reason a word for programs.
    pub fn because(status: StatusCode, reason: &str, text: impl Into<String>) -> Self {
        Self::with_body(status, json!({"detail": text.into(), "reason": reason}))
    }

    pub fn with_body(status: StatusCode, body: Value) -> Self {
        Self(Box::new((status, Json(body)).into_response()))
    }

    /// 422 that names one thing of the request: `{"detail": [{"loc": ["body", "id"], "msg", "type"}]}`.
    pub fn invalid(loc: &[&str], msg: impl Into<String>) -> Self {
        Self::invalid_as("value_error", loc, msg)
    }

    /// [`Problem::invalid`] with the `type` that says what kind of mistake it is.
    pub fn invalid_as(kind: &str, loc: &[&str], msg: impl Into<String>) -> Self {
        let fault = json!({"loc": loc, "msg": msg.into(), "type": kind});
        Self::with_body(StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": [fault]}))
    }

    /// The faults one by one when there are some, else the text.
    fn of_config(status: u16, errors: Vec<Value>, message: String) -> Self {
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        if errors.is_empty() {
            Self::new(status, message)
        } else {
            Self::with_body(status, json!({"detail": errors, "message": message}))
        }
    }

    pub fn with_header(mut self, name: header::HeaderName, value: HeaderValue) -> Self {
        self.0.headers_mut().insert(name, value);
        self
    }

    /// `Connection: close`: the body of the request was not read to its end and cannot be skipped, so the connection ends.
    pub fn closing(self) -> Self {
        self.with_header(header::CONNECTION, HeaderValue::from_static("close"))
    }

    pub fn status(&self) -> StatusCode {
        self.0.status()
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        *self.0
    }
}

impl From<ReadError> for Problem {
    fn from(e: ReadError) -> Self {
        Self::of_config(e.status, e.errors, e.message)
    }
}

impl From<WriteFailure> for Problem {
    fn from(f: WriteFailure) -> Self {
        Self::of_config(f.status, f.errors, f.message)
    }
}

/// The document as it is.
pub(crate) fn json<T: Serialize>(body: T) -> Answer {
    let mut text = Chunks::new();
    serde_json::to_writer(&mut text, &body)
        .map_err(|e| Problem::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    drop(body); // it is larger than its text
    Ok(written("application/json", text))
}

/// A text that is there already, piece by piece.
pub(crate) fn written(content_type: &'static str, text: Chunks) -> Response {
    let left = text.len() as u64;
    let body = Body::new(Pieces { left, pieces: Box::new(text.into_pieces()) });
    ([(header::CONTENT_TYPE, HeaderValue::from_static(content_type))], body).into_response()
}

/// A body of known length, each piece of which goes when it is sent.
struct Pieces {
    left: u64,
    pieces: Box<dyn Iterator<Item = Vec<u8>> + Send>,
}

impl hyper::body::Body for Pieces {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let piece = self.pieces.next();
        self.left -= piece.as_ref().map_or(0, |piece| piece.len() as u64);
        Poll::Ready(piece.map(|piece| Ok(Frame::data(piece.into()))))
    }

    fn is_end_stream(&self) -> bool {
        self.left == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.left)
    }
}

/// The document with its `revision` also as the `ETag`: what a client sends back as `If-Match`.
pub(crate) fn revised(body: Value) -> Answer {
    let revision = body.get("revision").and_then(Value::as_str).unwrap_or_default().to_string();
    at_revision(&revision, body)
}

/// The document, read at `revision`, which is only in the `ETag`.
pub(crate) fn at_revision<T: Serialize>(revision: &str, body: T) -> Answer {
    json(body).map(|answer| with_revision(answer, revision))
}

pub(crate) fn with_revision(mut answer: Response, revision: &str) -> Response {
    if !revision.is_empty() {
        put_header(&mut answer, header::ETAG, &format!("\"{revision}\""));
    }
    answer
}

/// What `query` asks for of a list of the configuration: `{<key>, total, limit, offset, revision}`. `items` is the whole
/// list, `sort` the fields it can be sorted by.
pub(crate) fn page(key: &str, items: Value, revision: &Value, query: &CollectionQuery, sort: &[&str]) -> Answer {
    let items = if let Value::Array(items) = items { items } else { Vec::new() };
    let page = apply_query(items, query, sort)?;
    revised(json!({key: page.items, "total": page.total, "limit": page.limit, "offset": page.offset,
                   "revision": revision}))
}

/// Set a header to a text; one a header cannot carry leaves it out.
pub(crate) fn put_header(answer: &mut Response, name: header::HeaderName, text: &str) {
    if let Ok(value) = HeaderValue::from_str(text) {
        answer.headers_mut().insert(name, value);
    }
}

/// A text as the messages quote it: `'X'`, and `"it's"` when there is a quote in it.
pub(crate) fn quoted(text: &str) -> String {
    if text.contains('\'') && !text.contains('"') {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same answer as axum's own, in pieces: the text, its type and its length.
    #[tokio::test]
    async fn a_document_is_sent_in_pieces_and_is_what_it_was() {
        for body in [json!({}), json!({"n": 1.5, "s": "é\n"}), json!((0..50_000).collect::<Vec<u32>>())] {
            let (ours, theirs) = (json(&body).unwrap(), Json(&body).into_response());
            assert_eq!(ours.headers()[header::CONTENT_TYPE], theirs.headers()[header::CONTENT_TYPE]);
            let length = |answer: &Response| hyper::body::Body::size_hint(answer.body()).exact();
            assert_eq!(length(&ours), length(&theirs), "so it goes with its Content-Length");
            let whole = |answer: Response| axum::body::to_bytes(answer.into_body(), usize::MAX);
            assert_eq!(whole(ours).await.unwrap(), whole(theirs).await.unwrap());
        }
        let mut large = Box::pin(json(vec!["text"; 50_000]).unwrap().into_body());
        let mut pieces = 0;
        while let Some(frame) = std::future::poll_fn(|cx| hyper::body::Body::poll_frame(large.as_mut(), cx)).await {
            assert!(frame.unwrap().into_data().unwrap().len() <= 64 * 1024);
            pieces += 1;
        }
        assert!(pieces > 1);
        assert!(hyper::body::Body::is_end_stream(&*large));
    }
}
