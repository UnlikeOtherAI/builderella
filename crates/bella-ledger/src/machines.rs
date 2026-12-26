//! Machines: enrollment, inventory and policy revisions, connection state,
//! heartbeat observations and lifecycle.

use crate::attempts;
use crate::db::{
    Ctx, all_rows, count, enum_text, enumeration, exec, flag, id, int, json, ms, opt_id, opt_json,
    opt_row, opt_time, opt_uint, text, to_json, uint,
};
use crate::events::emit;
use crate::identity::{consume_pairing_code, ensure_hash_unused, require_role};
use crate::{
    AdaptiveRecord, EnrolledMachine, HeartbeatOutcome, HeldAttemptSummary, Ledger, LedgerError,
    MachineLiveness, MachineStatus, NewMachine, Result, SchedulerSnapshot, environments, jobs,
    projects,
};
use bella_core::UnixMillis;
use bella_core::api::{ActiveAttemptView, EntityKind, MachineView, Role};
use bella_core::ids::{BootId, Digest, JobId, MachineId, PrincipalId};
use bella_core::job::CleanupState;
use bella_core::machine::{
    AvailabilityFlag, Inventory, LocalControl, MachineLifecycle, MachinePolicy, Telemetry,
};
use bella_core::protocol::Heartbeat;
use bella_core::resources::ResourceVector;
use rusqlite::{Row, params};
use serde_json::json;
use std::collections::HashMap;

pub(crate) struct MachineRow {
    pub id: MachineId,
    pub name: String,
    pub lifecycle: MachineLifecycle,
    pub inventory: Inventory,
    pub policy: MachinePolicy,
    pub boot_id: Option<BootId>,
    pub connected: bool,
    pub connection_generation: u64,
    pub reconciled_epoch: Option<u64>,
    pub last_seen_at: Option<UnixMillis>,
    pub telemetry: Option<Telemetry>,
    pub effective_budget: Option<ResourceVector>,
    pub admitting: bool,
    pub worker_flags: Vec<AvailabilityFlag>,
    pub controller_flags: Vec<AvailabilityFlag>,
    pub local_control: LocalControl,
}

const MACHINE_COLUMNS: &str = "id, name, lifecycle, inventory, policy, boot_id, connected, \
     connection_generation, reconciled_epoch, last_seen_at, telemetry, \
     effective_budget, admitting, worker_flags, controller_flags, local_control";

fn machine_from(row: &Row<'_>) -> Result<MachineRow> {
    Ok(MachineRow {
        id: id(row, 0)?,
        name: text(row, 1)?,
        lifecycle: enumeration(row, 2)?,
        inventory: json(row, 3)?,
        policy: json(row, 4)?,
        boot_id: opt_id(row, 5)?,
        connected: flag(row, 6)?,
        connection_generation: uint(row, 7)?,
        reconciled_epoch: opt_uint(row, 8)?,
        last_seen_at: opt_time(row, 9)?,
        telemetry: opt_json(row, 10)?,
        effective_budget: opt_json(row, 11)?,
        admitting: flag(row, 12)?,
        worker_flags: json(row, 13)?,
        controller_flags: json(row, 14)?,
        local_control: json(row, 15)?,
    })
}

pub(crate) fn load(c: &Ctx<'_>, machine: &MachineId) -> Result<MachineRow> {
    opt_row(
        c.conn,
        &format!("SELECT {MACHINE_COLUMNS} FROM machines WHERE id = ?1"),
        params![machine.as_str()],
        machine_from,
    )?
    .ok_or_else(|| LedgerError::NotFound(format!("machine {machine}")))
}

pub(crate) fn guests(c: &Ctx<'_>, host: &MachineId) -> Result<Vec<MachineId>> {
    all_rows(
        c.conn,
        "SELECT id FROM machines WHERE json_extract(policy,'$.physical_host')=?1",
        params![host.as_str()],
        |r| id(r, 0),
    )
}

impl MachineRow {
    pub(crate) fn is_live(&self) -> bool {
        !matches!(
            self.lifecycle,
            MachineLifecycle::Retired | MachineLifecycle::Revoked
        )
    }
}

/// Sum of the machine's held reservations.
pub(crate) fn reserved(held: &[crate::AttemptRecord]) -> ResourceVector {
    held.iter().fold(ResourceVector::ZERO, |sum, attempt| {
        sum.saturating_add(&attempt.reserved)
    })
}

struct MachineHeld {
    active: Vec<ActiveAttemptView>,
    reserved: ResourceVector,
    has_quarantined: bool,
}

impl Default for MachineHeld {
    fn default() -> Self {
        Self {
            active: Vec::new(),
            reserved: ResourceVector::ZERO,
            has_quarantined: false,
        }
    }
}

fn assemble_status(c: &Ctx<'_>, row: MachineRow, held: MachineHeld) -> MachineStatus {
    let mut flags: Vec<AvailabilityFlag> = row
        .worker_flags
        .iter()
        .chain(&row.controller_flags)
        .copied()
        .collect();
    if held.has_quarantined {
        flags.push(AvailabilityFlag::Quarantined);
    }
    flags.sort();
    flags.dedup();

    let view = MachineView {
        id: row.id,
        name: row.name,
        lifecycle: row.lifecycle,
        connected: row.connected,
        flags,
        managed_ceiling: row.policy.managed_ceiling(&row.inventory.hardware),
        enforcement: row.inventory.native_enforcement(),
        policy: row.policy,
        inventory: row.inventory,
        telemetry: row.telemetry,
        last_seen_at: row.last_seen_at,
        local_control: row.local_control,
        effective_budget: row.effective_budget,
        reserved: held.reserved,
        attempts: held.active,
        adaptive: None,
    };
    MachineStatus {
        view,
        admitting: row.admitting,
        reconciled: row.reconciled_epoch == Some(c.epoch),
        boot_id: row.boot_id,
        connection_generation: row.connection_generation,
    }
}

fn status(c: &Ctx<'_>, row: MachineRow) -> Result<MachineStatus> {
    let mut held = MachineHeld::default();
    let rows = all_rows(
        c.conn,
        "SELECT a.id, a.job_id, p.name, j.recipe, a.phase, a.cleanup, a.reserved, a.uncertain, a.started_at
         FROM attempts a
         CROSS JOIN jobs j ON j.id = a.job_id
         JOIN projects p ON p.id = j.project_id
         WHERE a.machine_id = ?1 AND a.held = 1
         ORDER BY a.offered_at, a.id",
        params![row.id.as_str()],
        |r| {
            let reserved: ResourceVector = json(r, 6)?;
            let cleanup: CleanupState = enumeration(r, 5)?;
            Ok((
                ActiveAttemptView {
                    attempt_id: id(r, 0)?,
                    job_id: id(r, 1)?,
                    project_name: text(r, 2)?,
                    recipe: text(r, 3)?,
                    phase: enumeration(r, 4)?,
                    reserved,
                    uncertain: flag(r, 7)?,
                    started_at: opt_time(r, 8)?,
                },
                cleanup == CleanupState::Quarantined,
            ))
        },
    )?;
    for (view, is_quarantined) in rows {
        if is_quarantined {
            held.has_quarantined = true;
        }
        held.reserved.add_assign_saturating(&view.reserved);
        held.active.push(view);
    }
    Ok(assemble_status(c, row, held))
}

fn statuses(c: &Ctx<'_>) -> Result<Vec<MachineStatus>> {
    let sql = format!("SELECT {MACHINE_COLUMNS} FROM machines ORDER BY enrolled_at, id");
    let rows = all_rows(c.conn, &sql, params![], machine_from)?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }

    // Load all held attempts across the fleet in one joined query (no M+A N+1).
    let mut by_machine: HashMap<MachineId, MachineHeld> = HashMap::new();
    let attempt_rows = all_rows(
        c.conn,
        "SELECT a.machine_id, a.id, a.job_id, p.name, j.recipe, a.phase, a.cleanup, a.reserved, a.uncertain, a.started_at
         FROM attempts a
         CROSS JOIN jobs j ON j.id = a.job_id
         JOIN projects p ON p.id = j.project_id
         WHERE a.held = 1
         ORDER BY a.offered_at, a.id",
        params![],
        |r| {
            let machine_id: MachineId = id(r, 0)?;
            let reserved: ResourceVector = json(r, 7)?;
            let cleanup: CleanupState = enumeration(r, 6)?;
            Ok((
                machine_id,
                ActiveAttemptView {
                    attempt_id: id(r, 1)?,
                    job_id: id(r, 2)?,
                    project_name: text(r, 3)?,
                    recipe: text(r, 4)?,
                    phase: enumeration(r, 5)?,
                    reserved,
                    uncertain: flag(r, 8)?,
                    started_at: opt_time(r, 9)?,
                },
                cleanup == CleanupState::Quarantined,
            ))
        },
    )?;
    for (machine_id, view, is_quarantined) in attempt_rows {
        let entry = by_machine.entry(machine_id).or_default();
        if is_quarantined {
            entry.has_quarantined = true;
        }
        entry.reserved.add_assign_saturating(&view.reserved);
        entry.active.push(view);
    }

    Ok(rows
        .into_iter()
        .map(|row| {
            let held = by_machine.remove(&row.id).unwrap_or_default();
            assemble_status(c, row, held)
        })
        .collect())
}

/// A display name no other live machine uses, derived from `wanted`.
fn unique_name(c: &Ctx<'_>, wanted: &str, except: Option<&MachineId>) -> Result<String> {
    let base = if wanted.trim().is_empty() {
        "machine"
    } else {
        wanted.trim()
    };
    let mut candidate = base.to_string();
    let mut suffix = 1u32;
    loop {
        let taken = count(
            c.conn,
            "SELECT COUNT(*) FROM machines
             WHERE name = ?1 AND lifecycle NOT IN ('retired', 'revoked') AND id != ?2",
            params![candidate, except.map(MachineId::as_str).unwrap_or("")],
        )?;
        if taken == 0 {
            return Ok(candidate);
        }
        suffix += 1;
        candidate = format!("{base}-{suffix}");
    }
}

pub(crate) fn enroll(c: &Ctx<'_>, new: &NewMachine<'_>) -> Result<EnrolledMachine> {
    ensure_hash_unused(c, new.token_hash)?;
    let machine_id = MachineId::generate();
    let name = unique_name(c, new.name, None)?;
    let policy = MachinePolicy::defaults_for(new.profile);
    let mut inventory = new.inventory.clone();
    inventory.revision = inventory.revision.max(1);
    let inventory_json = to_json(&inventory)?;
    let inventory_hash = Digest::of_bytes(inventory_json.as_bytes());
    exec(
        c.conn,
        "INSERT INTO machines
             (id, name, token_hash, lifecycle, inventory, inventory_hash, policy, boot_id, local_control, enrolled_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            machine_id.as_str(),
            name,
            new.token_hash,
            enum_text(&MachineLifecycle::Ready)?,
            inventory_json,
            inventory_hash.as_str(),
            to_json(&policy)?,
            new.boot_id.as_str(),
            to_json(&LocalControl::default())?,
            ms(c.now)
        ],
    )?;
    emit(
        c,
        EntityKind::Machine,
        machine_id.as_str(),
        None,
        "machine.enrolled",
        json!({ "name": name, "profile": new.profile, "platform": inventory.os.platform }),
    )?;
    Ok(EnrolledMachine {
        fleet_id: c.fleet_id.clone(),
        machine_id,
        name,
        policy,
    })
}

/// Add or remove one controller-set condition. Returns whether it changed.
fn set_condition(
    c: &Ctx<'_>,
    machine: &MachineId,
    condition: AvailabilityFlag,
    on: bool,
) -> Result<bool> {
    let row = load(c, machine)?;
    let mut flags = row.controller_flags;
    let present = flags.contains(&condition);
    if present == on {
        return Ok(false);
    }
    if on {
        flags.push(condition);
        flags.sort();
    } else {
        flags.retain(|f| *f != condition);
    }
    exec(
        c.conn,
        "UPDATE machines SET controller_flags = ?1 WHERE id = ?2",
        params![to_json(&flags)?, machine.as_str()],
    )?;
    if on && condition == AvailabilityFlag::Unreachable {
        // A fresh frame can clear the liveness flags on the same socket.
        // Only a full attempt report on Hello restores dispatch eligibility.
        exec(
            c.conn,
            "UPDATE machines SET reconciled_epoch = NULL WHERE id = ?1",
            params![machine.as_str()],
        )?;
        attempts::mark_held_uncertain(c, machine)?;
    }
    let name = enum_text(&condition)?;
    let kind = if on {
        format!("machine.{name}")
    } else {
        format!("machine.{name}_cleared")
    };
    emit(
        c,
        EntityKind::Machine,
        machine.as_str(),
        None,
        &kind,
        serde_json::Value::Null,
    )?;
    Ok(true)
}

/// End a machine's membership and stop it from authenticating.
fn end_lifecycle(
    c: &Ctx<'_>,
    machine: &MachineId,
    to: MachineLifecycle,
    kind: &str,
) -> Result<bool> {
    let row = load(c, machine)?;
    if row.lifecycle == to {
        return Ok(false);
    }
    exec(
        c.conn,
        "UPDATE machines SET lifecycle = ?1, token_hash = NULL, connected = 0,
                reconciled_epoch = NULL, admitting = 0, retired_at = COALESCE(retired_at, ?2)
         WHERE id = ?3",
        params![enum_text(&to)?, ms(c.now), machine.as_str()],
    )?;
    emit(
        c,
        EntityKind::Machine,
        machine.as_str(),
        None,
        kind,
        serde_json::Value::Null,
    )?;
    Ok(true)
}

impl Ledger {
    /// Enroll a machine: a new [`MachineId`], the starting policy for its
    /// profile and lifecycle `Ready`. The machine is offered nothing until
    /// it connects and reconciles.
    pub fn enroll_machine(&self, new: &NewMachine<'_>) -> Result<EnrolledMachine> {
        self.write(|c| enroll(c, new))
    }

    /// Consume a pairing code and enroll the machine with the code's
    /// profile in one transaction: a code can never be spent without
    /// producing a machine, nor enroll two.
    pub fn enroll_with_pairing_code(
        &self,
        code_hash: &str,
        name: &str,
        token_hash: &str,
        boot_id: &BootId,
        inventory: &Inventory,
    ) -> Result<EnrolledMachine> {
        self.write(|c| {
            let profile = consume_pairing_code(c, code_hash)?;
            let new = NewMachine {
                name,
                token_hash,
                boot_id,
                inventory,
                profile,
            };
            enroll(c, &new)
        })
    }

    /// Store a machine's inventory. The stored revision increases by one
    /// when the content differs from what is stored and stays the same
    /// otherwise; the revision in `inventory` is ignored. Returns the
    /// stored revision.
    pub fn update_inventory(&self, machine: &MachineId, inventory: &Inventory) -> Result<u64> {
        self.write(|c| {
            let row = load(c, machine)?;
            let mut incoming = inventory.clone();
            incoming.revision = row.inventory.revision;
            if incoming == row.inventory {
                return Ok(row.inventory.revision);
            }
            incoming.revision = row.inventory.revision + 1;
            let inventory_json = to_json(&incoming)?;
            let inventory_hash = Digest::of_bytes(inventory_json.as_bytes());
            exec(
                c.conn,
                "UPDATE machines SET inventory = ?1, inventory_hash = ?2 WHERE id = ?3",
                params![inventory_json, inventory_hash.as_str(), machine.as_str()],
            )?;
            emit(
                c,
                EntityKind::Machine,
                machine.as_str(),
                None,
                "machine.inventory_changed",
                json!({ "revision": incoming.revision }),
            )?;
            Ok(incoming.revision)
        })
    }

    /// Replace a machine's policy. `actor` must be an administrator; the
    /// check runs in the same transaction as the change. The ledger assigns
    /// `revision = previous + 1` and ignores the revision in `policy`. A
    /// policy equal to the stored one changes nothing.
    pub fn replace_machine_policy(
        &self,
        actor: &PrincipalId,
        machine: &MachineId,
        policy: &MachinePolicy,
    ) -> Result<MachinePolicy> {
        self.update_machine_policy_fields(actor, machine, policy, true, true)
    }

    /// Preserve membership atomically on ordinary policy edits.
    pub fn update_machine_policy(
        &self,
        actor: &PrincipalId,
        machine: &MachineId,
        policy: &MachinePolicy,
        change_physical_host: bool,
    ) -> Result<MachinePolicy> {
        self.update_machine_policy_fields(actor, machine, policy, change_physical_host, false)
    }

    /// Replace a machine's policy while optionally preserving opt-in fields
    /// that older clients do not send.
    pub fn update_machine_policy_fields(
        &self,
        actor: &PrincipalId,
        machine: &MachineId,
        policy: &MachinePolicy,
        change_physical_host: bool,
        change_dedicated_to: bool,
    ) -> Result<MachinePolicy> {
        self.write(|c| {
            let actor = require_role(c, actor, Role::Admin)?;
            let row = load(c, machine)?;
            let mut next = policy.clone();
            if !change_physical_host {
                next.physical_host.clone_from(&row.policy.physical_host);
            }
            if !change_dedicated_to {
                next.dedicated_to.clone_from(&row.policy.dedicated_to);
            } else {
                let mut normalized = Vec::with_capacity(next.dedicated_to.len());
                for rule in next.dedicated_to {
                    let rule = rule.canonical();
                    if !rule.is_valid() {
                        return Err(LedgerError::Invalid(format!(
                            "invalid dedication rule `{rule}`"
                        )));
                    }
                    if !normalized.contains(&rule) {
                        normalized.push(rule);
                    }
                }
                next.dedicated_to = normalized;
            }
            next.revision = row.policy.revision;
            if next == row.policy {
                return Ok(row.policy);
            }
            if next.physical_host != row.policy.physical_host {
                if row.policy.physical_host.is_some()
                    && !attempts::held_on_machine(c, machine)?.is_empty()
                {
                    return Err(LedgerError::Conflict(
                        "wait for guest reservations to be released before detaching".into(),
                    ));
                }
                if let Some(parent) = &next.physical_host {
                    let host = load(c, parent)?;
                    if parent == machine
                        || host.policy.physical_host.is_some()
                        || !host.is_live()
                        || !guests(c, machine)?.is_empty()
                    {
                        return Err(LedgerError::Invalid(
                            "physical host must be a distinct enrolled root, without nested guests"
                                .into(),
                        ));
                    }
                }
            }
            next.revision = row.policy.revision + 1;
            exec(
                c.conn,
                "UPDATE machines SET policy = ?1 WHERE id = ?2",
                params![to_json(&next)?, machine.as_str()],
            )?;
            emit(
                c,
                EntityKind::Machine,
                machine.as_str(),
                None,
                "machine.policy_changed",
                json!({ "revision": next.revision, "by": actor.id }),
            )?;
            Ok(next)
        })
    }

    pub fn machine_policy(&self, machine: &MachineId) -> Result<MachinePolicy> {
        self.read_single(|c| Ok(load(c, machine)?.policy))
    }

    /// Change a machine's display name. A name used by another live machine
    /// is a conflict.
    pub fn rename_machine(&self, machine: &MachineId, name: &str) -> Result<()> {
        self.write(|c| {
            let row = load(c, machine)?;
            let name = name.trim();
            if name.is_empty() {
                return Err(LedgerError::Invalid("empty machine name".into()));
            }
            if row.name == name {
                return Ok(());
            }
            if unique_name(c, name, Some(machine))? != name {
                return Err(LedgerError::Conflict(format!(
                    "another machine is already named `{name}`"
                )));
            }
            exec(
                c.conn,
                "UPDATE machines SET name = ?1 WHERE id = ?2",
                params![name, machine.as_str()],
            )?;
            emit(
                c,
                EntityKind::Machine,
                machine.as_str(),
                None,
                "machine.renamed",
                json!({ "from": row.name, "to": name }),
            )?;
            Ok(())
        })?;
        self.bump_auth_generation();
        Ok(())
    }

    /// Record that the machine opened control connection
    /// `connection_generation`. A connection older than the newest one seen
    /// is refused. The machine still has to reconcile before it is offered
    /// work.
    pub fn machine_connected(&self, machine: &MachineId, connection_generation: u64) -> Result<()> {
        self.write(|c| {
            let row = load(c, machine)?;
            if !row.is_live() {
                return Err(LedgerError::Unauthorized(format!(
                    "machine {machine} is no longer enrolled"
                )));
            }
            if connection_generation < row.connection_generation {
                return Err(LedgerError::StaleConnection {
                    machine: machine.clone(),
                    got: connection_generation,
                    current: row.connection_generation,
                });
            }
            exec(
                c.conn,
                "UPDATE machines SET connected = 1, connection_generation = ?1, heartbeat_seq = 0,
                        reconciled_epoch = NULL, last_seen_at = ?2
                 WHERE id = ?3",
                params![int(connection_generation)?, ms(c.now), machine.as_str()],
            )?;
            // A new control connection starts a new observation window.
            exec(
                c.conn,
                "UPDATE attempts SET measured_cpu_milli=NULL, usage_sample_at=NULL,
                 usage_sent_at=NULL, attempt_contact_at=NULL, observation_resumed_at=?2 WHERE machine_id=?1 AND held=1",
                params![machine.as_str(), ms(c.now)],
            )?;
            emit(
                c,
                EntityKind::Machine,
                machine.as_str(),
                None,
                "machine.connected",
                json!({ "connection_generation": connection_generation }),
            )?;
            Ok(())
        })
    }

    /// Record that connection `connection_generation` closed. Returns
    /// `false`, changing nothing, when a newer connection has replaced it.
    /// A disconnect releases nothing; the machine must reconcile again
    /// before it is offered work.
    pub fn machine_disconnected(
        &self,
        machine: &MachineId,
        connection_generation: u64,
    ) -> Result<bool> {
        self.write(|c| {
            let row = load(c, machine)?;
            if !row.connected || row.connection_generation != connection_generation {
                return Ok(false);
            }
            exec(
                c.conn,
                "UPDATE machines SET connected = 0, reconciled_epoch = NULL, admitting = 0
                 WHERE id = ?1",
                params![machine.as_str()],
            )?;
            emit(
                c,
                EntityKind::Machine,
                machine.as_str(),
                None,
                "machine.disconnected",
                json!({ "connection_generation": connection_generation }),
            )?;
            Ok(true)
        })
    }

    /// Store what a heartbeat observed: last-seen time, telemetry,
    /// effective budget, admission, flags, local controls and the usage of
    /// the attempts it lists. A heartbeat from a connection older than the
    /// current one is refused. The stored boot id is not changed here;
    /// only [`Ledger::reconcile`] accepts a new boot.
    pub fn record_heartbeat(&self, heartbeat: &Heartbeat) -> Result<HeartbeatOutcome> {
        // A heartbeat is superseded within seconds; losing the last one to a
        // power cut costs nothing, so its commit does not wait for the disk.
        self.write_relaxed(|c| {
            let machine = &heartbeat.machine_id;
            // Read only the columns heartbeat processing inspects (skips inventory/telemetry/budget/policy JSON).
            let hb_row = opt_row(
                c.conn,
                "SELECT lifecycle, connection_generation, boot_id, heartbeat_seq,
                        reconciled_epoch, json_extract(policy, '$.revision'),
                        worker_flags, local_control
                 FROM machines WHERE id = ?1",
                params![machine.as_str()],
                |r| {
                    Ok((
                        enumeration::<MachineLifecycle, _>(r, 0)?,
                        uint(r, 1)?,
                        opt_id::<BootId, _>(r, 2)?,
                        uint(r, 3)?,
                        opt_uint(r, 4)?,
                        opt_uint(r, 5)?.unwrap_or(0),
                        json::<Vec<AvailabilityFlag>, _>(r, 6)?,
                        json::<LocalControl, _>(r, 7)?,
                    ))
                },
            )?
            .ok_or_else(|| LedgerError::NotFound(format!("machine {machine}")))?;
            let (
                lifecycle,
                connection_generation,
                boot_id,
                heartbeat_seq,
                reconciled_epoch,
                policy_revision,
                worker_flags,
                local_control,
            ) = hb_row;
            if matches!(lifecycle, MachineLifecycle::Retired | MachineLifecycle::Revoked) {
                return Err(LedgerError::Unauthorized(format!(
                    "machine {machine} is no longer enrolled"
                )));
            }
            if heartbeat.connection_generation < connection_generation {
                return Err(LedgerError::StaleConnection {
                    machine: machine.clone(),
                    got: heartbeat.connection_generation,
                    current: connection_generation,
                });
            }
            let new_connection = heartbeat.connection_generation > connection_generation;
            let boot_changed = boot_id.as_ref() != Some(&heartbeat.boot_id);
            let regressed = !new_connection && heartbeat.seq <= heartbeat_seq;
            let mut flags = heartbeat.flags.clone();
            flags.sort();
            flags.dedup();

            exec(
                c.conn,
                "UPDATE machines SET connection_generation = ?1, heartbeat_seq = ?2,
                        last_seen_at = ?3, telemetry = ?4, effective_budget = ?5, admitting = ?6,
                        worker_flags = ?7, local_control = ?8
                 WHERE id = ?9",
                params![
                    int(heartbeat.connection_generation)?,
                    int(heartbeat.seq)?,
                    ms(c.now),
                    to_json(&heartbeat.telemetry)?,
                    to_json(&heartbeat.effective_budget)?,
                    heartbeat.admitting,
                    to_json(&flags)?,
                    to_json(&heartbeat.local_control)?,
                    machine.as_str()
                ],
            )?;
            let valid_sample =
                !boot_changed && !regressed && !new_connection && reconciled_epoch == Some(c.epoch);
            for report in &heartbeat.attempts {
                if let Some(usage) = &report.usage {
                    let sampled = report.usage_sampled_at.filter(|t| {
                        valid_sample
                            && t.0 <= heartbeat.sent_at.0
                            && heartbeat.sent_at.0 - t.0 <= 30_000
                    });
                    let observed = sampled.map(|t| {
                        crate::db::clamp_int(c.now.0.saturating_sub(heartbeat.sent_at.0 - t.0))
                    });
                    exec(
                        c.conn,
                        "UPDATE attempts SET
                           observation_resumed_at = CASE WHEN NOT ?5 OR
                             (?4 - COALESCE(attempt_contact_at, observation_started_at, ?4)) NOT BETWEEN 0 AND 30000
                             THEN ?4 ELSE observation_resumed_at END,
                           attempt_contact_at = CASE WHEN ?5 THEN ?4 END,
                           measured_cpu_milli = CASE
                             WHEN ?9 IS NULL THEN NULL
                             WHEN ?9 = usage_sent_at THEN measured_cpu_milli
                             WHEN (?9 - usage_sent_at) BETWEEN 1000 AND 30000
                               AND (?7 - usage_sample_at) BETWEEN 0 AND 30000
                               AND ?8 >= json_extract(usage, '$.cpu_time_ms')
                             THEN CAST((?8 - json_extract(usage, '$.cpu_time_ms')) * 1000.0
                                   / (?9 - usage_sent_at) AS INTEGER) END,
                           usage_sample_at = CASE WHEN ?9 = usage_sent_at THEN usage_sample_at ELSE ?7 END,
                           usage_sent_at = ?9,
                           usage = ?6
                         WHERE id = ?1 AND machine_id = ?2 AND generation = ?3 AND held = 1",
                        params![
                            report.attempt.attempt_id.as_str(),
                            machine.as_str(),
                            report.attempt.generation,
                            ms(c.now),
                            valid_sample,
                            to_json(usage)?,
                            observed,
                            crate::db::clamp_int(usage.cpu_time_ms),
                            sampled.map(ms),
                        ],
                    )?;
                } else {
                    exec(
                        c.conn,
                        "UPDATE attempts SET observation_resumed_at=CASE WHEN NOT ?5 OR
                           (?4 - COALESCE(attempt_contact_at, observation_started_at, ?4)) NOT BETWEEN 0 AND 30000
                           THEN ?4 ELSE observation_resumed_at END,
                           attempt_contact_at=CASE WHEN ?5 THEN ?4 END
                         WHERE id=?1 AND machine_id=?2 AND generation=?3 AND held=1",
                        params![
                            report.attempt.attempt_id.as_str(),
                            machine.as_str(),
                            report.attempt.generation,
                            ms(c.now),
                            valid_sample
                        ],
                    )?;
                }
            }
            let mut events_emitted = false;
            if flags != worker_flags {
                emit(
                    c,
                    EntityKind::Machine,
                    machine.as_str(),
                    None,
                    "machine.flags_changed",
                    json!({ "flags": flags }),
                )?;
                events_emitted = true;
            }
            if heartbeat.local_control != local_control {
                emit(
                    c,
                    EntityKind::Machine,
                    machine.as_str(),
                    None,
                    "machine.local_control_changed",
                    json!({ "local_control": heartbeat.local_control }),
                )?;
                events_emitted = true;
            }
            Ok(HeartbeatOutcome {
                needs_reconcile: boot_changed
                    || regressed
                    || new_connection
                    || reconciled_epoch != Some(c.epoch),
                policy_stale: heartbeat.policy_revision != policy_revision,
                policy_revision,
                events_emitted,
            })
        })
    }

    /// Set or clear a condition the controller observes or decides:
    /// `Stale`, `Unreachable`, `Draining`, `Upgrading` and so on. Conditions
    /// the worker reports arrive through heartbeats and are kept
    /// separately; a machine's view shows the union. Returns whether
    /// anything changed. Setting a condition releases nothing.
    pub fn set_machine_condition(
        &self,
        machine: &MachineId,
        condition: AvailabilityFlag,
        on: bool,
    ) -> Result<bool> {
        self.write(|c| set_condition(c, machine, condition, on))
    }

    /// Retire a machine: it stops authenticating and is offered nothing.
    /// Reservations it holds stay held until they are released by proof,
    /// reconciliation or an operator. Returns `false` if already retired.
    pub fn retire_machine(&self, machine: &MachineId) -> Result<bool> {
        let changed = self
            .write(|c| end_lifecycle(c, machine, MachineLifecycle::Retired, "machine.retired"))?;
        if changed {
            self.bump_auth_generation();
        }
        Ok(changed)
    }

    /// Revoke a machine's credentials because they may be compromised.
    /// Like [`Ledger::retire_machine`], with lifecycle `Revoked`.
    pub fn revoke_machine(&self, machine: &MachineId) -> Result<bool> {
        let changed = self
            .write(|c| end_lifecycle(c, machine, MachineLifecycle::Revoked, "machine.revoked"))?;
        if changed {
            self.bump_auth_generation();
        }
        Ok(changed)
    }

    /// One machine as the API shows it. `reserved` is the sum of its held
    /// reservations, including uncertain and quarantined ones.
    pub fn machine_view(&self, machine: &MachineId) -> Result<MachineView> {
        Ok(self.machine_status(machine)?.view)
    }

    /// Every machine, in enrollment order.
    pub fn machine_views(&self) -> Result<Vec<MachineView>> {
        Ok(self
            .machine_statuses()?
            .into_iter()
            .map(|status| status.view)
            .collect())
    }

    /// A machine's view plus what the scheduler needs beyond it.
    pub fn machine_status(&self, machine: &MachineId) -> Result<MachineStatus> {
        self.read(|c| status(c, load(c, machine)?))
    }

    /// Every machine's status, in enrollment order.
    pub fn machine_statuses(&self) -> Result<Vec<MachineStatus>> {
        self.read(statuses)
    }

    /// Lightweight projection of all live machines for periodic liveness sweeps,
    /// avoiding inventory/policy/telemetry JSON deserialization and N+1 attempt queries.
    pub fn machine_liveness(&self) -> Result<Vec<MachineLiveness>> {
        self.read_single(|c| {
            all_rows(
                c.conn,
                "SELECT m.id, m.lifecycle, m.connected, m.last_seen_at,
                        m.worker_flags, m.controller_flags,
                        EXISTS(SELECT 1 FROM attempts a WHERE a.machine_id = m.id AND a.held = 1)
                 FROM machines m
                 WHERE m.lifecycle NOT IN ('retired', 'revoked')
                 ORDER BY m.enrolled_at, m.id",
                params![],
                |r| {
                    let wf: Vec<AvailabilityFlag> = json(r, 4)?;
                    let cf: Vec<AvailabilityFlag> = json(r, 5)?;
                    let has_stale_flag = wf.contains(&AvailabilityFlag::Stale)
                        || cf.contains(&AvailabilityFlag::Stale);
                    let has_unreachable_flag = wf.contains(&AvailabilityFlag::Unreachable)
                        || cf.contains(&AvailabilityFlag::Unreachable);
                    Ok(MachineLiveness {
                        id: id(r, 0)?,
                        lifecycle: enumeration(r, 1)?,
                        connected: flag(r, 2)?,
                        last_seen_at: opt_time(r, 3)?,
                        has_stale_flag,
                        has_unreachable_flag,
                        has_held_attempts: flag(r, 6)?,
                    })
                },
            )
        })
    }

    /// Load every persisted per-machine adaptive load state.
    pub fn load_machine_adaptations(&self) -> Result<Vec<AdaptiveRecord>> {
        self.read_single(|c| {
            all_rows(
                c.conn,
                "SELECT machine_id, cpu_scale_bps, clean_runs, distress_events,
                        last_distress_at, last_distress_reason, updated_at,
                        memory_scale_bps, evictions, last_eviction_at
                 FROM machine_adaptation",
                params![],
                |r| {
                    let scale = u16::try_from(uint(r, 1)?).unwrap_or(10_000);
                    let clean_runs = u32::try_from(uint(r, 2)?).unwrap_or(u32::MAX);
                    let distress_events = u32::try_from(uint(r, 3)?).unwrap_or(u32::MAX);
                    let last_distress_reason: Option<String> = r.get(5)?;
                    Ok(AdaptiveRecord {
                        machine_id: id(r, 0)?,
                        cpu_scale_bps: scale,
                        clean_runs,
                        distress_events,
                        last_distress_at: opt_time(r, 4)?,
                        last_distress_reason,
                        updated_at: UnixMillis(uint(r, 6)?),
                        memory_scale_bps: u16::try_from(uint(r, 7)?).unwrap_or(10_000),
                        evictions: u32::try_from(uint(r, 8)?).unwrap_or(u32::MAX),
                        last_eviction_at: opt_time(r, 9)?,
                    })
                },
            )
        })
    }

    /// Persist one machine's updated adaptive load state.
    pub fn save_machine_adaptation(&self, record: &AdaptiveRecord) -> Result<()> {
        self.write(|c| {
            exec(
                c.conn,
                "INSERT INTO machine_adaptation (
                     machine_id, cpu_scale_bps, clean_runs, distress_events,
                     last_distress_at, last_distress_reason, updated_at,
                     memory_scale_bps, evictions, last_eviction_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT (machine_id) DO UPDATE SET
                     cpu_scale_bps = excluded.cpu_scale_bps,
                     clean_runs = excluded.clean_runs,
                     distress_events = excluded.distress_events,
                     last_distress_at = excluded.last_distress_at,
                     last_distress_reason = excluded.last_distress_reason,
                     updated_at = excluded.updated_at,
                     memory_scale_bps = excluded.memory_scale_bps,
                     evictions = excluded.evictions,
                     last_eviction_at = excluded.last_eviction_at",
                params![
                    record.machine_id.as_str(),
                    i64::from(record.cpu_scale_bps),
                    i64::from(record.clean_runs),
                    i64::from(record.distress_events),
                    record.last_distress_at.map(ms),
                    record.last_distress_reason.as_deref(),
                    ms(record.updated_at),
                    i64::from(record.memory_scale_bps),
                    i64::from(record.evictions),
                    record.last_eviction_at.map(ms),
                ],
            )?;
            Ok(())
        })
    }

    /// Everything the scheduler needs, read in one consistent snapshot.
    /// Pass `queue_limit = None` for planning or warning checks that do not
    /// inspect queued jobs.
    pub fn scheduler_snapshot(&self, queue_limit: Option<u32>) -> Result<SchedulerSnapshot> {
        self.read(|c| self.load_scheduler_snapshot(c, queue_limit))
    }

    /// Like [`Self::scheduler_snapshot`], but checks whether any job is queued
    /// first and returns `Ok(None)` immediately when the queue is empty without
    /// loading machines, inventories, policies, projects, or held attempts.
    pub fn scheduler_snapshot_if_queued(&self, limit: u32) -> Result<Option<SchedulerSnapshot>> {
        self.read(|c| {
            let has_queued = opt_row(
                c.conn,
                "SELECT 1 FROM jobs WHERE phase = 'queued' LIMIT 1",
                params![],
                |_| Ok(()),
            )?
            .is_some();
            if !has_queued {
                return Ok(None);
            }
            self.load_scheduler_snapshot(c, Some(limit)).map(Some)
        })
    }

    fn load_scheduler_snapshot(
        &self,
        c: &Ctx<'_>,
        queue_limit: Option<u32>,
    ) -> Result<SchedulerSnapshot> {
        let machine_rows = all_rows(
            c.conn,
            &format!(
                "SELECT {MACHINE_COLUMNS} FROM machines WHERE lifecycle = 'ready' ORDER BY enrolled_at, id"
            ),
            params![],
            machine_from,
        )?;

        // Load every held attempt once and populate both per-machine active
        // views and the flat `held_attempts` summary vector in a single pass.
        let mut by_machine: HashMap<MachineId, MachineHeld> = HashMap::new();
        let mut held_attempts: Vec<HeldAttemptSummary> = Vec::new();
        let attempt_rows = all_rows(
            c.conn,
            "SELECT a.machine_id, a.id, a.job_id, j.project_id, p.name, j.session_id,
                    j.priority, j.recipe, a.phase, a.cleanup, a.reserved, a.uncertain,
                    a.started_at
             FROM attempts a
             CROSS JOIN jobs j ON j.id = a.job_id
             JOIN projects p ON p.id = j.project_id
             WHERE a.held = 1
             ORDER BY a.offered_at, a.id",
            params![],
            |r| {
                let machine_id: MachineId = id(r, 0)?;
                let attempt_id = id(r, 1)?;
                let job_id: JobId = id(r, 2)?;
                let project_id = id(r, 3)?;
                let project_name = text(r, 4)?;
                let session_id = opt_id(r, 5)?;
                let priority = enumeration(r, 6)?;
                let recipe = text(r, 7)?;
                let phase = enumeration(r, 8)?;
                let cleanup: CleanupState = enumeration(r, 9)?;
                let reserved: ResourceVector = json(r, 10)?;
                let uncertain = flag(r, 11)?;
                let started_at = opt_time(r, 12)?;
                Ok((
                    machine_id,
                    attempt_id,
                    job_id,
                    project_id,
                    project_name,
                    session_id,
                    priority,
                    recipe,
                    phase,
                    cleanup == CleanupState::Quarantined,
                    reserved,
                    uncertain,
                    started_at,
                ))
            },
        )?;
        for (
            machine_id,
            attempt_id,
            job_id,
            project_id,
            project_name,
            session_id,
            priority,
            recipe,
            phase,
            is_quarantined,
            reserved,
            uncertain,
            started_at,
        ) in attempt_rows
        {
            held_attempts.push(HeldAttemptSummary {
                machine_id: machine_id.clone(),
                job_id: job_id.clone(),
                project_id,
                session_id,
                priority,
                phase,
                reserved: reserved.clone(),
            });
            let entry = by_machine.entry(machine_id).or_default();
            if is_quarantined {
                entry.has_quarantined = true;
            }
            entry.reserved.add_assign_saturating(&reserved);
            entry.active.push(ActiveAttemptView {
                attempt_id,
                job_id,
                project_name,
                recipe,
                phase,
                reserved,
                uncertain,
                started_at,
            });
        }
        let machines = machine_rows
            .into_iter()
            .map(|row| {
                let held = by_machine.remove(&row.id).unwrap_or_default();
                assemble_status(c, row, held)
            })
            .collect();
        let projects = projects::list(c)?;
        let live_environments = environments::live_counts_by_project(c)?;
        let queued = match queue_limit {
            Some(limit) => {
                jobs::queued_snapshots_in_tx(c, limit, &self.spec_cache, &self.snapshot_meta_cache)?
            }
            None => Vec::new(),
        };
        Ok(SchedulerSnapshot {
            machines,
            held_attempts,
            projects,
            live_environments,
            queued,
        })
    }
}

pub(crate) fn views(c: &Ctx<'_>) -> Result<Vec<MachineView>> {
    Ok(statuses(c)?.into_iter().map(|status| status.view).collect())
}
