//! Job diagnostics from accepted observations, evaluated against the ledger clock.
use crate::db::{all_rows, flag, id, json, opt_json, opt_text, opt_uint, text};
use crate::{Ledger, Result};
use bella_core::api::{FindingKind, FleetReports, JobFinding};
use bella_core::job::{AD_HOC_RECIPE, MachineBlocker};
use bella_core::protocol::UsageSummary;
use bella_core::resources::ResourceVector;
use rusqlite::params;

const FIRST_OUTPUT_MS: u64 = 120_000;
const QUIET_MS: u64 = 600_000;
const SAMPLE_FRESH_MS: u64 = 30_000;

fn quiet(
    now: u64,
    start: u64,
    output: Option<u64>,
    step: Option<u64>,
) -> Option<(FindingKind, String)> {
    match output {
        None if now.saturating_sub(start) >= FIRST_OUTPUT_MS => Some((
            FindingKind::NoFirstOutput,
            format!(
                "No child output received for {}s of observation after confirmed command start.",
                now.saturating_sub(start) / 1000
            ),
        )),
        Some(last) => {
            let age = now.saturating_sub(last.max(step.unwrap_or(start)).max(start));
            (age >= QUIET_MS).then(|| {
                (
                    FindingKind::QuietAttempt,
                    format!(
                        "No new child output or step transition observed for {}s.",
                        age / 1000
                    ),
                )
            })
        }
        None => None,
    }
}

fn near_reservation(used: u64, reserved: u64) -> bool {
    reserved > 0 && u128::from(used) * 10 >= u128::from(reserved) * 9
}

const HELD_ATTEMPTS: &str =
    "SELECT j.id AS job_id, p.name AS project, j.recipe, m.name AS machine, m.connected,
            a.id AS attempt_id, a.phase, a.uncertain, a.log_truncated,
            a.phase='executing' AND a.outcome IS NULL AND j.environment_id IS NULL AS check_silence,
            a.start_committed_at, a.started_at,
            a.observation_started_at, a.last_child_output_at, a.last_step_progress_at,
            a.observation_resumed_at, a.attempt_contact_at, a.usage_sample_at, a.measured_cpu_milli, a.reserved, a.usage
     FROM attempts a JOIN jobs j ON j.id=a.job_id JOIN projects p ON p.id=j.project_id
       JOIN machines m ON m.id=a.machine_id
     WHERE a.held=1 AND a.phase != 'offered' ORDER BY j.seq, a.generation";

fn within_grace(now: u64, since: Option<u64>, window_ms: u64) -> bool {
    since.is_some_and(|t| t <= now && now - t < window_ms)
}

fn attempt_findings(row: &rusqlite::Row<'_>, now: u64) -> Result<Vec<JobFinding>> {
    let job_id: bella_core::JobId = id(row, "job_id")?;
    let attempt_id: bella_core::AttemptId = id(row, "attempt_id")?;
    let project = text(row, "project")?;
    let recipe = text(row, "recipe")?;
    let machine = text(row, "machine")?;
    let phase = text(row, "phase")?;
    let mut entries = Vec::new();
    let mut add = |kind, message| {
        entries.push(JobFinding {
            job_id: job_id.clone(),
            attempt_id: Some(attempt_id.clone()),
            project: project.clone(),
            recipe: recipe.clone(),
            machine: machine.clone(),
            kind,
            message,
        })
    };
    if phase == "quarantined" {
        add(
            FindingKind::CleanupUnverified,
            "The worker could not prove cleanup. The reservation is still held.".into(),
        );
    }
    let contact = opt_uint(row, "attempt_contact_at")?;
    let start_committed = opt_uint(row, "start_committed_at")?;
    let awaiting_first_contact =
        contact.is_none() && within_grace(now, start_committed, SAMPLE_FRESH_MS);
    if flag(row, "uncertain")?
        || !flag(row, "connected")?
        || (!awaiting_first_contact
            && !contact.is_some_and(|t| t <= now && now - t <= SAMPLE_FRESH_MS))
    {
        add(
            FindingKind::TelemetryUnavailable,
            "Worker contact for this attempt is unconfirmed.".into(),
        );
        return Ok(entries);
    }
    if awaiting_first_contact {
        return Ok(entries);
    }
    if flag(row, "check_silence")?
        && let Some(start) = opt_uint(row, "observation_started_at")?
    {
        if flag(row, "log_truncated")? {
            add(
                FindingKind::TelemetryUnavailable,
                "The log was truncated. Child output can no longer establish progress.".into(),
            );
        } else {
            let since = start.max(opt_uint(row, "observation_resumed_at")?.unwrap_or(start));
            if let Some((kind, message)) = quiet(
                now,
                since,
                opt_uint(row, "last_child_output_at")?,
                opt_uint(row, "last_step_progress_at")?,
            ) {
                add(kind, message);
            }
        }
    }
    // Workers only collect scope CPU/memory samples once the child process has started.
    // While materializing inputs (`preparing`) or during the initial grace window after
    // command start before the first sample arrives, a missing timestamp is expected.
    if phase == "preparing" {
        return Ok(entries);
    }
    let sample = opt_uint(row, "usage_sample_at")?;
    let execution_start = opt_uint(row, "observation_started_at")?
        .or(opt_uint(row, "started_at")?)
        .or(start_committed);
    if sample.is_none() && within_grace(now, execution_start, SAMPLE_FRESH_MS) {
        return Ok(entries);
    }
    if !sample.is_some_and(|t| t <= now && now - t <= SAMPLE_FRESH_MS) {
        add(
            FindingKind::TelemetryUnavailable,
            "No recent timestamped CPU or memory measurement for this attempt.".into(),
        );
        return Ok(entries);
    }
    let reservation: ResourceVector = json(row, "reserved")?;
    if let Some(cpu) = opt_uint(row, "measured_cpu_milli")?
        && near_reservation(cpu, reservation.cpu_milli)
    {
        add(
            FindingKind::HighCpu,
            format!(
                "Measured {cpu} milli-CPUs against {} reserved.",
                reservation.cpu_milli
            ),
        );
    }
    if let Some(usage) = opt_json::<UsageSummary, _>(row, "usage")?
        && near_reservation(usage.memory_current_bytes, reservation.memory_bytes)
    {
        add(
            FindingKind::HighMemory,
            format!(
                "Current memory {} bytes against {} reserved.",
                usage.memory_current_bytes, reservation.memory_bytes
            ),
        );
    }
    Ok(entries)
}

impl Ledger {
    /// A consistent read across current jobs, attempts, and worker observations.
    pub fn reports(&self) -> Result<FleetReports> {
        self.read(|c| {
            let mut findings = Vec::new();
            let warnings = all_rows(
                c.conn,
                "SELECT j.id, p.name AS project, j.recipe, j.dependency_warnings FROM jobs j
                 JOIN projects p ON p.id=j.project_id WHERE j.phase = 'queued'
                 AND j.dependency_warnings != '[]' ORDER BY j.seq",
                params![],
                |row| {
                    Ok((
                        id::<bella_core::JobId, _>(row, "id")?,
                        text(row, "project")?,
                        text(row, "recipe")?,
                        json::<Vec<MachineBlocker>, _>(row, "dependency_warnings")?,
                    ))
                },
            )?;
            for (job_id, project, recipe, warnings) in warnings {
                for warning in warnings {
                    findings.push(JobFinding {
                        job_id: job_id.clone(),
                        project: project.clone(),
                        recipe: recipe.clone(),
                        machine: warning.machine,
                        attempt_id: None,
                        kind: FindingKind::MissingDependency,
                        message: warning.message,
                    });
                }
            }
            let attempts = all_rows(c.conn, HELD_ATTEMPTS, params![], |row| {
                attempt_findings(row, c.now.0)
            })?;
            findings.extend(attempts.into_iter().flatten());

            // Surface long-running builds without declared Builderella caches.
            // Tools may manage separate caches that the ledger cannot observe.
            // Skip jobs that delegate their build/layer caching to an external daemon (e.g. Docker).
            const UNCACHED_REPORT_MS: i64 = 15 * 60 * 1000;
            let uncached_running = all_rows(
                c.conn,
                "SELECT j.id, p.name AS project, j.recipe, m.name AS machine, a.id AS attempt_id,
                        j.spec, js.spec
                 FROM attempts a
                 JOIN jobs j ON j.id = a.job_id
                 JOIN projects p ON p.id = j.project_id
                 JOIN machines m ON m.id = a.machine_id
                 LEFT JOIN job_specs js ON js.digest = j.spec_digest
                 WHERE a.held = 1 AND a.phase = 'executing' AND a.outcome IS NULL
                   AND j.environment_id IS NULL AND j.cancel_requested = 0
                   AND a.started_at IS NOT NULL AND (?1 - a.started_at) >= ?2
                   AND j.result_cache_key IS NULL
                   AND j.has_caches = 0
                 ORDER BY j.seq",
                params![c.now.0 as i64, UNCACHED_REPORT_MS],
                |row| {
                    let raw = row.get_ref(5)?.as_str().ok();
                    let blob = row.get_ref(6)?.as_blob().ok();
                    let spec = crate::jobs::decode_spec_blob(raw, blob)?;
                    if spec.compatibility.delegates_work_to_daemon() {
                        return Ok(None);
                    }
                    Ok(Some(JobFinding {
                        job_id: id(row, 0)?,
                        project: text(row, 1)?,
                        recipe: text(row, 2)?,
                        machine: text(row, 3)?,
                        attempt_id: Some(id(row, 4)?),
                        kind: FindingKind::UncachedBuild,
                        message: "Running 15 minutes or more without a Builderella result cache or declared workspace cache. Build tools may reuse their own caches.".into(),
                    }))
                },
            )?;
            findings.extend(uncached_running.into_iter().flatten().take(20));

            // Detect queued backlogs of >= 2 jobs AND older executing runs superseded
            // by a newer active job on a different snapshot for the same
            // (project, recipe, owner[, work_key]) so callers can review and prune
            // obsolete work. Ad-hoc jobs supersede only an earlier snapshot of the
            // same stored work. Independent threads working on separate branches in
            // the same project do not supersede each other, and parallel runs on the
            // same snapshot are ignored.
            const OWNER_EXPR: &str = "CASE \
                WHEN NULLIF(TRIM(json_extract(j.session, '$.thread_ref')), '') IS NOT NULL \
                    THEN 'thread:' || TRIM(json_extract(j.session, '$.thread_ref')) \
                WHEN NULLIF(TRIM(j.session_id), '') IS NOT NULL \
                    THEN 'session:' || TRIM(j.session_id) \
                ELSE 'principal:' || j.principal_id \
            END";
            let active_sql = format!(
                "SELECT p.name, j.recipe, {OWNER_EXPR} AS owner_key, j.id, j.phase, j.snapshot_id,
                        a.id AS attempt_id, m.name AS machine,
                        CASE WHEN j.recipe IN ('', ?1) THEN j.work_key END
                 FROM jobs j
                 JOIN projects p ON p.id = j.project_id
                 LEFT JOIN attempts a
                   ON a.job_id = j.id AND a.held = 1 AND a.phase IN ('offered', 'preparing', 'executing')
                 LEFT JOIN machines m ON m.id = a.machine_id
                 WHERE j.phase IN ('queued', 'offered', 'preparing', 'executing')
                   AND j.cancel_requested = 0
                   AND j.environment_id IS NULL
                   AND (j.recipe NOT IN ('', ?1) OR j.work_key IS NOT NULL)
                 ORDER BY j.created_at ASC, j.seq ASC"
            );
            type GroupKey = (String, String, String, Option<String>);
            struct ActiveEntry {
                job_id: bella_core::JobId,
                phase: String,
                snapshot_id: String,
                attempt_id: Option<bella_core::AttemptId>,
                machine: Option<String>,
            }
            let active_rows = all_rows(c.conn, &active_sql, params![AD_HOC_RECIPE], |row| {
                let attempt_id = row
                    .get::<_, Option<String>>(6)?
                    .map(|raw| {
                        raw.parse::<bella_core::AttemptId>().map_err(|e| {
                            rusqlite::Error::FromSqlConversionFailure(
                                6,
                                rusqlite::types::Type::Text,
                                Box::new(e),
                            )
                        })
                    })
                    .transpose()?;
                Ok((
                    (
                        text(row, 0)?,
                        text(row, 1)?,
                        text(row, 2)?,
                        opt_text(row, 8)?,
                    ),
                    ActiveEntry {
                        job_id: id(row, 3)?,
                        phase: text(row, 4)?,
                        snapshot_id: text(row, 5)?,
                        attempt_id,
                        machine: row.get::<_, Option<String>>(7)?,
                    },
                ))
            })?;
            let mut by_group: std::collections::BTreeMap<GroupKey, Vec<ActiveEntry>> =
                std::collections::BTreeMap::new();
            for (group, entry) in active_rows {
                by_group.entry(group).or_default().push(entry);
            }
            let mut groups: Vec<(GroupKey, Vec<ActiveEntry>)> = by_group
                .into_iter()
                .filter(|(_, rows)| rows.len() >= 2)
                .collect();
            groups.sort_by(|(k_a, rows_a), (k_b, rows_b)| {
                rows_b
                    .len()
                    .cmp(&rows_a.len())
                    .then_with(|| k_a.cmp(k_b))
            });
            for ((project, recipe, _owner_key, work_key), rows) in groups {
                let queued_rows: Vec<&ActiveEntry> =
                    rows.iter().filter(|entry| entry.phase == "queued").collect();
                if queued_rows.len() >= 2 {
                    let cnt = queued_rows.len();
                    let older_ids: Vec<bella_core::JobId> = if work_key.is_some() {
                        let Some(newest) = queued_rows.last() else {
                            continue;
                        };
                        queued_rows
                            .iter()
                            .filter(|entry| entry.snapshot_id != newest.snapshot_id)
                            .map(|entry| entry.job_id.clone())
                            .collect()
                    } else {
                        queued_rows[..queued_rows.len().saturating_sub(1)]
                            .iter()
                            .map(|entry| entry.job_id.clone())
                            .collect()
                    };
                    if let Some(oldest) = older_ids.first() {
                        let older: Vec<&str> = older_ids
                            .iter()
                            .take(5)
                            .map(bella_core::JobId::as_str)
                            .collect();
                        let message = format!(
                            "Project `{project}` has {cnt} queued `{recipe}` jobs. Review whether older jobs ({}) are superseded and cancel obsolete ones with cancel_job.",
                            older.join(", ")
                        );
                        findings.push(JobFinding {
                            job_id: oldest.clone(),
                            project: project.clone(),
                            recipe: recipe.clone(),
                            machine: "queue".into(),
                            attempt_id: None,
                            kind: FindingKind::ProjectQueueBacklog,
                            message,
                        });
                    }
                }

                // Flag older in-flight jobs (offered/preparing/executing) from the same
                // owner+recipe when a newer active job is already running or waiting on
                // a different snapshot.
                let Some(newest) = rows.last() else {
                    continue;
                };
                let newer_ids: Vec<&str> = rows
                    .iter()
                    .filter(|entry| entry.snapshot_id == newest.snapshot_id)
                    .map(|entry| entry.job_id.as_str())
                    .take(5)
                    .collect();
                for entry in &rows {
                    if entry.phase == "queued" || entry.snapshot_id == newest.snapshot_id {
                        continue;
                    }
                    let (Some(attempt_id), Some(machine)) =
                        (entry.attempt_id.clone(), entry.machine.clone())
                    else {
                        continue;
                    };
                    let message = format!(
                        "Active `{recipe}` job ({}) for `{project}` runs an older snapshot while newer active job(s) ({}) from the same thread/session are already running or queued. Review and cancel if superseded with cancel_job.",
                        entry.phase,
                        newer_ids.join(", ")
                    );
                    findings.push(JobFinding {
                        job_id: entry.job_id.clone(),
                        project: project.clone(),
                        recipe: recipe.clone(),
                        machine,
                        attempt_id: Some(attempt_id),
                        kind: FindingKind::ProjectQueueBacklog,
                        message,
                    });
                }
            }
            Ok(FleetReports { findings })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quiet_requires_child_start_and_observed_inactivity() {
        assert!(quiet(120_000, 1, None, None).is_none());
        assert!(matches!(
            quiet(120_001, 1, None, None),
            Some((FindingKind::NoFirstOutput, _))
        ));
        assert!(quiet(700_000, 1, Some(40), Some(650_000)).is_none());
        assert!(matches!(
            quiet(700_000, 1, Some(100_000), None),
            Some((FindingKind::QuietAttempt, _))
        ));
        assert!(!near_reservation(0, 0));
        assert!(near_reservation(90, 100));
    }
}
