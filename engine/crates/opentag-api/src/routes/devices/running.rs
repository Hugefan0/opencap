//! A device as the engine runs it. All of it is in memory, but for `/read-once`, which reads the device now.

use axum::http::StatusCode;
use serde_json::Value;

use crate::answer::{self, quoted, Answer, Problem};
use crate::params::Params;
use crate::state::AppState;
use crate::view::ReadOnceError;

use super::not_polled;

pub(super) fn status(app: &AppState, id: &str) -> Answer {
    answer::json(app.view.device_detail(id).ok_or_else(|| not_polled(id))?)
}

/// The value of every tag, with the tags the engine makes for the device (`_System.*`, `_Statistics.*`) if
/// `with_system` (G10); `None` when it is not polled.
pub(in crate::routes) fn values_of(app: &AppState, id: &str, with_system: bool) -> Option<Value> {
    let mut values = app.view.device_values(id)?;
    if with_system {
        if let (Value::Object(all), Some(Value::Object(system))) = (&mut values, app.view.device_system_values(id)) {
            all.extend(system);
        }
    }
    Some(values)
}

/// `?include_system=&tag=`; each value has the `dtype` of its tag. `tag`, once for each: only these (D-797).
pub(super) fn values(app: &AppState, id: &str, params: &Params) -> Answer {
    let with_system = params.flag("include_system");
    let tags = params.all("tag");
    let values = match (tags.is_empty(), with_system) {
        (false, false) => app.view.device_values_of(id, &tags),
        _ => values_of(app, id, with_system),
    };
    let mut values = values.ok_or_else(|| not_polled(id))?;
    if let (Value::Object(all), true, false) = (&mut values, with_system, tags.is_empty()) {
        all.retain(|name, _| tags.contains(&name.as_str()));
    }
    if let (Value::Object(all), Some(dtypes)) = (&mut values, app.view.device_dtypes(id, with_system)) {
        for (name, value) in all.iter_mut() {
            if let (Value::Object(value), Some(dtype)) = (value, dtypes.get(name)) {
                value.insert("dtype".into(), dtype.clone());
            }
        }
    }
    answer::json(values)
}

/// The requests a cycle makes, and the tags none of them reads.
pub(super) fn plan(app: &AppState, id: &str) -> Answer {
    answer::json(app.view.device_plan(id).ok_or_else(|| not_polled(id))?)
}

pub(super) fn dynamic_tags(app: &AppState, id: &str) -> Answer {
    let text = || format!("device {} is not polled or has no dynamic tags (dynamic_tags.enabled)", quoted(id));
    let none = || Problem::new(StatusCode::NOT_FOUND, text());
    answer::json(app.view.device_dynamic_tags(id).ok_or_else(none)?)
}

pub(super) async fn read_once(app: &AppState, id: &str) -> Answer {
    match app.view.read_once(id).await {
        Ok(values) => answer::json(values),
        Err(ReadOnceError::UnknownDevice) => Err(not_polled(id)),
        Err(ReadOnceError::Failed(why)) => Err(Problem::new(StatusCode::CONFLICT, why)),
    }
}
