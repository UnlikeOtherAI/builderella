//! External machine reservations: withholding part or all of a machine for
//! workloads running outside Builderella.

use crate::db::{Ctx, all_rows, exec, flag, id, json, ms, opt_row, opt_time, text, time, to_json};
use crate::events::emit;
use crate::{Ledger, LedgerError, Result, machines};
use bella_core::UnixMillis;
use bella_core::api::{EntityKind, ExternalReservationView};
use bella_core::ids::{MachineId, PrincipalId, ReservationId};
use bella_core::machine::ReservationShare;
use bella_core::resources::ResourceVector;
use rusqlite::{Row, params};
use serde_json::json;
use std::collections::HashMap;

/// Active external reservations aggregated for one machine.
#[derive(Clone, Debug, Default)]
pub(crate) struct ActiveMachineReservations {
    pub list: Vec<ExternalReservationView>,
    pub reserved: ResourceVector,
    pub exclusive: bool,
}

const RESERVATION_SELECT: &str = "\
SELECT r.id, r.machine_id, m.name, r.owner_id, p.name, r.share, r.exclusive,
       r.resources, r.reason, r.created_at, r.expires_at, r.released_at, r.release_reason
FROM external_reservations r
JOIN machines m ON m.id = r.machine_id
JOIN principals p ON p.id = r.owner_id";

fn view_from_row(r: &Row<'_>) -> Result<ExternalReservationView> {
    Ok(ExternalReservationView {
        id: id(r, 0)?,
        machine_id: id(r, 1)?,
        machine_name: text(r, 2)?,
        owner_id: id(r, 3)?,
        owner_name: text(r, 4)?,
        share: json(r, 5)?,
        exclusive: flag(r, 6)?,
        resources: json(r, 7)?,
        reason: text(r, 8)?,
        created_at: time(r, 9)?,
        expires_at: opt_time(r, 10)?,
        released_at: opt_time(r, 11)?,
        release_reason: r.get::<_, Option<String>>(12)?,
    })
}

fn load_view(c: &Ctx<'_>, reservation_id: &ReservationId) -> Result<ExternalReservationView> {
    let sql = format!("{RESERVATION_SELECT} WHERE r.id = ?1");
    opt_row(
        c.conn,
        &sql,
        params![reservation_id.as_str()],
        view_from_row,
    )?
    .ok_or_else(|| LedgerError::NotFound(format!("reservation {reservation_id}")))
}

/// All currently active (unreleased and unexpired) external reservations on `machine_id`.
pub(crate) fn active_for_machine(
    c: &Ctx<'_>,
    machine_id: &MachineId,
) -> Result<ActiveMachineReservations> {
    let sql = format!(
        "{RESERVATION_SELECT}
         WHERE r.machine_id = ?1
           AND r.released_at IS NULL
           AND (r.expires_at IS NULL OR r.expires_at > ?2)
         ORDER BY r.created_at, r.id"
    );
    let rows = all_rows(
        c.conn,
        &sql,
        params![machine_id.as_str(), ms(c.now)],
        view_from_row,
    )?;
    let mut agg = ActiveMachineReservations::default();
    for view in rows {
        if view.exclusive {
            agg.exclusive = true;
        }
        agg.reserved.add_assign_saturating(&view.resources);
        agg.list.push(view);
    }
    Ok(agg)
}

/// All currently active external reservations grouped by machine in one query.
pub(crate) fn active_by_machine(
    c: &Ctx<'_>,
) -> Result<HashMap<MachineId, ActiveMachineReservations>> {
    let sql = format!(
        "{RESERVATION_SELECT}
         WHERE r.released_at IS NULL
           AND (r.expires_at IS NULL OR r.expires_at > ?1)
         ORDER BY r.created_at, r.id"
    );
    let rows = all_rows(c.conn, &sql, params![ms(c.now)], view_from_row)?;
    let mut by_machine: HashMap<MachineId, ActiveMachineReservations> = HashMap::new();
    for view in rows {
        let entry = by_machine.entry(view.machine_id.clone()).or_default();
        if view.exclusive {
            entry.exclusive = true;
        }
        entry.reserved.add_assign_saturating(&view.resources);
        entry.list.push(view);
    }
    Ok(by_machine)
}

impl Ledger {
    /// Reserve part or all of a live machine for external workloads outside Builderella.
    pub fn create_reservation(
        &self,
        owner: &PrincipalId,
        machine_id: &MachineId,
        share: &ReservationShare,
        reason: &str,
        expires_at: Option<UnixMillis>,
    ) -> Result<ExternalReservationView> {
        share.validate().map_err(LedgerError::Invalid)?;
        self.write(|c| {
            let machine = machines::load(c, machine_id)?;
            if !machine.is_live() {
                return Err(LedgerError::PolicyDenied(format!(
                    "machine {machine_id} is retired or revoked"
                )));
            }
            if let Some(until) = expires_at
                && until <= c.now
            {
                return Err(LedgerError::Invalid(
                    "reservation expiry must be in the future".into(),
                ));
            }
            let (exclusive, resources) = share.resolve(&machine.inventory.hardware);
            let reservation_id = ReservationId::generate();
            exec(
                c.conn,
                "INSERT INTO external_reservations
                     (id, machine_id, owner_id, share, exclusive, resources, reason,
                      created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    reservation_id.as_str(),
                    machine_id.as_str(),
                    owner.as_str(),
                    to_json(share)?,
                    i64::from(exclusive),
                    to_json(&resources)?,
                    reason,
                    ms(c.now),
                    expires_at.map(ms),
                ],
            )?;
            let view = load_view(c, &reservation_id)?;
            emit(
                c,
                EntityKind::Reservation,
                reservation_id.as_str(),
                None,
                "reservation.created",
                json!({
                    "machine_id": machine_id,
                    "machine_name": view.machine_name,
                    "owner_id": owner,
                    "exclusive": exclusive,
                    "share": share,
                    "resources": resources,
                    "reason": reason,
                    "expires_at": expires_at,
                }),
            )?;
            Ok(view)
        })
    }

    /// Active external reservations across the fleet or on one machine.
    pub fn list_reservations(
        &self,
        machine_id: Option<&MachineId>,
    ) -> Result<Vec<ExternalReservationView>> {
        self.read_single(|c| match machine_id {
            Some(mid) => {
                let sql = format!(
                    "{RESERVATION_SELECT}
                     WHERE r.machine_id = ?1
                       AND r.released_at IS NULL
                       AND (r.expires_at IS NULL OR r.expires_at > ?2)
                     ORDER BY r.created_at, r.id"
                );
                all_rows(
                    c.conn,
                    &sql,
                    params![mid.as_str(), ms(c.now)],
                    view_from_row,
                )
            }
            None => {
                let sql = format!(
                    "{RESERVATION_SELECT}
                     WHERE r.released_at IS NULL
                       AND (r.expires_at IS NULL OR r.expires_at > ?1)
                     ORDER BY r.created_at, r.id"
                );
                all_rows(c.conn, &sql, params![ms(c.now)], view_from_row)
            }
        })
    }

    /// Look up one external reservation by id (active or released).
    pub fn reservation(&self, id: &ReservationId) -> Result<ExternalReservationView> {
        self.read_single(|c| load_view(c, id))
    }

    /// Extend or change the expiry of an active external reservation.
    /// Only the owner or an administrator may renew it.
    pub fn renew_reservation(
        &self,
        actor: &PrincipalId,
        is_admin: bool,
        reservation_id: &ReservationId,
        new_expires_at: Option<UnixMillis>,
    ) -> Result<ExternalReservationView> {
        self.write(|c| {
            let current = load_view(c, reservation_id)?;
            if !is_admin && &current.owner_id != actor {
                return Err(LedgerError::PolicyDenied(
                    "only the reservation owner or an administrator may renew it".into(),
                ));
            }
            if current.released_at.is_some()
                || current.expires_at.is_some_and(|exp| exp <= c.now)
            {
                return Err(LedgerError::InvalidState(format!(
                    "reservation {reservation_id} has already ended"
                )));
            }
            if let Some(until) = new_expires_at
                && until <= c.now
            {
                return Err(LedgerError::Invalid(
                    "reservation expiry must be in the future".into(),
                ));
            }
            exec(
                c.conn,
                "UPDATE external_reservations SET expires_at = ?1 WHERE id = ?2 AND released_at IS NULL",
                params![new_expires_at.map(ms), reservation_id.as_str()],
            )?;
            let updated = load_view(c, reservation_id)?;
            emit(
                c,
                EntityKind::Reservation,
                reservation_id.as_str(),
                None,
                "reservation.renewed",
                json!({
                    "machine_id": updated.machine_id,
                    "actor_id": actor,
                    "expires_at": new_expires_at,
                }),
            )?;
            Ok(updated)
        })
    }

    /// Release an active external reservation so Builderella can schedule on the capacity again.
    /// Only the owner or an administrator may release it.
    pub fn release_reservation(
        &self,
        actor: &PrincipalId,
        is_admin: bool,
        reservation_id: &ReservationId,
        reason: &str,
    ) -> Result<ExternalReservationView> {
        self.write(|c| {
            let current = load_view(c, reservation_id)?;
            if !is_admin && &current.owner_id != actor {
                return Err(LedgerError::PolicyDenied(
                    "only the reservation owner or an administrator may release it".into(),
                ));
            }
            if current.released_at.is_some() {
                return Ok(current);
            }
            exec(
                c.conn,
                "UPDATE external_reservations
                 SET released_at = ?1, released_by = ?2, release_reason = ?3
                 WHERE id = ?4 AND released_at IS NULL",
                params![ms(c.now), actor.as_str(), reason, reservation_id.as_str()],
            )?;
            let released = load_view(c, reservation_id)?;
            emit(
                c,
                EntityKind::Reservation,
                reservation_id.as_str(),
                None,
                "reservation.released",
                json!({
                    "machine_id": released.machine_id,
                    "actor_id": actor,
                    "reason": reason,
                }),
            )?;
            Ok(released)
        })
    }

    /// O(1) indexed read check for whether any external reservation has reached its expiry.
    pub fn has_expiring_reservations(&self, now: UnixMillis) -> Result<bool> {
        self.read_single(|c| {
            let found = opt_row(
                c.conn,
                "SELECT 1 FROM external_reservations
                 WHERE released_at IS NULL AND expires_at IS NOT NULL AND expires_at <= ?1
                 LIMIT 1",
                params![ms(now)],
                |_| Ok(true),
            )?;
            Ok(found.unwrap_or(false))
        })
    }

    /// Mark all expired external reservations as released and emit `reservation.expired` events.
    pub fn expire_reservations(&self, now: UnixMillis) -> Result<Vec<ExternalReservationView>> {
        self.write(|c| {
            let sql = format!(
                "{RESERVATION_SELECT}
                 WHERE r.released_at IS NULL AND r.expires_at IS NOT NULL AND r.expires_at <= ?1
                 ORDER BY r.expires_at, r.id"
            );
            let due = all_rows(c.conn, &sql, params![ms(now)], view_from_row)?;
            if due.is_empty() {
                return Ok(Vec::new());
            }
            let mut expired = Vec::with_capacity(due.len());
            for mut view in due {
                let changed = exec(
                    c.conn,
                    "UPDATE external_reservations
                     SET released_at = ?1, release_reason = 'expired'
                     WHERE id = ?2 AND released_at IS NULL",
                    params![ms(now), view.id.as_str()],
                )?;
                if changed == 0 {
                    continue;
                }
                view.released_at = Some(now);
                view.release_reason = Some("expired".into());
                emit(
                    c,
                    EntityKind::Reservation,
                    view.id.as_str(),
                    None,
                    "reservation.expired",
                    json!({
                        "machine_id": view.machine_id,
                        "machine_name": view.machine_name,
                        "owner_id": view.owner_id,
                    }),
                )?;
                expired.push(view);
            }
            Ok(expired)
        })
    }
}
