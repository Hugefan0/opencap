//! `/api/v1/history` (docs/spec/history-api.md): what a log group wrote to a SQLite destination, read back for one tag and
//! a range of time, as it was written or in buckets; and `/tags`, the tags that can be read back. Every answer is bounded: the range, the number of buckets and
//! the size of a page are checked before anything is read, and a refusal is a 400 that says which limit it was and what
//! to change.

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::{json, Value};

use opentag_core::config::history_tags::HistoryTagQuery;
use opentag_core::config::logger::Layout;
use opentag_core::config::logger_edit::{history_sources, HistorySource};

use crate::answer::{self, Answer, Problem};
use crate::extract::Caller;
use crate::params::Params;
use crate::state::App;
use crate::view::{HistoryFailure, HistoryRequest};
use crate::work::{off_runtime, read_history};

/// The rows of a page: by default, and at most.
const ROWS: (usize, usize) = (1_000, 10_000);
/// The buckets of a page: by default, and at most.
const BUCKETS: (usize, usize) = (1_000, 5_000);
/// The longest range, in days.
const MAX_RANGE_DAYS: i64 = 366;
/// The most buckets of all pages of a request.
const MAX_BUCKETS_IN_RANGE: i64 = 100_000;
/// The most stretches of the length `silent` in the range.
const MAX_SILENT: i64 = 5_000;
/// The longest bucket, in seconds: a year.
const MAX_INTERVAL_S: i64 = 366 * 86_400;
const MAX_TAG_CHARS: usize = 500;
const DEFAULT_AGGS: [&str; 4] = ["min", "max", "avg", "count"];
const AGGS: [&str; 8] = ["min", "max", "avg", "first", "last", "count", "end", "quality"];

pub(crate) fn routes() -> Router<App> {
    Router::new().route("/api/v1/history", get(history)).route("/api/v1/history/tags", get(tags))
}

/// `?q=&tag=&all=&limit=&offset=`: the tags whose history can be read back, with the groups that have them. `now` is the
/// clock of this computer, which the times of the rows are from.
async fn tags(State(app): State<App>, caller: Caller, params: Params) -> Answer {
    let list = params.collection()?;
    let query = HistoryTagQuery {
        q: list.q,
        tag: params.text("tag").map(str::to_string),
        all: params.flag("all"),
        only: caller.sees_only(),
        limit: list.limit,
        offset: list.offset,
    };
    off_runtime(move || {
        let mut page = app.reader()?.history_tags()?.page(&query);
        page["now"] = time_shown(Utc::now());
        answer::revised(page)
    })
    .await
}

/// A time as the logger writes it.
fn time_shown(t: DateTime<Utc>) -> Value {
    json!(t.to_rfc3339_opts(SecondsFormat::Micros, true))
}

fn bad(text: impl Into<String>) -> Problem {
    Problem::new(StatusCode::BAD_REQUEST, text)
}

impl From<HistoryFailure> for Problem {
    fn from(failure: HistoryFailure) -> Self {
        let unavailable = |text: String| Self::new(StatusCode::SERVICE_UNAVAILABLE, text);
        match failure {
            HistoryFailure::BadCursor => {
                bad("cursor: not one this route returned for these parameters; start again without it")
            }
            HistoryFailure::Timeout => unavailable(
                "the read took too long and was stopped; ask for a shorter range or a longer interval".into(),
            ),
            HistoryFailure::Unavailable(why) => unavailable(format!("the history cannot be read: {why}")),
        }
    }
}

/// What is asked for, before it is known which log group has it.
struct Asked {
    tag: String,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    /// The length of a bucket; `None`: the rows as they were written.
    interval_s: Option<i64>,
    aggs: Vec<String>,
    limit: usize,
    cursor: Option<String>,
    /// Also the last row before the range.
    before: bool,
    /// Also the stretches of more than this many seconds without a row of any tag.
    silent_s: Option<i64>,
    /// The id of the log group.
    logger: Option<String>,
}

/// `?tag=&from=&to=&interval=&agg=&limit=&cursor=&before=&silent=&logger=`.
async fn history(State(app): State<App>, caller: Caller, params: Params) -> Answer {
    let asked = asked(&params)?;
    if !caller.sees(&asked.tag) {
        return Err(none_logs(&asked.tag));
    }
    let engine = app.view.clone();
    let (source, asked) = off_runtime(move || {
        let source = pick(history_sources(app.reader()?.dir())?, asked.logger.as_deref(), &asked.tag)?;
        Ok::<_, Problem>((source, asked))
    })
    .await?;
    read_history(move || {
        let no_file = || Problem::new(StatusCode::INTERNAL_SERVER_ERROR, "the SQLite destination has no file");
        let request = HistoryRequest {
            path: source.path.clone().ok_or_else(no_file)?,
            table: source.group.table.clone(),
            columns: source.group.narrow_columns(),
            tag: asked.tag,
            from: asked.from,
            to: asked.to,
            interval_s: asked.interval_s,
            aggs: asked.aggs,
            limit: asked.limit,
            cursor: asked.cursor,
            before: asked.before,
            silent_s: asked.silent_s,
        };
        let mut page = engine.logger_history(&request)?;
        for (name, value) in [
            ("tag", json!(request.tag)),
            ("logger", json!(source.group.id)),
            ("table", json!(source.group.table)),
            ("from", time_shown(request.from)),
            ("to", time_shown(request.to)),
            ("interval_s", json!(request.interval_s)),
            ("agg", json!(request.interval_s.map(|_| &request.aggs))),
            ("limit", json!(request.limit)),
            ("retain_days", json!(source.group.retain_days)),
        ] {
            page[name] = value;
        }
        answer::json(page)
    })
    .await?
}

fn asked(params: &Params) -> Result<Asked, Problem> {
    let tag = params.get("tag").unwrap_or("");
    if tag.is_empty() || tag.chars().count() > MAX_TAG_CHARS {
        return Err(bad(format!(
            "tag is required: a tag path Channel/Device/Tag of at most {MAX_TAG_CHARS} characters"
        )));
    }
    let (from, to) = (time(params, "from")?, time(params, "to")?);
    if from >= to {
        return Err(bad("from must be earlier than to"));
    }
    if to - from > Duration::days(MAX_RANGE_DAYS) {
        return Err(bad(format!("the range from..to is at most {MAX_RANGE_DAYS} days; ask for a shorter range")));
    }
    let interval_s = params.text("interval").map(|text| duration("interval", text)).transpose()?;
    let aggs = match (params.text("agg"), interval_s) {
        (Some(_), None) => {
            return Err(bad("agg is for downsampling: give interval too (without it rows come back raw)"))
        }
        (None, _) => DEFAULT_AGGS.map(str::to_string).to_vec(),
        (Some(names), Some(_)) => aggregates(names)?,
    };
    if let Some(interval_s) = interval_s {
        let buckets = ((to - from).num_seconds() + 1) / interval_s + 1;
        if buckets > MAX_BUCKETS_IN_RANGE {
            return Err(bad(format!(
                "from..to at interval={interval_s}s is about {buckets} buckets; at most {MAX_BUCKETS_IN_RANGE} are \
                 allowed: use a longer interval or a shorter range"
            )));
        }
    }
    let silent_s = params.text("silent").map(|text| duration("silent", text)).transpose()?;
    if silent_s.is_some_and(|silent_s| (to - from).num_seconds() / silent_s > MAX_SILENT) {
        return Err(bad(format!(
            "silent: from..to may hold at most {MAX_SILENT} stretches of this length: use a longer one or a shorter range"
        )));
    }
    Ok(Asked {
        tag: tag.to_string(),
        from,
        to,
        interval_s,
        aggs,
        limit: limit(params, if interval_s.is_some() { BUCKETS } else { ROWS })?,
        cursor: params.text("cursor").map(str::to_string),
        before: params.flag("before"),
        silent_s,
        logger: params.text("logger").map(str::to_string),
    })
}

fn time(params: &Params, name: &str) -> Result<DateTime<Utc>, Problem> {
    let Some(text) = params.text(name) else {
        return Err(bad(format!("{name} is required: an RFC 3339 time such as 2026-01-01T00:00:00Z")));
    };
    let time = DateTime::parse_from_rfc3339(text);
    time.map(|t| t.with_timezone(&Utc))
        .map_err(|_| bad(format!("{name}: {text:?} is not an RFC 3339 time such as 2026-01-01T00:00:00Z")))
}

/// `30s`, `5m`, `1h`, `1d`: in whole seconds, from one second to a year.
fn duration(name: &str, text: &str) -> Result<i64, Problem> {
    let (count, unit) = text.split_at(text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len()));
    let unit_s = match unit {
        "s" => Some(1),
        "m" => Some(60),
        "h" => Some(3_600),
        "d" => Some(86_400),
        _ => None,
    };
    let seconds = count.parse::<i64>().ok().zip(unit_s).and_then(|(count, unit_s)| count.checked_mul(unit_s));
    match seconds {
        Some(seconds) if seconds > MAX_INTERVAL_S => Err(bad(format!("{name}: at most 366d"))),
        Some(seconds) if seconds >= 1 => Ok(seconds),
        _ => Err(bad(format!(
            "{name}: {text:?} is not a duration such as 30s, 5m, 1h or 1d (whole seconds, at least 1s)"
        ))),
    }
}

/// Names between commas, each once.
fn aggregates(names: &str) -> Result<Vec<String>, Problem> {
    let mut aggs: Vec<String> = Vec::new();
    for name in names.split(',').map(str::trim) {
        if !AGGS.contains(&name) {
            return Err(bad(format!("agg: {name:?} is not one of {}", AGGS.join(", "))));
        }
        if !aggs.iter().any(|known| known == name) {
            aggs.push(name.to_string());
        }
    }
    Ok(aggs)
}

fn limit(params: &Params, (default, max): (usize, usize)) -> Result<usize, Problem> {
    let Some(text) = params.text("limit") else { return Ok(default) };
    let limit = text.parse().ok().filter(|n| (1..=max).contains(n));
    limit.ok_or_else(|| {
        bad(format!("limit: {text:?} is not a whole number between 1 and {max}; follow next_cursor for more"))
    })
}

/// The group with the tag: the one that is named, or else the only enabled one that writes the tag to a SQLite destination
/// with a row for each tag.
fn pick(mut sources: Vec<HistorySource>, logger: Option<&str>, tag: &str) -> Result<HistorySource, Problem> {
    let none = |text: String| Problem::new(StatusCode::NOT_FOUND, text);
    if let Some(id) = logger {
        let source = sources.into_iter().find(|source| source.group.id == id);
        let source = source.ok_or_else(|| none(format!("no log group {id:?} (or its destination is not defined)")))?;
        if source.kind != "sqlite" {
            return Err(bad(format!(
                "logger {id:?} writes to a {} destination; only SQLite destinations can be read back \
                 (docs/spec/history-api.md)",
                source.kind
            )));
        }
        if source.group.layout != Layout::Narrow {
            return Err(bad(format!(
                "logger {id:?} uses the wide layout; only narrow groups (one row per tag and firing) can be read back"
            )));
        }
        return Ok(source);
    }
    sources.retain(|source| source.can_be_read() && source.group.enabled && source.group.select.takes(tag));
    if sources.len() > 1 {
        let ids: Vec<&str> = sources.iter().map(|source| source.group.id.as_str()).collect();
        return Err(bad(format!(
            "{} log groups log {tag:?} to SQLite ({}); name one with logger=<id>",
            ids.len(),
            ids.join(", ")
        )));
    }
    sources.pop().ok_or_else(|| none_logs(tag))
}

fn none_logs(tag: &str) -> Problem {
    let text = format!("no enabled narrow log group on a SQLite destination selects {tag:?}; history reads only those");
    Problem::new(StatusCode::NOT_FOUND, text)
}
