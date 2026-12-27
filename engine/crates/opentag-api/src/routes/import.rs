//! `/api/v1/project/import`: a KEPServerEX `project.json` into the project, a three-way merge (D-412). It is tried first:
//! without a word in the query the answer is the report of a dry run.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};

use opentag_core::config::import_merge::Prefer;
use opentag_core::config::Permission;

use crate::answer::{self, Answer};
use crate::extract::{Caller, Edit};
use crate::params::{self, Params};
use crate::state::App;
use crate::work::off_runtime;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/project/import", post(import))
        .route("/api/v1/project/import/{import_id}", get(staged).delete(discard))
        .route("/api/v1/project/import/{import_id}/apply", post(apply))
}

/// `true`, `1` and `yes` are yes; `otherwise` when it is left out.
fn yes(params: &Params, name: &str, otherwise: bool) -> bool {
    params.get(name).map_or(otherwise, |value| matches!(value, "true" | "1" | "yes"))
}

/// Finish the report of an import: `applied`, `pending_reload`, and what the reload said if one was asked for.
async fn report(app: &App, mut report: Value, applied: bool, reload: Option<&Caller>) -> Answer {
    if let Some(caller) = reload.filter(|_| applied) {
        match app.view.reload_by(&caller.name, caller.via).await {
            Ok(done) => report["reload"] = done,
            Err(why) => report["reload_error"] = json!(format!("reload failed, old config kept: {why}")),
        }
    }
    let engine = app.view.clone();
    let config = off_runtime(move || engine.config_status()).await;
    report["pending_reload"] = json!(config["pending_reload"] == true);
    if report.get("applied").is_none() {
        report["applied"] = json!(applied);
    }
    answer::revised(report)
}

/// The export is the body, `?filename=` its name. A dry run keeps nothing. `?stage=true` keeps the outcome for an hour, to
/// be applied by its `import_id`. `?dry_run=false` with `If-Match` writes it, `?apply=true` loads it right after. Who wins
/// where both sides changed a field says `?prefer=yours|import` (default yours).
async fn import(State(app): State<App>, caller: Caller, params: Params, edit: Edit, body: Bytes) -> Answer {
    app.writer()?;
    let prefer = match params.text("prefer") {
        None => Prefer::Yours,
        Some(text) => Prefer::parse(text)
            .ok_or_else(|| params::refused("prefer", "value_error", "prefer must be yours or import"))?,
    };
    let (stage, dry_run) = (yes(&params, "stage", false), yes(&params, "dry_run", true));
    let filename = params.get("filename").map(str::to_string);
    let applied = !stage && !dry_run;
    let outcome = edit.run("the import", move |writer, audit, actor, if_match| {
        let filename = filename.as_deref();
        if stage {
            writer.stage_import_with(&body, filename, &actor.who, prefer)
        } else if dry_run {
            writer.import_dry_run_with(&body, filename, prefer)
        } else {
            writer.import_now_with(audit, actor, &body, filename, if_match, prefer)
        }
    });
    report(&app, outcome.await?, applied, yes(&params, "apply", false).then_some(&caller)).await
}

/// The report of a staged import. For an admin: staging is a step of a change.
async fn staged(State(app): State<App>, Path(id): Path<String>, caller: Caller, edit: Edit) -> Answer {
    caller.must_have(Permission::EditProject)?;
    let outcome = edit.run("the import", move |writer, _, _, _| writer.staged_report(&id)).await?;
    report(&app, outcome, false, None).await
}

/// Write a staged import. `If-Match` is the `revision` of its report: 412 when the project has changed since.
async fn apply(State(app): State<App>, Path(id): Path<String>, caller: Caller, params: Params, edit: Edit) -> Answer {
    let outcome = edit
        .run("the import", move |writer, audit, actor, if_match| writer.apply_staged(audit, actor, &id, if_match))
        .await?;
    report(&app, outcome, true, yes(&params, "apply", false).then_some(&caller)).await
}

async fn discard(Path(id): Path<String>, edit: Edit) -> Answer {
    let discarded = json!({"discarded": id});
    edit.run("the import", move |writer, _, _, _| writer.discard_staged(&id)).await?;
    answer::json(discarded)
}
