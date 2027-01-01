//! Diagnostics from one consistent read of current jobs and held attempts.

use crate::db::{all_rows, flag, id, json, opt_json, opt_text, text};
use crate::health::{COLUMNS as HEALTH_COLUMNS, Health, effective_no_output_timeout_secs};
use crate::jobs::{ACTIVE_WORK, WARNING_COLUMNS, decode_spec_blob, warning_summary};
use crate::observation::Observation;
use crate::work::group_runs;
use crate::{JobWarningSummary, Ledger, Result};
use bella_core::api::{FindingKind, FleetReports, JobFinding};
use bella_core::job::{JobPhase, MachineBlocker};
use bella_core::protocol::UsageSummary;
use bella_core::resources::ResourceVector;
use bella_core::{AttemptId, UnixMillis};
use rusqlite::params;
use std::collections::HashMap;

const MAX_UNCACHED_FINDINGS: usize = 20;

struct Active {
    job: JobWarningSummary,
    dependencies: Vec<MachineBlocker>,
    attempt: Option<Attempt>,
    uncached: bool,
    daemon: bool,
    no_output_timeout_secs: Option<u64>,
}

struct Attempt {
    id: AttemptId,
    machine: String,
    health: Option<Health>,
    reservation: ResourceVector,
    usage: Option<UsageSummary>,
}

impl Active {
    fn read(row: &rusqlite::Row<'_>, now: UnixMillis) -> Result<Self> {
        let job = warning_summary(row)?;
        let phase = job.phase;
        let attempt = match phase {
            JobPhase::Queued => None,
            _ => Some(Attempt {
                id: id(row, "attempt_id")?,
                machine: text(row, "machine")?,
                reservation: json(row, "reserved")?,
                usage: opt_json(row, "usage")?,
                health: (phase != JobPhase::Offered || flag(row, "committed")?)
                    .then(|| Health::read(row, phase, now))
                    .transpose()?,
            }),
        };
        let no_output_timeout_secs = if attempt.is_some() {
            let raw = row.get_ref("job_spec_raw")?.as_str().ok();
            let blob = row.get_ref("job_spec_blob")?.as_blob().ok();
            if raw.is_some() || blob.is_some() {
                let spec = decode_spec_blob(raw, blob)?;
                let running_step = opt_text(row, "running_step")?;
                effective_no_output_timeout_secs(&spec, running_step.as_deref())
            } else {
                None
            }
        } else {
            None
        };
        Ok(Self {
            job,
            dependencies: if phase == JobPhase::Queued {
                json(row, "dependency_warnings")?
            } else {
                Vec::new()
            },
            attempt,
            uncached: !flag(row, "has_caches")? && !flag(row, "result_cacheable")?,
            daemon: flag(row, "delegates_to_daemon")?,
            no_output_timeout_secs,
        })
    }

    fn finding(&self, kind: FindingKind, message: String, machine: &str) -> JobFinding {
        JobFinding {
            job_id: self.job.id.clone(),
            project: self.job.project_name.clone(),
            recipe: self.job.recipe.clone(),
            attempt_id: self.attempt.as_ref().map(|a| a.id.clone()),
            machine: machine.to_owned(),
            kind,
            message,
        }
    }
}

fn backlog(active: &[Active], findings: &mut Vec<JobFinding>) {
    let held: HashMap<_, _> = active
        .iter()
        .filter_map(|row| {
            row.attempt
                .as_ref()
                .map(|attempt| (&row.job.id, (row, &attempt.machine)))
        })
        .collect();
    for group in group_runs(active.iter().map(|row| &row.job)) {
        let latest = group.newest;
        let backlog = group.queued_backlog();
        if let Some(oldest) = backlog.first() {
            let ids = backlog
                .iter()
                .take(5)
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            findings.push(JobFinding {
                job_id: oldest.id.clone(),
                project: oldest.project_name.clone(),
                recipe: oldest.recipe.clone(),
                machine: "queue".into(),
                attempt_id: None,
                kind: FindingKind::ProjectQueueBacklog,
                message: format!(
                    "Review earlier queued jobs ({ids}) for `{}` in `{}`. The latest submission is {}. Use cancel_job only for obsolete work.",
                    oldest.recipe, oldest.project_name, latest.id
                ),
            });
        }
        for older in group.older_snapshots() {
            let Some((row, machine)) = held.get(&older.id) else {
                continue;
            };
            let message = format!(
                "This run of `{}` in `{}` uses an older snapshot. The same owner submitted {} \
                 on a newer snapshot. Check whether anyone needs this run before using cancel_job.",
                older.recipe, older.project_name, latest.id
            );
            findings.push(row.finding(FindingKind::ProjectQueueBacklog, message, machine));
        }
    }
}

impl Ledger {
    pub fn reports(&self) -> Result<FleetReports> {
        self.read(|c| {
            let sql = format!(
                "SELECT {WARNING_COLUMNS}, j.dependency_warnings, j.delegates_to_daemon,
                    j.has_caches, j.result_cache_key IS NOT NULL AS result_cacheable,
                    j.spec AS job_spec_raw, js.spec AS job_spec_blob,
                    (SELECT name FROM attempt_steps
                     WHERE attempt_id = a.id AND state = 'running'
                     ORDER BY position DESC LIMIT 1) AS running_step,
                    a.id AS attempt_id, m.name AS machine, a.start_committed_at IS NOT NULL AS committed,
                    a.reserved, a.usage, {HEALTH_COLUMNS}
                 FROM jobs j JOIN projects p ON p.id=j.project_id
                 LEFT JOIN job_specs js ON js.digest=j.spec_digest
                 LEFT JOIN attempts a ON a.job_id=j.id AND a.generation=j.generation AND a.held=1
                 LEFT JOIN machines m ON m.id=a.machine_id
                 WHERE {ACTIVE_WORK} OR j.phase IN ('collecting','cleaning','quarantined')
                 ORDER BY j.seq"
            );
            let active = all_rows(c.conn, &sql, params![], |row| Active::read(row, c.now))?;
            let mut findings = Vec::new();
            let mut uncached = Vec::new();
            for row in &active {
                findings.extend(row.dependencies.iter().map(|warning| row.finding(
                    FindingKind::MissingDependency,
                    warning.message.clone(),
                    &warning.machine,
                )));
                let Some(attempt) = &row.attempt else { continue };
                let Some(health) = &attempt.health else { continue };
                let build = !row.job.is_environment && !row.job.cancel_requested;
                let usage = attempt.usage.as_ref();
                health.findings(
                    c.now,
                    build,
                    row.no_output_timeout_secs,
                    &attempt.reservation,
                    usage,
                    |kind, message| {
                        findings.push(row.finding(kind, message, &attempt.machine));
                    },
                );
                if build && row.uncached && uncached.len() < MAX_UNCACHED_FINDINGS
                    && let Some(start) = health.executing_since()
                    && Observation::live(start, c.now, row.daemon, usage).long_uncached_build()
                {
                    uncached.push(row.finding(
                        FindingKind::UncachedBuild,
                        "Running 15 minutes or more without a Builderella result cache or declared \
                         workspace cache. Build tools may reuse their own caches.".into(),
                        &attempt.machine,
                    ));
                }
            }
            findings.extend(uncached);
            backlog(&active, &mut findings);
            Ok(FleetReports { findings })
        })
    }
}
