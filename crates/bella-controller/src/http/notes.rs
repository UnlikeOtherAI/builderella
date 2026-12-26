//! Models' explanations of failed jobs. They are kept apart from the jobs:
//! no job route returns them.

use super::{ApiJson, ApiPath, ApiQuery, parse_id};
use crate::auth::{Admin, Developer};
use crate::error::ApiResult;
use crate::state::App;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use bella_core::api::{FailureNote, ListNotesQuery, NoteRequest, WantedNote, WantedNotesQuery};
use bella_core::ids::JobId;

/// `GET /notes/wanted`: recent failures a model has not explained.
pub(crate) async fn wanted(
    State(app): State<App>,
    _developer: Developer,
    ApiQuery(query): ApiQuery<WantedNotesQuery>,
) -> ApiResult<Json<Vec<WantedNote>>> {
    Ok(Json(
        app.db(move |ledger| ledger.wanted_notes(&query.model))
            .await?,
    ))
}

/// `POST /jobs/{id}/notes`: keep an explanation the job's output supports.
pub(crate) async fn add(
    State(app): State<App>,
    Developer(principal): Developer,
    ApiPath(id): ApiPath,
    ApiJson(request): ApiJson<NoteRequest>,
) -> ApiResult<StatusCode> {
    let id: JobId = parse_id(&id)?;
    app.db(move |ledger| ledger.add_note(&principal.id, &id, &request))
        .await?;
    // The work may have passed while the model was thinking.
    app.has_failure_notes
        .store(true, std::sync::atomic::Ordering::Release);
    app.job_results.notify_one();
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /notes`: every explanation (administrators only: it covers every
/// project, and agents are not meant to act on it yet).
pub(crate) async fn list(
    State(app): State<App>,
    _admin: Admin,
    ApiQuery(query): ApiQuery<ListNotesQuery>,
) -> ApiResult<Json<Vec<FailureNote>>> {
    let limit = query.limit.unwrap_or(100).clamp(1, 1000);
    Ok(Json(app.db(move |ledger| ledger.notes(limit)).await?))
}
