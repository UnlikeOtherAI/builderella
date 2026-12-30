//! Machines: enrollment, inventory and policy revisions, connection state,
//! heartbeat observations and lifecycle.

use crate::attempts;
use crate::db::{
    Ctx, all_rows, count, enum_text, enumeration, exec, flag, id, int, json, ms, opt_digest,
    opt_id, opt_json, opt_row, opt_time, opt_uint, text, to_json, uint,
};
use crate::events::emit;
use crate::identity::{consume_pairing_code, ensure_hash_unused, require_role};
use crate::{
    AdaptiveRecord, EnrolledMachine, HeartbeatOutcome, HeldAttemptSummary, Ledger, LedgerError,
    MachineLiveness, MachineStatus, NewMachine, Result, SchedulerSnapshot, WorkerHandshakeResult,
    environments, jobs, projects,
};
use bella_core::UnixMillis;
use bella_core::api::{ActiveAttemptView, EntityKind, MachineView, Role};
use bella_core::ids::{BootId, Digest, MachineId, PrincipalId};
use bella_core::job::CleanupState;
use bella_core::machine::{
    AvailabilityFlag, Inventory, LocalControl, MachineLifecycle, MachinePolicy, Telemetry,
};
use bella_core::protocol::{AttemptReport, Heartbeat};
use bella_core::resources::ResourceVector;
use rusqlite::{Row, params};
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

/// Explicit opt-in flags for protected [`MachinePolicy`] fields so legacy
/// edits preserve them and newer clients can update several atomically.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PolicyEditOptions {
    pub change_physical_host: bool,
    pub change_dedicated_to: bool,
    pub change_prefer_workloads: bool,
}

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

const MACHINE_COLUMNS: &str = "m.id, m.name, m.lifecycle, m.inventory, m.policy, m.boot_id, m.connected, \
     m.connection_generation, m.reconciled_epoch, r.last_seen_at, r.telemetry, \
     r.effective_budget, r.admitting, r.worker_flags, m.controller_flags, r.local_control";

const MACHINE_SLIM_COLUMNS: &str = "m.id, m.name, m.lifecycle, m.inventory_digest, m.policy_revision, \
     m.boot_id, m.connected, m.connection_generation, m.reconciled_epoch, r.last_seen_at, r.telemetry, \
     r.effective_budget, r.admitting, r.worker_flags, m.controller_flags, r.local_control";

const MACHINE_FROM: &str = "FROM machines m JOIN machine_runtime r ON r.machine_id = m.id";

type StaticCache = Mutex<HashMap<MachineId, (Digest, u64, Arc<Inventory>, Arc<MachinePolicy>)>>;

struct SlimMachineRow {
    id: MachineId,
    name: String,
    lifecycle: MachineLifecycle,
    inventory_digest: Option<Digest>,
    policy_revision: u64,
    boot_id: Option<BootId>,
    connected: bool,
    connection_generation: u64,
    reconciled_epoch: Option<u64>,
    last_seen_at: Option<UnixMillis>,
    telemetry: Option<Telemetry>,
    effective_budget: Option<ResourceVector>,
    admitting: bool,
    worker_flags: Vec<AvailabilityFlag>,
    controller_flags: Vec<AvailabilityFlag>,
    local_control: LocalControl,
}

fn slim_machine_from(row: &Row<'_>) -> Result<SlimMachineRow> {
    Ok(SlimMachineRow {
        id: id(row, 0)?,
        name: text(row, 1)?,
        lifecycle: enumeration(row, 2)?,
        inventory_digest: opt_digest(row, 3)?,
        policy_revision: uint(row, 4)?,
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

fn hydrate_slim(c: &Ctx<'_>, slim: SlimMachineRow, cache: &StaticCache) -> Result<MachineRow> {
    let cached = slim.inventory_digest.as_ref().and_then(|inv_digest| {
        let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        guard.get(&slim.id).and_then(|(d, rev, inv, pol)| {
            if d == inv_digest && *rev == slim.policy_revision {
                Some((Arc::clone(inv), Arc::clone(pol)))
            } else {
                None
            }
        })
    });
    let (inventory, policy) = match cached {
        Some((inv, pol)) => ((*inv).clone(), (*pol).clone()),
        None => {
            let (inv_text, pol_text) = opt_row(
                c.conn,
                "SELECT inventory, policy FROM machines WHERE id = ?1",
                params![slim.id.as_str()],
                |r| Ok((text(r, 0)?, text(r, 1)?)),
            )?
            .ok_or_else(|| LedgerError::NotFound(format!("machine {}", slim.id)))?;
            let inv_digest = slim
                .inventory_digest
                .unwrap_or_else(|| Digest::of_bytes(inv_text.as_bytes()));
            let inv: Inventory = crate::db::from_json(&inv_text)?;
            let pol: MachinePolicy = crate::db::from_json(&pol_text)?;
            let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.len() >= 256 && !guard.contains_key(&slim.id) {
                guard.clear();
            }
            guard.insert(
                slim.id.clone(),
                (
                    inv_digest,
                    pol.revision,
                    Arc::new(inv.clone()),
                    Arc::new(pol.clone()),
                ),
            );
            (inv, pol)
        }
    };
    Ok(MachineRow {
        id: slim.id,
        name: slim.name,
        lifecycle: slim.lifecycle,
        inventory,
        policy,
        boot_id: slim.boot_id,
        connected: slim.connected,
        connection_generation: slim.connection_generation,
        reconciled_epoch: slim.reconciled_epoch,
        last_seen_at: slim.last_seen_at,
        telemetry: slim.telemetry,
        effective_budget: slim.effective_budget,
        admitting: slim.admitting,
        worker_flags: slim.worker_flags,
        controller_flags: slim.controller_flags,
        local_control: slim.local_control,
    })
}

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
        &format!("SELECT {MACHINE_COLUMNS} {MACHINE_FROM} WHERE m.id = ?1"),
        params![machine.as_str()],
        machine_from,
    )?
    .ok_or_else(|| LedgerError::NotFound(format!("machine {machine}")))
}

pub(crate) fn guests(c: &Ctx<'_>, host: &MachineId) -> Result<Vec<MachineId>> {
    all_rows(
        c.conn,
        "SELECT id FROM machines WHERE physical_host = ?1",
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

fn assemble_status(
    c: &Ctx<'_>,
    row: MachineRow,
    held: MachineHeld,
    external: crate::reservations::ActiveMachineReservations,
) -> MachineStatus {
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
        external_reservations: external.list,
        external_reserved: external.reserved,
        external_exclusive: external.exclusive,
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
    let external = crate::reservations::active_for_machine(c, &row.id)?;
    Ok(assemble_status(c, row, held, external))
}

fn statuses_and_held_cached(
    c: &Ctx<'_>,
    ready_only: bool,
    static_cache: &StaticCache,
    collect_summaries: bool,
) -> Result<(Vec<MachineStatus>, Vec<HeldAttemptSummary>)> {
    let sql = if ready_only {
        format!(
            "SELECT {MACHINE_SLIM_COLUMNS} {MACHINE_FROM} WHERE m.lifecycle = 'ready' ORDER BY m.enrolled_at, m.id"
        )
    } else {
        format!("SELECT {MACHINE_SLIM_COLUMNS} {MACHINE_FROM} ORDER BY m.enrolled_at, m.id")
    };
    let slim_rows = all_rows(c.conn, &sql, params![], slim_machine_from)?;
    let mut rows = Vec::with_capacity(slim_rows.len());
    for slim in slim_rows {
        rows.push(hydrate_slim(c, slim, static_cache)?);
    }

    // Load all held attempts across the fleet in one joined query (no M+A N+1
    // and no second query for `scheduler_snapshot` summaries).
    let mut by_machine: HashMap<MachineId, MachineHeld> = HashMap::new();
    let mut summaries = Vec::new();
    if !rows.is_empty() || collect_summaries {
        let attempt_rows = all_rows(
            c.conn,
            "SELECT a.machine_id, a.id, a.job_id, p.name, j.recipe, a.phase, a.cleanup,
                    a.reserved, a.uncertain, a.started_at,
                    j.project_id, j.session_id, j.priority
             FROM attempts a
             CROSS JOIN jobs j ON j.id = a.job_id
             JOIN projects p ON p.id = j.project_id
             WHERE a.held = 1
             ORDER BY a.offered_at, a.id",
            params![],
            |r| {
                let machine_id: MachineId = id(r, 0)?;
                let attempt_id = id(r, 1)?;
                let job_id: bella_core::ids::JobId = id(r, 2)?;
                let phase = enumeration(r, 5)?;
                let cleanup: CleanupState = enumeration(r, 6)?;
                let reserved: ResourceVector = json(r, 7)?;
                let summary = if collect_summaries {
                    Some(HeldAttemptSummary {
                        machine_id: machine_id.clone(),
                        job_id: job_id.clone(),
                        project_id: id(r, 10)?,
                        session_id: opt_id(r, 11)?,
                        priority: enumeration(r, 12)?,
                        phase,
                        reserved: reserved.clone(),
                    })
                } else {
                    None
                };
                Ok((
                    machine_id,
                    ActiveAttemptView {
                        attempt_id,
                        job_id,
                        project_name: text(r, 3)?,
                        recipe: text(r, 4)?,
                        phase,
                        reserved,
                        uncertain: flag(r, 8)?,
                        started_at: opt_time(r, 9)?,
                    },
                    cleanup == CleanupState::Quarantined,
                    summary,
                ))
            },
        )?;
        for (machine_id, view, is_quarantined, summary) in attempt_rows {
            if let Some(summary) = summary {
                summaries.push(summary);
            }
            let entry = by_machine.entry(machine_id).or_default();
            if is_quarantined {
                entry.has_quarantined = true;
            }
            entry.reserved.add_assign_saturating(&view.reserved);
            entry.active.push(view);
        }
    }

    let mut ext_by_machine = if !rows.is_empty() {
        crate::reservations::active_by_machine(c)?
    } else {
        HashMap::new()
    };

    let statuses = rows
        .into_iter()
        .map(|row| {
            let held = by_machine.remove(&row.id).unwrap_or_default();
            let external = ext_by_machine.remove(&row.id).unwrap_or_default();
            assemble_status(c, row, held, external)
        })
        .collect();
    Ok((statuses, summaries))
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
    let inv_json = to_json(&inventory)?;
    let inv_digest = Digest::of_bytes(inv_json.as_bytes());
    let pol_json = to_json(&policy)?;
    let lc_json = to_json(&LocalControl::default())?;
    exec(
        c.conn,
        "INSERT INTO machines
             (id, name, token_hash, lifecycle, inventory, inventory_digest, policy,
              physical_host, policy_revision, boot_id, local_control, enrolled_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            machine_id.as_str(),
            name,
            new.token_hash,
            enum_text(&MachineLifecycle::Ready)?,
            inv_json,
            inv_digest.as_str(),
            pol_json,
            policy.physical_host.as_ref().map(MachineId::as_str),
            int(policy.revision)?,
            new.boot_id.as_str(),
            lc_json,
            ms(c.now)
        ],
    )?;
    exec(
        c.conn,
        "INSERT INTO machine_runtime
             (machine_id, heartbeat_seq, last_seen_at, telemetry, effective_budget,
              admitting, worker_flags, local_control)
         VALUES (?1, 0, NULL, NULL, NULL, 0, '[]', ?2)",
        params![machine_id.as_str(), lc_json],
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
    exec(
        c.conn,
        "UPDATE machine_runtime SET admitting = 0 WHERE machine_id = ?1",
        params![machine.as_str()],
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

fn update_inventory_in_tx(
    c: &Ctx<'_>,
    machine: &MachineId,
    inventory: &Inventory,
) -> Result<(u64, bool)> {
    let row = load(c, machine)?;
    let mut incoming = inventory.clone();
    incoming.revision = row.inventory.revision;
    if incoming == row.inventory {
        return Ok((row.inventory.revision, false));
    }
    incoming.revision = row.inventory.revision + 1;
    let inv_json = to_json(&incoming)?;
    let inv_digest = Digest::of_bytes(inv_json.as_bytes());
    exec(
        c.conn,
        "UPDATE machines SET inventory = ?1, inventory_digest = ?2 WHERE id = ?3",
        params![inv_json, inv_digest.as_str(), machine.as_str()],
    )?;
    emit(
        c,
        EntityKind::Machine,
        machine.as_str(),
        None,
        "machine.inventory_changed",
        json!({ "revision": incoming.revision }),
    )?;
    Ok((incoming.revision, true))
}

fn machine_connected_in_tx(
    c: &Ctx<'_>,
    machine: &MachineId,
    connection_generation: u64,
) -> Result<()> {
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
        "UPDATE machines SET connected = 1, connection_generation = ?1, reconciled_epoch = NULL
         WHERE id = ?2",
        params![int(connection_generation)?, machine.as_str()],
    )?;
    exec(
        c.conn,
        "UPDATE machine_runtime SET heartbeat_seq = 0, last_seen_at = ?1 WHERE machine_id = ?2",
        params![ms(c.now), machine.as_str()],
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
}

impl Ledger {
    /// Enroll a machine: a new [`MachineId`], the starting policy for its
    /// profile and lifecycle `Ready`. The machine is offered nothing until
    /// it connects and reconciles.
    pub fn enroll_machine(&self, new: &NewMachine<'_>) -> Result<EnrolledMachine> {
        let enrolled = self.write(|c| enroll(c, new))?;
        self.bump_auth_generation();
        Ok(enrolled)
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
        let enrolled = self.write(|c| {
            let profile = consume_pairing_code(c, code_hash)?;
            let new = NewMachine {
                name,
                token_hash,
                boot_id,
                inventory,
                profile,
            };
            enroll(c, &new)
        })?;
        self.bump_auth_generation();
        Ok(enrolled)
    }

    /// Store a machine's inventory. The stored revision increases by one
    /// when the content differs from what is stored and stays the same
    /// otherwise; the revision in `inventory` is ignored. Returns the
    /// stored revision.
    pub fn update_inventory(&self, machine: &MachineId, inventory: &Inventory) -> Result<u64> {
        let (revision, changed) = self.write(|c| update_inventory_in_tx(c, machine, inventory))?;
        if changed {
            self.finished_jobs_version.fetch_add(1, Ordering::Release);
        }
        Ok(revision)
    }

    /// Atomically connect a worker, update its inventory, reconcile reported
    /// attempts, clear `Stale`/`Unreachable`, and return its current policy
    /// in a single durable transaction (1 fsync instead of 5).
    pub fn worker_handshake(
        &self,
        machine: &MachineId,
        connection_generation: u64,
        boot_id: &BootId,
        inventory: &Inventory,
        reports: &[AttemptReport],
    ) -> Result<WorkerHandshakeResult> {
        let (result, inv_changed) = self.write(|c| {
            machine_connected_in_tx(c, machine, connection_generation)?;
            let (inventory_revision, inv_changed) = update_inventory_in_tx(c, machine, inventory)?;
            let verdicts = crate::reconcile::reconcile(c, machine, boot_id, reports)?;
            let stale_cleared = set_condition(c, machine, AvailabilityFlag::Stale, false)?;
            let unreachable_cleared =
                set_condition(c, machine, AvailabilityFlag::Unreachable, false)?;
            let policy = load(c, machine)?.policy;
            Ok((
                WorkerHandshakeResult {
                    inventory_revision,
                    verdicts,
                    policy,
                    stale_cleared,
                    unreachable_cleared,
                },
                inv_changed,
            ))
        })?;
        if inv_changed {
            self.finished_jobs_version.fetch_add(1, Ordering::Release);
        }
        Ok(result)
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
        self.update_machine_policy_with_options(
            actor,
            machine,
            policy,
            PolicyEditOptions {
                change_physical_host: true,
                change_dedicated_to: true,
                change_prefer_workloads: true,
            },
        )
    }

    /// Preserve membership atomically on ordinary policy edits.
    pub fn update_machine_policy(
        &self,
        actor: &PrincipalId,
        machine: &MachineId,
        policy: &MachinePolicy,
        change_physical_host: bool,
    ) -> Result<MachinePolicy> {
        self.update_machine_policy_with_options(
            actor,
            machine,
            policy,
            PolicyEditOptions {
                change_physical_host,
                change_dedicated_to: false,
                change_prefer_workloads: false,
            },
        )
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
        self.update_machine_policy_with_options(
            actor,
            machine,
            policy,
            PolicyEditOptions {
                change_physical_host,
                change_dedicated_to,
                change_prefer_workloads: false,
            },
        )
    }

    /// Replace a machine's policy in one transaction with explicit opt-in
    /// flags for protected fields so legacy edits preserve them and newer
    /// clients can update several fields atomically.
    pub fn update_machine_policy_with_options(
        &self,
        actor: &PrincipalId,
        machine: &MachineId,
        policy: &MachinePolicy,
        options: PolicyEditOptions,
    ) -> Result<MachinePolicy> {
        self.write(|c| {
            let actor = require_role(c, actor, Role::Admin)?;
            let row = load(c, machine)?;
            let mut next = policy.clone();
            if !options.change_physical_host {
                next.physical_host.clone_from(&row.policy.physical_host);
            }
            if !options.change_dedicated_to {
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
            if !options.change_prefer_workloads {
                next.prefer_workloads
                    .clone_from(&row.policy.prefer_workloads);
            } else {
                let mut normalized = Vec::with_capacity(next.prefer_workloads.len());
                for rule in next.prefer_workloads {
                    let rule = rule.canonical();
                    rule.validate_preference().map_err(LedgerError::Invalid)?;
                    if !normalized.contains(&rule) {
                        normalized.push(rule);
                    }
                }
                next.prefer_workloads = normalized;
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
                "UPDATE machines SET policy = ?1, physical_host = ?2, policy_revision = ?3
                 WHERE id = ?4",
                params![
                    to_json(&next)?,
                    next.physical_host.as_ref().map(MachineId::as_str),
                    int(next.revision)?,
                    machine.as_str()
                ],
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
        self.write(|c| machine_connected_in_tx(c, machine, connection_generation))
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
                "UPDATE machines SET connected = 0, reconciled_epoch = NULL
                 WHERE id = ?1",
                params![machine.as_str()],
            )?;
            exec(
                c.conn,
                "UPDATE machine_runtime SET admitting = 0 WHERE machine_id = ?1",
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
            // Read only slim runtime/policy metadata (skips 5-25 KB inventory & policy JSON).
            let hb_row = opt_row(
                c.conn,
                "SELECT m.lifecycle, m.connection_generation, m.boot_id, r.heartbeat_seq,
                        m.reconciled_epoch, m.policy_revision,
                        r.worker_flags, r.local_control
                 FROM machines m JOIN machine_runtime r ON r.machine_id = m.id
                 WHERE m.id = ?1",
                params![machine.as_str()],
                |r| {
                    Ok((
                        enumeration::<MachineLifecycle, _>(r, 0)?,
                        uint(r, 1)?,
                        opt_id::<BootId, _>(r, 2)?,
                        uint(r, 3)?,
                        opt_uint(r, 4)?,
                        uint(r, 5)?,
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

            // Write ONLY the slim `machine_runtime` row so heartbeats never rewrite
            // 5-25 KB `inventory`/`policy` blobs in `machines` into the WAL.
            exec(
                c.conn,
                "UPDATE machine_runtime SET heartbeat_seq = ?1,
                        last_seen_at = ?2, telemetry = ?3, effective_budget = ?4, admitting = ?5,
                        worker_flags = ?6, local_control = ?7
                 WHERE machine_id = ?8",
                params![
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
            if new_connection {
                exec(
                    c.conn,
                    "UPDATE machines SET connection_generation = ?1 WHERE id = ?2",
                    params![int(heartbeat.connection_generation)?, machine.as_str()],
                )?;
            }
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
                               AND ?8 >= cpu_time_ms
                             THEN CAST((?8 - cpu_time_ms) * 1000.0
                                   / (?9 - usage_sent_at) AS INTEGER) END,
                           usage_sample_at = CASE WHEN ?9 = usage_sent_at THEN usage_sample_at ELSE ?7 END,
                           usage_sent_at = ?9,
                           cpu_time_ms = ?8,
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
        self.read(|c| {
            let (statuses, _) =
                statuses_and_held_cached(c, false, &self.machine_static_cache, false)?;
            Ok(statuses)
        })
    }

    /// Lightweight projection of all live machines for periodic liveness sweeps,
    /// avoiding inventory/policy/telemetry JSON deserialization and N+1 attempt queries.
    pub fn machine_liveness(&self) -> Result<Vec<MachineLiveness>> {
        self.read_single(|c| {
            all_rows(
                c.conn,
                "SELECT m.id, m.lifecycle, m.connected, r.last_seen_at,
                        r.worker_flags, m.controller_flags,
                        EXISTS(SELECT 1 FROM attempts a WHERE a.machine_id = m.id AND a.held = 1)
                 FROM machines m JOIN machine_runtime r ON r.machine_id = m.id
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
        self.read(|c| {
            let (machines, held_attempts) =
                statuses_and_held_cached(c, true, &self.machine_static_cache, true)?;
            let projects = projects::list(c)?;
            let live_environments = environments::live_counts_by_project(c)?;
            let queued = match queue_limit {
                Some(limit) => jobs::queued_snapshots_in_tx(
                    c,
                    limit,
                    &self.spec_cache,
                    &self.snapshot_meta_cache,
                )?,
                None => Vec::new(),
            };
            Ok(SchedulerSnapshot {
                machines,
                held_attempts,
                projects,
                live_environments,
                queued,
            })
        })
    }
}

pub(crate) fn views_cached(c: &Ctx<'_>, static_cache: &StaticCache) -> Result<Vec<MachineView>> {
    let (statuses, _) = statuses_and_held_cached(c, false, static_cache, false)?;
    Ok(statuses.into_iter().map(|status| status.view).collect())
}
