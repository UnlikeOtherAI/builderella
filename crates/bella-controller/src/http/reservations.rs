//! External machine reservations: withhold all or part of a machine for
//! workloads running outside Builderella.

use super::{ApiJson, ApiPath, ApiQuery, parse_id};
use crate::auth::{Developer, Viewer};
use crate::error::{ApiResult, Failure};
use crate::state::App;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use bella_core::UnixMillis;
use bella_core::api::{
    CreateReservationRequest, ExternalReservationView, ListReservationsQuery,
    RenewReservationRequest, Role,
};
use bella_core::defaults::{
    EXTERNAL_RESERVATION_DEFAULT_SECS, EXTERNAL_RESERVATION_MAX_ADMIN_SECS,
    EXTERNAL_RESERVATION_MAX_DEVELOPER_SECS,
};
use bella_core::ids::{MachineId, ReservationId};
use tracing::info;

fn resolve_expiry(
    now: UnixMillis,
    is_admin: bool,
    duration_secs: Option<u64>,
    indefinite: bool,
) -> ApiResult<Option<UnixMillis>> {
    if indefinite || duration_secs == Some(0) {
        if !is_admin {
            return Err(Failure::forbidden(
                "only an administrator may create or extend an indefinite external reservation",
            ));
        }
        return Ok(None);
    }
    let secs = duration_secs.unwrap_or(EXTERNAL_RESERVATION_DEFAULT_SECS);
    let max_secs = if is_admin {
        EXTERNAL_RESERVATION_MAX_ADMIN_SECS
    } else {
        EXTERNAL_RESERVATION_MAX_DEVELOPER_SECS
    };
    if secs > max_secs {
        let msg = if is_admin {
            format!("reservation duration cannot exceed {max_secs} seconds")
        } else {
            format!(
                "developer reservations cannot exceed {max_secs} seconds (24 hours); renew while \
                 active or ask an administrator for a longer or indefinite reservation"
            )
        };
        return Err(Failure::bad_request(msg));
    }
    Ok(Some(now.plus_secs(secs)))
}

fn validate_reason(reason: &str) -> ApiResult<String> {
    let trimmed = reason.trim();
    if trimmed.chars().count() > 256 || trimmed.chars().any(char::is_control) {
        return Err(Failure::bad_request(
            "a reservation reason has at most 256 characters and no control characters",
        ));
    }
    Ok(trimmed.to_string())
}

/// `GET /reservations`: active external reservations across the fleet or on one machine.
pub(crate) async fn list(
    State(app): State<App>,
    _viewer: Viewer,
    ApiQuery(query): ApiQuery<ListReservationsQuery>,
) -> ApiResult<Json<Vec<ExternalReservationView>>> {
    Ok(Json(
        app.db(move |ledger| ledger.list_reservations(query.machine.as_ref()))
            .await?,
    ))
}

/// `GET /reservations/{id}`: read one reservation (active or released).
pub(crate) async fn show(
    State(app): State<App>,
    _viewer: Viewer,
    ApiPath(id): ApiPath,
) -> ApiResult<Json<ExternalReservationView>> {
    let id: ReservationId = parse_id(&id)?;
    Ok(Json(app.db(move |ledger| ledger.reservation(&id)).await?))
}

/// `POST /machines/{id}/reservations`: reserve part or all of a machine for external work.
pub(crate) async fn create(
    State(app): State<App>,
    Developer(principal): Developer,
    ApiPath(id): ApiPath,
    ApiJson(request): ApiJson<CreateReservationRequest>,
) -> ApiResult<(StatusCode, Json<ExternalReservationView>)> {
    let machine_id: MachineId = parse_id(&id)?;
    request.share.validate().map_err(Failure::bad_request)?;
    let reason = validate_reason(&request.reason)?;
    let is_admin = principal.role >= Role::Admin;
    let expires_at = resolve_expiry(
        app.now(),
        is_admin,
        request.duration_secs,
        request.indefinite,
    )?;

    let owner = principal.id.clone();
    let share = request.share;
    let mid = machine_id.clone();
    let view = app
        .db(move |ledger| ledger.create_reservation(&owner, &mid, &share, &reason, expires_at))
        .await?;
    app.changed();
    info!(
        reservation_id = %view.id,
        machine_id = %machine_id,
        owner_id = %principal.id,
        exclusive = view.exclusive,
        expires_at = ?view.expires_at.map(|t| t.0),
        "external reservation created"
    );
    Ok((StatusCode::CREATED, Json(view)))
}

/// `POST /reservations/{id}/renew`: extend an active reservation (owner or admin).
pub(crate) async fn renew(
    State(app): State<App>,
    Developer(principal): Developer,
    ApiPath(id): ApiPath,
    ApiJson(request): ApiJson<RenewReservationRequest>,
) -> ApiResult<Json<ExternalReservationView>> {
    let reservation_id: ReservationId = parse_id(&id)?;
    let is_admin = principal.role >= Role::Admin;
    let new_expires_at = resolve_expiry(
        app.now(),
        is_admin,
        request.duration_secs,
        request.indefinite,
    )?;

    let actor = principal.id.clone();
    let rid = reservation_id.clone();
    let view = app
        .db(move |ledger| ledger.renew_reservation(&actor, is_admin, &rid, new_expires_at))
        .await?;
    app.changed();
    info!(
        reservation_id = %reservation_id,
        actor_id = %principal.id,
        expires_at = ?view.expires_at.map(|t| t.0),
        "external reservation renewed"
    );
    Ok(Json(view))
}

/// `DELETE /reservations/{id}`: release an active reservation early (owner or admin).
pub(crate) async fn release(
    State(app): State<App>,
    Developer(principal): Developer,
    ApiPath(id): ApiPath,
) -> ApiResult<Json<ExternalReservationView>> {
    let reservation_id: ReservationId = parse_id(&id)?;
    let is_admin = principal.role >= Role::Admin;
    let actor = principal.id.clone();
    let reason = format!("released by {}", principal.name);
    let rid = reservation_id.clone();
    let view = app
        .db(move |ledger| ledger.release_reservation(&actor, is_admin, &rid, &reason))
        .await?;
    app.changed();
    info!(
        reservation_id = %reservation_id,
        machine_id = %view.machine_id,
        actor_id = %principal.id,
        "external reservation released"
    );
    Ok(Json(view))
}
