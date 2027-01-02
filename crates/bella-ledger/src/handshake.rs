//! The reserve → offer → start handshake.
//!
//! Each function is one transaction. No transaction is ever held open
//! while waiting for a worker: the controller commits the reservation,
//! sends the offer, and commits the start permit in a later transaction.

use crate::attempts::{self, Release, fence};
use crate::db::{Ctx, all_rows, enum_text, exec, id, ms, opt_row, to_json};
use crate::events::emit;
use crate::jobs::{self, JobRow};
use crate::{
    AttemptRecord, AttemptTarget, AuthorityDue, Ledger, LedgerError, OfferRecord,
    OfferReplyOutcome, OfferRequest, Result, RevokeOutcome, StartPermit, machines, projects,
};
use bella_core::UnixMillis;
use bella_core::api::EntityKind;
use bella_core::defaults::AUTHORITY_WINDOW;
use bella_core::ids::{AttemptId, JobId, MachineId};
use bella_core::job::{JobPhase, QueueReason, QueueReasonCode};
use bella_core::protocol::{AttemptRef, ExecutionAuthority, OfferDecision};
use bella_core::resources::{ResourceVector, Shortfall};
use rusqlite::params;
use serde_json::json;
use std::collections::BTreeSet;

/// The first dimension in which `held + request` exceeds `capacity`.
///
/// Every dimension is checked, including ones the request does not use: a
/// machine that is over its capacity in some dimension takes no new work.
fn shortfall(
    held: &ResourceVector,
    request: &ResourceVector,
    capacity: &ResourceVector,
) -> Option<Shortfall> {
    let over = |dimension: &str, held: u64, requested: u64, capacity: u64| {
        let fits = held
            .checked_add(requested)
            .is_some_and(|total| total <= capacity);
        (!fits).then(|| Shortfall {
            dimension: dimension.to_string(),
            requested,
            available: capacity.saturating_sub(held),
        })
    };
    let fixed = [
        ("cpu", held.cpu_milli, request.cpu_milli, capacity.cpu_milli),
        (
            "memory",
            held.memory_bytes,
            request.memory_bytes,
            capacity.memory_bytes,
        ),
        (
            "disk",
            held.disk_bytes,
            request.disk_bytes,
            capacity.disk_bytes,
        ),
    ];
    for (name, held, requested, capacity) in fixed {
        if let Some(found) = over(name, held, requested, capacity) {
            return Some(found);
        }
    }
    if held.tokens.is_empty() && request.tokens.is_empty() {
        return None;
    }
    let names: BTreeSet<&String> = held.tokens.keys().chain(request.tokens.keys()).collect();
    for name in names {
        let h = held.token(name);
        let r = request.token(name);
        let c = capacity.token(name);
        if h.checked_add(r).is_none_or(|total| total > c) {
            return Some(Shortfall {
                dimension: format!("token:{name}"),
                requested: r,
                available: c.saturating_sub(h),
            });
        }
    }
    None
}

/// Sum the original durable holds, including disconnected and quarantined
/// siblings. There is no second counter to release or reconstruct.
///
/// Cross-OS VM guests (such as WSL2 Linux workers running on a Windows physical
/// host) already carve their RAM and virtual disk out of the host OS before the
/// host measures its available memory. They share physical CPU cores, tokens
/// and concurrency limits with the physical host, and combined memory
/// reservations across the host and all guests stay within the physical host's
/// static memory ceiling, without double-subtracting guest VM memory from the
/// host's remaining live budget.
fn check_physical_budget(
    c: &Ctx<'_>,
    machine: &machines::MachineRow,
    reservation: &ResourceVector,
    local: &[AttemptRecord],
    job: &JobRow,
) -> Result<()> {
    let host_id = machine.policy.physical_host.as_ref().unwrap_or(&machine.id);
    let guests = machines::guests(c, host_id)?;
    if guests.is_empty() && host_id == &machine.id {
        return Ok(());
    }
    let host = machines::load(c, host_id)?;
    let machine_os = machine.inventory.os.platform.os;
    let host_os = host.inventory.os.platform.os;
    let cross_os_guest = machine.policy.physical_host.is_some() && machine_os != host_os;
    let host_pressure_only = cross_os_guest
        && !host.admitting
        && host
            .worker_flags
            .contains(&bella_core::machine::AvailabilityFlag::PressureLimited)
        && !host
            .worker_flags
            .iter()
            .chain(&host.controller_flags)
            .any(|f| {
                !matches!(
                    f,
                    bella_core::machine::AvailabilityFlag::Quarantined
                        | bella_core::machine::AvailabilityFlag::PressureLimited
                )
            });
    let host_has_blocking_flag = host
        .worker_flags
        .iter()
        .chain(&host.controller_flags)
        .any(|f| {
            if cross_os_guest {
                !matches!(
                    f,
                    bella_core::machine::AvailabilityFlag::Quarantined
                        | bella_core::machine::AvailabilityFlag::PressureLimited
                )
            } else {
                *f != bella_core::machine::AvailabilityFlag::Quarantined
            }
        });
    if !host.is_live()
        || !host.connected
        || host
            .last_seen_at
            .is_none_or(|t| c.now.since(t) > bella_core::defaults::TELEMETRY_STALE_AFTER)
        || (!host.admitting && !host_pressure_only)
        || host.reconciled_epoch != Some(c.epoch)
        || !host.policy.accept_builds
        || host.local_control.paused
        || host.local_control.draining
        || host
            .policy
            .allowed_projects
            .as_ref()
            .is_some_and(|p| !p.contains(&job.project_id))
        || host_has_blocking_flag
    {
        return Err(LedgerError::PolicyDenied(
            "physical host is not admitting work".into(),
        ));
    }
    let Some(budget) = host.effective_budget else {
        return Err(LedgerError::InvalidState(
            "physical host has no fresh budget".into(),
        ));
    };
    let host_external = crate::reservations::active_for_machine(c, host_id)?;
    if host_external.exclusive {
        return Err(LedgerError::PolicyDenied(
            "physical host is reserved exclusively for external workloads".into(),
        ));
    }
    let base_static_ceiling = host.policy.managed_ceiling(&host.inventory.hardware);
    let static_ceiling = ResourceVector {
        cpu_milli: base_static_ceiling
            .cpu_milli
            .saturating_sub(host_external.reserved.cpu_milli),
        memory_bytes: base_static_ceiling
            .memory_bytes
            .saturating_sub(host_external.reserved.memory_bytes),
        disk_bytes: base_static_ceiling
            .disk_bytes
            .saturating_sub(host_external.reserved.disk_bytes),
        tokens: base_static_ceiling.tokens,
    };
    let mut effective_ceiling = static_ceiling.min(&budget);
    if host_external.reserved.disk_bytes > 0 && base_static_ceiling.disk_bytes == u64::MAX {
        effective_ceiling.disk_bytes = effective_ceiling
            .disk_bytes
            .saturating_sub(host_external.reserved.disk_bytes);
    }

    let local_reserved = machines::reserved(local);
    let mut shared_cpu_tokens = ResourceVector {
        cpu_milli: local_reserved.cpu_milli,
        memory_bytes: if cross_os_guest {
            0
        } else {
            local_reserved.memory_bytes
        },
        disk_bytes: if cross_os_guest {
            0
        } else {
            local_reserved.disk_bytes
        },
        tokens: local_reserved.tokens,
    };
    let mut all_memory_reserved = local_reserved.memory_bytes;
    let mut n = local.len();
    for id in guests
        .iter()
        .chain(std::iter::once(host_id))
        .filter(|id| *id != &machine.id)
    {
        let held = attempts::held_on_machine(c, id)?;
        let sibling_reserved = machines::reserved(&held);
        let sibling_os = if id == host_id {
            host_os
        } else {
            machines::load(c, id)
                .map(|m| m.inventory.os.platform.os)
                .unwrap_or(host_os)
        };
        shared_cpu_tokens.cpu_milli = shared_cpu_tokens
            .cpu_milli
            .saturating_add(sibling_reserved.cpu_milli);
        for (name, count) in &sibling_reserved.tokens {
            *shared_cpu_tokens.tokens.entry(name.clone()).or_insert(0) += *count;
        }
        if !cross_os_guest && sibling_os == machine_os {
            shared_cpu_tokens.memory_bytes = shared_cpu_tokens
                .memory_bytes
                .saturating_add(sibling_reserved.memory_bytes);
            shared_cpu_tokens.disk_bytes = shared_cpu_tokens
                .disk_bytes
                .saturating_add(sibling_reserved.disk_bytes);
        }
        all_memory_reserved = all_memory_reserved.saturating_add(sibling_reserved.memory_bytes);
        n += held.len();
    }
    let req_for_shared = ResourceVector {
        cpu_milli: reservation.cpu_milli,
        memory_bytes: if cross_os_guest {
            0
        } else {
            reservation.memory_bytes
        },
        disk_bytes: if cross_os_guest {
            0
        } else {
            reservation.disk_bytes
        },
        tokens: reservation.tokens.clone(),
    };
    if n == 0 && !cross_os_guest && host.allow_idle_entry {
        effective_ceiling.memory_bytes = effective_ceiling
            .memory_bytes
            .max(static_ceiling.memory_bytes);
    }
    if let Some(shortfall) = shortfall(&shared_cpu_tokens, &req_for_shared, &effective_ceiling) {
        return Err(LedgerError::Capacity { shortfall });
    }
    let all_mem_held = ResourceVector::new(0, all_memory_reserved, 0);
    let all_mem_req = ResourceVector::new(0, reservation.memory_bytes, 0);
    let all_mem_cap = ResourceVector::new(0, static_ceiling.memory_bytes, 0);
    if let Some(shortfall) = shortfall(&all_mem_held, &all_mem_req, &all_mem_cap) {
        return Err(LedgerError::Capacity { shortfall });
    }
    if let Some(limit) = host.policy.max_concurrent_attempts
        && n >= limit as usize
    {
        return Err(LedgerError::ConcurrencyLimit {
            limit,
            held: u32::try_from(n).unwrap_or(u32::MAX),
        });
    }
    Ok(())
}

fn create_offer(
    c: &Ctx<'_>,
    job_id: &JobId,
    machine_id: &MachineId,
    reservation: &ResourceVector,
    capacity: &ResourceVector,
    max_concurrent: Option<u32>,
    expires_at: UnixMillis,
) -> Result<OfferRecord> {
    let job = jobs::load_row(c, job_id)?;
    if job.phase != JobPhase::Queued {
        return Err(LedgerError::InvalidState(format!(
            "job {job_id} is {}, not queued",
            enum_text(&job.phase)?
        )));
    }
    if crate::distribution::pending(c, job_id)? {
        return Err(LedgerError::InvalidState("waiting for build inputs".into()));
    }
    if job.cancel_requested {
        return Err(LedgerError::InvalidState(format!(
            "job {job_id} is being cancelled"
        )));
    }
    if let Some(unresolved) = attempts::held_for_job(c, job_id)? {
        return Err(LedgerError::UnresolvedAttempt {
            attempt: unresolved.id,
        });
    }
    if expires_at <= c.now {
        return Err(LedgerError::Invalid(
            "the offer would already be expired".into(),
        ));
    }

    let machine = machines::load(c, machine_id)?;
    if !machine.is_live() {
        return Err(LedgerError::PolicyDenied(format!(
            "machine {machine_id} is {}",
            enum_text(&machine.lifecycle)?
        )));
    }
    if machine.reconciled_epoch != Some(c.epoch) {
        return Err(LedgerError::NotReconciled(machine_id.clone()));
    }
    if !machine.policy.accept_builds {
        return Err(LedgerError::PolicyDenied(format!(
            "machine {machine_id} does not accept builds"
        )));
    }
    if let Some(allowed) = &machine.policy.allowed_projects
        && !allowed.contains(&job.project_id)
    {
        return Err(LedgerError::PolicyDenied(format!(
            "machine {machine_id} does not accept this project"
        )));
    }

    // Capacity and concurrency are checked against what is held right now,
    // inside the transaction that adds the new reservation.
    let external = crate::reservations::active_for_machine(c, machine_id)?;
    if external.exclusive {
        return Err(LedgerError::PolicyDenied(format!(
            "machine {machine_id} is reserved exclusively for external workloads"
        )));
    }
    let held = attempts::held_on_machine(c, machine_id)?;
    let base_ceiling = machine.policy.managed_ceiling(&machine.inventory.hardware);
    let ceiling = ResourceVector {
        cpu_milli: base_ceiling
            .cpu_milli
            .saturating_sub(external.reserved.cpu_milli),
        memory_bytes: base_ceiling
            .memory_bytes
            .saturating_sub(external.reserved.memory_bytes),
        disk_bytes: base_ceiling
            .disk_bytes
            .saturating_sub(external.reserved.disk_bytes),
        tokens: base_ceiling.tokens,
    };
    let mut capacity = capacity.min(&ceiling);
    if external.reserved.disk_bytes > 0 && base_ceiling.disk_bytes == u64::MAX {
        if let Some(budget) = &machine.effective_budget {
            capacity.disk_bytes = capacity.disk_bytes.min(
                budget
                    .disk_bytes
                    .saturating_sub(external.reserved.disk_bytes),
            );
        } else {
            capacity.disk_bytes = capacity
                .disk_bytes
                .saturating_sub(external.reserved.disk_bytes);
        }
    }
    if let Some(shortfall) = shortfall(&machines::reserved(&held), reservation, &capacity) {
        return Err(LedgerError::Capacity { shortfall });
    }
    let limit = match (max_concurrent, machine.policy.max_concurrent_attempts) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let held_count = u32::try_from(held.len()).unwrap_or(u32::MAX);
    if let Some(limit) = limit
        && held_count >= limit
    {
        return Err(LedgerError::ConcurrencyLimit {
            limit,
            held: held_count,
        });
    }

    check_physical_budget(c, &machine, reservation, &held, &job)?;
    let spec = jobs::load_spec(c, job_id)?;
    if !machine.policy.accepts_workload(&spec) {
        return Err(LedgerError::PolicyDenied(format!(
            "machine {machine_id} is dedicated to {}",
            machine.policy.dedication_summary()
        )));
    }
    let snapshot = projects::snapshot(c, &job.snapshot_id)?;
    let attempt = AttemptRef {
        attempt_id: AttemptId::generate(),
        generation: job.generation + 1,
    };
    exec(
        c.conn,
        "INSERT INTO attempts
             (id, job_id, generation, machine_id, phase, cleanup, reserved, held,
              policy_revision, offer_epoch, offered_at, offer_expires_at, cache_inventory_digest)
         VALUES (?1, ?2, ?3, ?4, 'offered', 'not_started', ?5, 1, ?6, ?7, ?8, ?9,
                 (SELECT inventory_digest FROM machines WHERE id=?4))",
        params![
            attempt.attempt_id.as_str(),
            job_id.as_str(),
            attempt.generation,
            machine_id.as_str(),
            to_json(reservation)?,
            crate::db::int(machine.policy.revision)?,
            crate::db::int(c.epoch)?,
            ms(c.now),
            ms(expires_at)
        ],
    )?;
    for (position, step) in spec.steps.iter().enumerate() {
        exec(
            c.conn,
            "INSERT INTO attempt_steps (attempt_id, position, name, kind, state)
             VALUES (?1, ?2, ?3, ?4, 'pending')",
            params![
                attempt.attempt_id.as_str(),
                i64::try_from(position).unwrap_or(i64::MAX),
                step.name,
                enum_text(&step.kind)?
            ],
        )?;
    }
    exec(
        c.conn,
        "UPDATE jobs SET generation = ?1 WHERE id = ?2",
        params![attempt.generation, job_id.as_str()],
    )?;
    emit(
        c,
        EntityKind::Attempt,
        attempt.attempt_id.as_str(),
        Some(job_id),
        "attempt.offered",
        json!({
            "generation": attempt.generation,
            "machine_id": machine_id,
            "reserved": reservation,
            "expires_at": expires_at,
        }),
    )?;
    let offered = JobRow {
        generation: attempt.generation,
        ..job
    };
    jobs::set_phase(c, &offered, JobPhase::Offered)?;

    Ok(OfferRecord {
        attempt,
        job_id: job_id.clone(),
        machine_id: machine_id.clone(),
        project_id: offered.project_id,
        snapshot_id: offered.snapshot_id,
        manifest_digest: snapshot.manifest_digest,
        spec,
        reservation: reservation.clone(),
        policy_revision: machine.policy.revision,
        expires_at,
        epoch: c.epoch,
    })
}

/// Load an attempt for a handshake message and check its generation.
fn current(c: &Ctx<'_>, reference: &AttemptRef) -> Result<(AttemptRecord, JobRow)> {
    let attempt = attempts::load(c, &reference.attempt_id)?;
    let job = jobs::load_row(c, &attempt.job_id)?;
    fence(&attempt, &job, reference)?;
    Ok((attempt, job))
}

/// Withdraw an offer. Refused once a start permit exists; a no-op when the
/// reservation is already released.
fn withdraw(
    c: &Ctx<'_>,
    attempt: &AttemptRecord,
    reason: &'static str,
    message: String,
) -> Result<bool> {
    if !attempt.held {
        return Ok(false);
    }
    if attempt.start_committed() {
        return Err(LedgerError::InvalidState(format!(
            "attempt {} has a start permit and may be running; it can only be released by proof",
            attempt.id
        )));
    }
    if !attempt.may_be_withdrawn() {
        return Err(LedgerError::InvalidState(format!(
            "attempt {} is quarantined; it can only be released by proof",
            attempt.id
        )));
    }
    let released = attempts::release(
        c,
        &attempt.id,
        Release {
            reason,
            proof: None,
            lost_detail: "",
            queue_reason: Some(QueueReason::new(QueueReasonCode::OfferRejected, message)),
            proves_isolation: false,
        },
    )?;
    Ok(released.is_some())
}

fn record_offer_reply(
    c: &Ctx<'_>,
    reference: &AttemptRef,
    decision: &OfferDecision,
) -> Result<OfferReplyOutcome> {
    let (attempt, _job) = current(c, reference)?;
    match decision {
        OfferDecision::Accepted => {
            if !attempt.held {
                return Err(LedgerError::InvalidState(format!(
                    "the offer for attempt {} is no longer held",
                    attempt.id
                )));
            }
            if attempt.accepted_at.is_none() {
                exec(
                    c.conn,
                    "UPDATE attempts SET accepted_at = ?1 WHERE id = ?2",
                    params![ms(c.now), attempt.id.as_str()],
                )?;
                emit(
                    c,
                    EntityKind::Attempt,
                    attempt.id.as_str(),
                    Some(&attempt.job_id),
                    "attempt.accepted",
                    json!({ "generation": attempt.generation, "machine_id": attempt.machine_id }),
                )?;
            }
            Ok(OfferReplyOutcome::Accepted)
        }
        OfferDecision::Rejected { code, message } => {
            let reason = format!(
                "the machine rejected the offer ({}): {message}",
                enum_text(code)?
            );
            if withdraw(c, &attempt, "rejected", reason)? {
                Ok(OfferReplyOutcome::Requeued)
            } else {
                Ok(OfferReplyOutcome::AlreadyReleased)
            }
        }
    }
}

/// How long past its time limit a job may run at most, in seconds.
const LATE_JOBS_END: u64 = 24 * 60 * 60;

fn authority_for(c: &Ctx<'_>, attempt: &AttemptRecord) -> Result<ExecutionAuthority> {
    let spec = jobs::load_spec(c, &attempt.job_id)?;
    let machine = machines::load(c, &attempt.machine_id)?;
    let lifetime = spec.timeout_secs.saturating_add(
        spec.environment
            .map(|lease| lease.max_lifetime_secs)
            .unwrap_or(0),
    );
    // The worker itself decides when a job past its time limit hangs. This
    // only ends what is still there a day later.
    let hard_deadline = c.now.plus_secs(lifetime.saturating_add(LATE_JOBS_END));
    Ok(ExecutionAuthority {
        valid_until: c.now.plus(AUTHORITY_WINDOW).min(hard_deadline),
        hard_deadline,
        disconnected_continuation_secs: spec
            .disconnected_continuation_secs
            .min(machine.policy.max_disconnected_secs),
    })
}

fn check_epoch(c: &Ctx<'_>, epoch: u64) -> Result<()> {
    if epoch != c.epoch {
        return Err(LedgerError::StaleEpoch {
            got: epoch,
            current: c.epoch,
        });
    }
    Ok(())
}

fn commit_start(c: &Ctx<'_>, reference: &AttemptRef, epoch: u64) -> Result<StartPermit> {
    check_epoch(c, epoch)?;
    let (attempt, job) = current(c, reference)?;
    if !attempt.held {
        return Err(LedgerError::InvalidState(format!(
            "the reservation of attempt {} was released ({})",
            attempt.id,
            attempt.release_reason.as_deref().unwrap_or("unknown")
        )));
    }
    if let (Some(start_committed_at), Some(start_epoch), Some(authority)) = (
        attempt.start_committed_at,
        attempt.start_epoch,
        attempt.authority,
    ) {
        // Committing twice must not create a second permit.
        return Ok(StartPermit {
            attempt: reference.clone(),
            job_id: attempt.job_id,
            machine_id: attempt.machine_id,
            epoch: start_epoch,
            start_committed_at,
            authority,
            already_committed: true,
        });
    }
    if attempt.accepted_at.is_none() {
        return Err(LedgerError::InvalidState(format!(
            "the offer for attempt {} has not been accepted",
            attempt.id
        )));
    }
    if c.now >= attempt.offer_expires_at {
        return Err(LedgerError::InvalidState(format!(
            "the offer for attempt {} has expired",
            attempt.id
        )));
    }
    if job.cancel_requested {
        return Err(LedgerError::InvalidState(format!(
            "job {} is being cancelled",
            job.id
        )));
    }
    if job.phase != JobPhase::Offered || attempt.phase != JobPhase::Offered {
        return Err(LedgerError::InvalidState(format!(
            "job {} is {}, not offered",
            job.id,
            enum_text(&job.phase)?
        )));
    }
    // A start is only worth committing if it can be delivered.
    let machine = machines::load(c, &attempt.machine_id)?;
    if !machine.is_live() {
        return Err(LedgerError::InvalidState(format!(
            "machine {} is no longer enrolled",
            machine.id
        )));
    }
    if machine.reconciled_epoch != Some(c.epoch) {
        return Err(LedgerError::NotReconciled(machine.id));
    }
    let authority = authority_for(c, &attempt)?;
    exec(
        c.conn,
        "UPDATE attempts SET start_committed_at = ?1, start_epoch = ?2, authority = ?3,
                authority_valid_until = ?4, attempt_contact_at = NULL
         WHERE id = ?5 AND held = 1 AND start_committed_at IS NULL",
        params![
            ms(c.now),
            crate::db::int(epoch)?,
            to_json(&authority)?,
            ms(authority.valid_until),
            attempt.id.as_str()
        ],
    )?;
    emit(
        c,
        EntityKind::Attempt,
        attempt.id.as_str(),
        Some(&attempt.job_id),
        "attempt.start_committed",
        json!({
            "generation": attempt.generation,
            "machine_id": attempt.machine_id,
            "epoch": epoch,
            "authority": authority,
        }),
    )?;
    Ok(StartPermit {
        attempt: reference.clone(),
        job_id: attempt.job_id,
        machine_id: attempt.machine_id,
        epoch,
        start_committed_at: c.now,
        authority,
        already_committed: false,
    })
}

fn renew_authority(c: &Ctx<'_>, reference: &AttemptRef, epoch: u64) -> Result<ExecutionAuthority> {
    check_epoch(c, epoch)?;
    let (attempt, job) = current(c, reference)?;
    let Some(authority) = attempt.authority.filter(|_| attempt.held) else {
        return Err(LedgerError::InvalidState(format!(
            "attempt {} holds no start permit to renew",
            attempt.id
        )));
    };
    if job.cancel_requested {
        return Err(LedgerError::InvalidState(format!(
            "job {} is being cancelled; its authority is not renewed",
            job.id
        )));
    }
    extend_authority(c, &attempt.id, authority)
}

fn extend_authority(
    c: &Ctx<'_>,
    attempt: &AttemptId,
    mut authority: ExecutionAuthority,
) -> Result<ExecutionAuthority> {
    authority.valid_until = c.now.plus(AUTHORITY_WINDOW).min(authority.hard_deadline);
    exec(
        c.conn,
        "UPDATE attempts SET authority = ?1, authority_valid_until = ?2 WHERE id = ?3",
        params![
            to_json(&authority)?,
            ms(authority.valid_until),
            attempt.as_str()
        ],
    )?;
    Ok(authority)
}

fn due_authorities(c: &Ctx<'_>, before: UnixMillis) -> Result<Vec<AuthorityDue>> {
    all_rows(
        c.conn,
        "SELECT a.id, a.generation, a.job_id, a.machine_id, a.authority FROM attempts a
         JOIN machines m ON m.id = a.machine_id
         JOIN jobs j ON j.id = a.job_id
         WHERE a.held = 1 AND a.start_committed_at IS NOT NULL
           AND a.authority IS NOT NULL AND a.authority_valid_until <= ?1
           AND a.phase IN ('offered', 'preparing', 'executing', 'collecting')
           AND m.connected = 1 AND j.cancel_requested = 0 AND a.generation = j.generation
         ORDER BY a.authority_valid_until, a.id",
        params![ms(before)],
        |row| {
            Ok(AuthorityDue {
                target: AttemptTarget {
                    attempt: AttemptRef {
                        attempt_id: id(row, 0)?,
                        generation: crate::db::uint32(row, 1)?,
                    },
                    job_id: id(row, 2)?,
                    machine_id: id(row, 3)?,
                },
                authority: crate::db::json(row, 4)?,
            })
        },
    )
}

impl Ledger {
    /// Reserve resources on a machine for a queued job and create the
    /// attempt that will carry the offer.
    ///
    /// In one transaction this requires that:
    ///
    /// * the job is `Queued` and not being cancelled;
    /// * no earlier attempt of the job still holds its reservation;
    /// * the machine is enrolled, accepts builds and this project, and has
    ///   reconciled since it connected in the current epoch;
    /// * the machine's held reservations plus `reservation` fit, in every
    ///   dimension, within `capacity` capped by the machine policy's static
    ///   managed ceiling. A reservation counts in full from the moment it is
    ///   created, whatever its attempt has used so far;
    /// * the machine holds fewer attempts than `max_concurrent` and than
    ///   its policy's own limit.
    ///
    /// It then creates the attempt with `generation = previous + 1` and a
    /// held reservation, and moves the job to `Offered`. On any error
    /// nothing changes.
    pub fn create_offer(
        &self,
        job: &JobId,
        machine: &MachineId,
        reservation: &ResourceVector,
        capacity: &ResourceVector,
        max_concurrent: Option<u32>,
        expires_at: UnixMillis,
    ) -> Result<OfferRecord> {
        self.write(|c| {
            create_offer(
                c,
                job,
                machine,
                reservation,
                capacity,
                max_concurrent,
                expires_at,
            )
        })
    }

    /// Commit multiple planned offers in one durable `synchronous=FULL`
    /// transaction, isolating each offer behind a SQLite `SAVEPOINT` so a
    /// capacity race on one offer rolls back only that offer.
    pub fn create_offers_batch(
        &self,
        requests: &[OfferRequest],
    ) -> Result<Vec<Result<OfferRecord>>> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        self.write(|c| {
            let mut results = Vec::with_capacity(requests.len());
            for req in requests {
                c.conn.execute_batch("SAVEPOINT offer_item")?;
                match create_offer(
                    c,
                    &req.job_id,
                    &req.machine_id,
                    &req.reservation,
                    &req.capacity,
                    req.max_concurrent,
                    req.expires_at,
                ) {
                    Ok(record) => {
                        c.conn.execute_batch("RELEASE SAVEPOINT offer_item")?;
                        results.push(Ok(record));
                    }
                    Err(err) => {
                        c.conn.execute_batch(
                            "ROLLBACK TO SAVEPOINT offer_item; RELEASE SAVEPOINT offer_item",
                        )?;
                        results.push(Err(err));
                    }
                }
            }
            Ok(results)
        })
    }

    /// Record the worker's answer to an offer.
    ///
    /// An acceptance is remembered; nothing runs yet. A rejection releases
    /// the reservation and returns the job to the queue, but only while no
    /// start permit exists: after [`Ledger::commit_start`] it is
    /// `InvalidState` and changes nothing.
    pub fn record_offer_reply(
        &self,
        attempt: &AttemptRef,
        decision: &OfferDecision,
    ) -> Result<OfferReplyOutcome> {
        self.write(|c| record_offer_reply(c, attempt, decision))
    }

    /// Withdraw an offer and return its job to the queue. Refused with
    /// `InvalidState`, changing nothing, once a start permit exists.
    pub fn revoke_offer(&self, attempt: &AttemptRef, reason: &str) -> Result<RevokeOutcome> {
        self.write(|c| {
            let (attempt, _job) = current(c, attempt)?;
            let message = format!("the offer was revoked: {reason}");
            if withdraw(c, &attempt, "revoked", message)? {
                Ok(RevokeOutcome::Revoked)
            } else {
                Ok(RevokeOutcome::AlreadyReleased)
            }
        })
    }

    /// Fast read-only check: are any offers due to expire at or before `now`?
    pub fn has_expiring_offers(&self, now: UnixMillis) -> Result<bool> {
        self.read_single(|c| {
            let found = opt_row(
                c.conn,
                "SELECT 1 FROM attempts
                 WHERE held = 1 AND start_committed_at IS NULL AND phase = 'offered'
                   AND offer_expires_at <= ?1
                 LIMIT 1",
                params![ms(now)],
                |_| Ok(()),
            )?;
            Ok(found.is_some())
        })
    }

    /// Withdraw every offer that expired at or before `now` without a
    /// start permit, returning their jobs to the queue. Offers with a
    /// start permit, and quarantined ones, are never touched. Returns the withdrawn attempts so
    /// their workers can be told.
    pub fn expire_offers(&self, now: UnixMillis) -> Result<Vec<AttemptTarget>> {
        self.write(|c| {
            let expired = all_rows(
                c.conn,
                "SELECT id FROM attempts
                 WHERE held = 1 AND start_committed_at IS NULL AND phase = 'offered'
                   AND offer_expires_at <= ?1
                 ORDER BY offered_at, id",
                params![ms(now)],
                |row| id::<AttemptId, _>(row, 0),
            )?;
            let mut withdrawn = Vec::with_capacity(expired.len());
            for attempt in expired {
                let attempt = attempts::load(c, &attempt)?;
                let message = "the offer expired before the machine could start it".to_string();
                if withdraw(c, &attempt, "expired", message)? {
                    withdrawn.push(attempt.target());
                }
            }
            Ok(withdrawn)
        })
    }

    /// Persist the start permit for an accepted offer.
    ///
    /// Requires `epoch` to be the current controller epoch, the attempt to
    /// be the job's current generation, its reservation still held, the
    /// offer accepted and unexpired, the job not being cancelled, and the
    /// machine still enrolled, connected and reconciled.
    /// From this commit on the attempt is treated as possibly running:
    /// it can no longer be rejected, revoked or expired, and no other
    /// attempt can be created for the job until it is released.
    ///
    /// Calling it again for an attempt that already has a permit returns
    /// that permit with `already_committed` set and changes nothing.
    pub fn commit_start(&self, attempt: &AttemptRef, epoch: u64) -> Result<StartPermit> {
        self.write(|c| commit_start(c, attempt, epoch))
    }

    /// Record that the worker acknowledged the start command. Together
    /// with the first attempt event, this is the evidence
    /// [`Ledger::reconcile`] uses to decide whether a start was delivered.
    /// Returns `false` when it was already recorded or the attempt holds
    /// no start permit.
    pub fn record_start_delivered(&self, attempt: &AttemptRef) -> Result<bool> {
        self.write(|c| {
            let (attempt, _job) = current(c, attempt)?;
            if !attempt.held || !attempt.start_committed() || attempt.start_delivered_at.is_some() {
                return Ok(false);
            }
            exec(
                c.conn,
                "UPDATE attempts SET start_delivered_at = ?1 WHERE id = ?2",
                params![ms(c.now), attempt.id.as_str()],
            )?;
            emit(
                c,
                EntityKind::Attempt,
                attempt.id.as_str(),
                Some(&attempt.job_id),
                "attempt.start_delivered",
                json!({ "generation": attempt.generation, "machine_id": attempt.machine_id }),
            )?;
            Ok(true)
        })
    }

    /// Extend a running attempt's execution authority by one window, never
    /// past its hard deadline. Requires the current epoch and generation,
    /// a held start permit and no pending cancellation.
    pub fn renew_authority(&self, attempt: &AttemptRef, epoch: u64) -> Result<ExecutionAuthority> {
        self.write(|c| renew_authority(c, attempt, epoch))
    }

    /// Started, unreleased attempts on connected machines whose authority
    /// lapses at or before `before` and whose job is not being cancelled.
    pub fn attempts_needing_renewal(&self, before: UnixMillis) -> Result<Vec<AuthorityDue>> {
        self.read(|c| due_authorities(c, before))
    }

    /// Fast read-only check: are any running attempts due for authority renewal?
    pub fn has_due_authorities(&self, before: UnixMillis) -> Result<bool> {
        self.read_single(|c| {
            let found = opt_row(
                c.conn,
                "SELECT 1 FROM attempts
                 WHERE held = 1 AND start_committed_at IS NOT NULL
                   AND authority_valid_until <= ?1
                 LIMIT 1",
                params![ms(before)],
                |_| Ok(()),
            )?;
            Ok(found.is_some())
        })
    }

    /// Renew deliverable permits in a single durable commit. The time, job
    /// generation and cancellation decision all come from that transaction.
    /// The caller sends the returned permits only after the commit succeeds.
    pub fn renew_due_authorities(
        &self,
        before: UnixMillis,
        epoch: u64,
        deliverable: impl Fn(&MachineId) -> bool,
    ) -> Result<Vec<AuthorityDue>> {
        self.write(|c| {
            check_epoch(c, epoch)?;
            let mut due = due_authorities(c, before)?;
            due.retain(|item| deliverable(&item.target.machine_id));
            for item in &mut due {
                item.authority =
                    extend_authority(c, &item.target.attempt.attempt_id, item.authority)?;
            }
            Ok(due)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortfall_reports_what_is_left() {
        let held = ResourceVector::new(6000, 10, 0).with_token("gpu", 1);
        let capacity = ResourceVector::new(8000, 16, 100).with_token("gpu", 1);
        assert_eq!(
            shortfall(&held, &ResourceVector::new(2000, 6, 100), &capacity),
            None
        );
        let cpu = shortfall(&held, &ResourceVector::new(2001, 1, 0), &capacity).unwrap();
        assert_eq!((cpu.dimension.as_str(), cpu.available), ("cpu", 2000));
        let gpu = shortfall(
            &held,
            &ResourceVector::new(1, 1, 0).with_token("gpu", 1),
            &capacity,
        )
        .unwrap();
        assert_eq!(
            (gpu.dimension.as_str(), gpu.requested, gpu.available),
            ("token:gpu", 1, 0)
        );
        let unknown = shortfall(
            &ResourceVector::ZERO,
            &ResourceVector::ZERO.with_token("sim", 1),
            &capacity,
        )
        .unwrap();
        assert_eq!(unknown.dimension, "token:sim");
    }

    #[test]
    fn shortfall_does_not_overflow() {
        let held = ResourceVector::new(u64::MAX, 0, 0);
        let capacity = ResourceVector::new(u64::MAX, 0, 0);
        assert!(shortfall(&held, &ResourceVector::new(1, 0, 0), &capacity).is_some());
        assert!(shortfall(&held, &ResourceVector::ZERO, &capacity).is_none());
    }
}
