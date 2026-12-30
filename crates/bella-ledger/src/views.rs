//! Read models for the scheduler, the API and the dashboard.

use crate::db::{Ctx, all_rows, count, id, json, text, uint32};
use crate::{JobWarningSummary, Ledger, Result, environments, jobs, machines};
use bella_core::UnixMillis;
use bella_core::api::{FleetOverview, ProjectPolicy, ProjectShare, QueueEntry, QueueView};
use bella_core::ids::ProjectId;
use bella_core::resources::ResourceVector;
use rusqlite::params;
use std::collections::HashMap;

fn shares(c: &Ctx<'_>) -> Result<Vec<ProjectShare>> {
    // Aggregate queued & running counts strictly from non-finished jobs using `jobs_active_seq`.
    let active_counts = all_rows(
        c.conn,
        "SELECT project_id,
                SUM(CASE WHEN phase IN ('capturing', 'queued') THEN 1 ELSE 0 END),
                SUM(CASE WHEN phase NOT IN ('capturing', 'queued', 'finished') THEN 1 ELSE 0 END)
         FROM jobs
         WHERE phase != 'finished'
         GROUP BY project_id",
        params![],
        |row| {
            Ok((
                id::<ProjectId, _>(row, 0)?,
                uint32(row, 1)?,
                uint32(row, 2)?,
            ))
        },
    )?;
    if active_counts.is_empty() {
        return Ok(Vec::new());
    }
    let counts_map: HashMap<ProjectId, (u32, u32)> = active_counts
        .into_iter()
        .map(|(pid, q, r)| (pid, (q, r)))
        .collect();

    // Drive held reservations from the tiny `attempts_one_held_per_job` partial index.
    let mut reserved_map: HashMap<ProjectId, ResourceVector> = HashMap::new();
    let held_rows = all_rows(
        c.conn,
        "SELECT j.project_id, a.reserved
         FROM attempts a CROSS JOIN jobs j ON j.id = a.job_id
         WHERE a.held = 1",
        params![],
        |row| {
            Ok((
                id::<ProjectId, _>(row, 0)?,
                json::<ResourceVector, _>(row, 1)?,
            ))
        },
    )?;
    for (pid, res) in held_rows {
        reserved_map
            .entry(pid)
            .or_insert(ResourceVector::ZERO)
            .add_assign_saturating(&res);
    }

    let projects = all_rows(
        c.conn,
        "SELECT id, name, policy FROM projects ORDER BY name",
        params![],
        |row| {
            let policy: ProjectPolicy = json(row, 2)?;
            Ok((id::<ProjectId, _>(row, 0)?, text(row, 1)?, policy.weight))
        },
    )?;

    let mut shares = Vec::with_capacity(counts_map.len());
    for (project_id, name, weight) in projects {
        let Some(&(queued, running)) = counts_map.get(&project_id) else {
            continue;
        };
        if queued == 0 && running == 0 {
            continue;
        }
        let reserved = reserved_map
            .remove(&project_id)
            .unwrap_or(ResourceVector::ZERO);
        shares.push(ProjectShare {
            project_id,
            name,
            weight,
            queued,
            running,
            reserved,
        });
    }
    Ok(shares)
}

fn queue(c: &Ctx<'_>, summaries: Option<&mut Vec<JobWarningSummary>>) -> Result<QueueView> {
    let waiting = jobs::queued_views(c, summaries)?;
    let mut entries = Vec::with_capacity(waiting.len());
    for (index, (queued_at, job)) in waiting.into_iter().enumerate() {
        entries.push(QueueEntry {
            position: u32::try_from(index + 1).unwrap_or(u32::MAX),
            waiting_ms: waiting_ms(c.now, queued_at),
            job,
        });
    }
    Ok(QueueView {
        entries,
        shares: shares(c)?,
        optimization_hints: Vec::new(),
    })
}

fn waiting_ms(now: UnixMillis, since: UnixMillis) -> u64 {
    now.0.saturating_sub(since.0)
}

impl Ledger {
    /// Queued jobs in submission order, with how long each has waited
    /// since it last entered the queue, and the share of every project
    /// that has queued or running work: its weight, job counts and the sum
    /// of its held reservations.
    pub fn queue_view(&self) -> Result<QueueView> {
        self.read(|c| queue(c, None))
    }

    /// Read queue entries and their warning inputs from the same snapshot.
    pub fn queue_view_with_warning_summaries(&self) -> Result<(QueueView, Vec<JobWarningSummary>)> {
        self.read(|c| {
            let mut summaries = Vec::new();
            let view = queue(c, Some(&mut summaries))?;
            Ok((view, summaries))
        })
    }

    /// Sum of the reservations a project's attempts currently hold.
    pub fn project_reserved(&self, project: &ProjectId) -> Result<ResourceVector> {
        self.read_single(|c| {
            let held = all_rows(
                c.conn,
                "SELECT a.reserved FROM attempts a CROSS JOIN jobs j ON j.id = a.job_id
                 WHERE a.held = 1 AND j.project_id = ?1",
                params![project.as_str()],
                |row| json::<ResourceVector, _>(row, 0),
            )?;
            let mut sum = ResourceVector::ZERO;
            for r in &held {
                sum.add_assign_saturating(r);
            }
            Ok(sum)
        })
    }

    /// Machines with their reservations and the fleet-wide counts: queued
    /// jobs, attempts that hold a start permit and are not yet released,
    /// and environments that have not ended. `controller_version` and
    /// `reconciling` are the caller's to report.
    pub fn fleet_overview(
        &self,
        controller_version: &str,
        reconciling: bool,
    ) -> Result<FleetOverview> {
        self.read(|c| {
            let running = count(
                c.conn,
                "SELECT COUNT(*) FROM attempts
                 WHERE held = 1 AND start_committed_at IS NOT NULL",
                params![],
            )?;
            Ok(FleetOverview {
                fleet_id: c.fleet_id.clone(),
                controller_version: controller_version.to_string(),
                controller_epoch: c.epoch,
                server_time: c.now,
                reconciling,
                machines: machines::views_cached(c, &self.machine_static_cache)?,
                queued: jobs::queued_count(c)?,
                running: u32::try_from(running).unwrap_or(u32::MAX),
                environments: u32::try_from(environments::live_count(c)?).unwrap_or(u32::MAX),
                warnings: Vec::new(),
                optimization_hints: Vec::new(),
            })
        })
    }
}
