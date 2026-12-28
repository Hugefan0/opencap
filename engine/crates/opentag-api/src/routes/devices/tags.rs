//! The tags of a device in the project: `/api/v1/devices/{id}/tags`, one of them at `/tags/{name}`, and
//! `/tags:generate`, which makes many at once.

use axum::http::{Method, StatusCode};
use serde_json::{json, Value};

use opentag_core::config::generate::{generate as from_template, MAX_GENERATED};
use opentag_core::config::reader::{ConfigReader, TAG_SORT};
use opentag_core::config::tag_edit::{draft_fault, GeneratePreview, GeneratedRow, OnDuplicate};

use crate::answer::{self, Answer, Problem};
use crate::extract::{Edit, JsonBody};
use crate::params::Params;
use crate::state::App;
use crate::work::off_runtime;

/// The most tags the preview of [`generate`] lists; its summary counts them all.
const PREVIEW_ROWS: usize = 5000;

pub(super) fn page(reader: &ConfigReader, id: &str, params: &Params) -> Answer {
    let query = params.collection()?;
    let mut found = reader.get_device(id)?;
    answer::page("tags", found["device"]["tags"].take(), &found["revision"], &query, &TAG_SORT)
}

/// One tag or a list of them.
pub(super) async fn create(edit: Edit, id: String, body: &[u8]) -> Answer {
    let body = JsonBody::parse(body)?;
    edit.create(move |writer, audit, actor, if_match| writer.create_tags(audit, actor, &id, &body, if_match)).await
}

/// Many tags in one change: `DELETE` takes a list of names, `PATCH` a list of merge patches.
pub(super) async fn change_many(edit: Edit, method: &Method, id: String, body: &[u8]) -> Answer {
    let list = match JsonBody::parse(body)? {
        Value::Array(list) => Some(list),
        _ => None,
    };
    let not_a_list =
        |of: &str| Problem::new(StatusCode::UNPROCESSABLE_ENTITY, format!("the body must be a list of {of}"));
    if *method == Method::DELETE {
        let names = list.and_then(|list| list.iter().map(|name| name.as_str().map(str::to_string)).collect());
        let names: Vec<String> = names.ok_or_else(|| not_a_list("tag names"))?;
        return edit
            .make(move |writer, audit, actor, if_match| writer.delete_tags(audit, actor, &id, &names, if_match))
            .await;
    }
    let patches = list.ok_or_else(|| not_a_list("tag patches"))?;
    edit.make(move |writer, audit, actor, if_match| writer.update_tags(audit, actor, &id, &patches, if_match)).await
}

pub(super) async fn change_one(edit: Edit, method: &Method, id: String, tag: String, body: &[u8]) -> Answer {
    if *method == Method::DELETE {
        return edit
            .make(move |writer, audit, actor, if_match| writer.delete_tag(audit, actor, &id, &tag, if_match))
            .await;
    }
    let (body, some_fields) = (JsonBody::parse(body)?, *method == Method::PATCH);
    edit.make(move |writer, audit, actor, if_match| {
        writer.update_tag(audit, actor, &id, &tag, &body, some_fields, if_match)
    })
    .await
}

/// `POST /api/v1/devices/{id}/tags:generate` (API-29, TAG-09, DEV-12): add many tags in one change.
///
/// The body has a `template` (a pattern, [`opentag_core::config::generate`]) or the `tags` a browse has proposed, and may
/// say `on_duplicate` (`fail`, `skip`, `replace`; default `fail`), a `group` to put them in, and `dry_run` (default true;
/// also in the query). A dry run says of each tag whether it is `new`, would `replace` one, is a `duplicate` or is
/// `invalid` with the driver's reason, and gives the `revision` for the `If-Match` of the request with `dry_run=false`,
/// which adds the valid ones.
pub(super) async fn generate(edit: Edit, id: String, params: &Params, body: &[u8]) -> Answer {
    let body = JsonBody::parse(body)?;
    if !body.is_object() {
        return Err(fault("body", "the body must be an object with \"template\" or \"tags\""));
    }
    let given = |key: &str| {
        let text = |value: &Value| value.as_str().map_or_else(|| value.to_string(), str::to_string);
        body.get(key).map(text).or_else(|| params.get(key).map(str::to_string))
    };
    let dry_run = !matches!(given("dry_run").as_deref(), Some("false" | "0" | "no"));
    let on_duplicate = OnDuplicate::parse(given("on_duplicate").as_deref().unwrap_or("fail"));
    let on_duplicate =
        on_duplicate.ok_or_else(|| fault("on_duplicate", "on_duplicate must be fail, skip or replace"))?;
    let mut tags = proposed(&body)?;
    if let Some(group) = body["group"].as_str().map(str::trim).filter(|group| !group.is_empty()) {
        for tag in &mut tags {
            if let Some(name) = tag["name"].as_str() {
                tag["name"] = json!(format!("{group}.{name}"));
            }
        }
    }
    if dry_run {
        let preview =
            edit.run("the preview", move |writer, _, _, _| writer.preview_generated(&id, &tags, on_duplicate)).await?;
        return answer::revised(preview_answer(&preview, on_duplicate));
    }
    edit.make(move |writer, audit, actor, if_match| {
        writer.generate_tags(audit, actor, &id, &tags, on_duplicate, if_match)
    })
    .await
}

/// `POST /api/v1/devices/{id}/tags/validate` (D-775): would the driver of the device read this tag? `{"ok", "reason"}`; nothing is
/// written, and the device is not asked. It looks at the one tag alone, so it is quick enough for every pause in the typing.
pub(super) async fn validate(app: App, id: String, body: &[u8]) -> Answer {
    let mut tag = JsonBody::parse(body)?;
    let Some(fields) = tag.as_object_mut() else {
        return Err(fault("body", "the body must be a tag: an object with at least an address and a dtype"));
    };
    fields.entry("name").or_insert_with(|| json!("Draft"));
    fields.remove("write"); // a grant is no part of how a tag is read
    off_runtime(move || {
        let mut device = app.reader()?.device_without_tags(&id)?;
        let reason = draft_fault(&tag).or_else(|| {
            device["tags"] = json!([tag]);
            app.view.check_device_tags(&device).into_iter().next().map(|(_, why)| why)
        });
        answer::json(json!({"ok": reason.is_none(), "reason": reason}))
    })
    .await
}

/// 422 that names a field of the body, with the text beside it.
fn fault(field: &str, text: impl Into<String>) -> Problem {
    let text = text.into();
    let faults = json!([{"loc": ["body", field], "msg": text, "type": "value_error"}]);
    Problem::with_body(StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": faults, "message": text}))
}

/// The tags of the `template`, or the `tags` as they are.
fn proposed(body: &Value) -> Result<Vec<Value>, Problem> {
    match (body.get("template"), body.get("tags")) {
        (Some(_), Some(_)) => Err(fault("template", "send \"template\" or \"tags\", not both")),
        (Some(template), None) => from_template(template).map_err(|why| fault("template", why)),
        (None, Some(Value::Array(tags))) if (1..=MAX_GENERATED).contains(&tags.len()) => Ok(tags.clone()),
        (None, Some(_)) => Err(fault("tags", format!("\"tags\" must be a list of 1 to {MAX_GENERATED} tag objects"))),
        (None, None) => Err(fault("body", "send \"template\" or \"tags\"")),
    }
}

fn preview_answer(preview: &GeneratePreview, on_duplicate: OnDuplicate) -> Value {
    let count = |status: &str| preview.rows.iter().filter(|row| row.status == status).count();
    let shown = |row: &GeneratedRow| {
        let mut tag = row.tag.clone();
        if let Value::Object(tag) = &mut tag {
            tag.insert("status".into(), json!(row.status));
            if let Some(reason) = &row.reason {
                tag.insert("reason".into(), json!(reason));
            }
        }
        tag
    };
    let tags: Vec<Value> = preview.rows.iter().take(PREVIEW_ROWS).map(shown).collect();
    json!({
        "ok": true, "dry_run": true, "revision": preview.revision, "on_duplicate": on_duplicate.name(),
        "summary": {"generated": preview.rows.len(), "new": count("new"), "replace": count("replace"),
                    "duplicate": count("duplicate"), "invalid": count("invalid")},
        "tags": tags, "truncated": preview.rows.len() > PREVIEW_ROWS,
    })
}
