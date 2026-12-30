use super::*;
use bella_core::api::{AttemptView, JobView};
use bella_core::api::{CacheStatus, Warning, WarningCode};
use bella_core::job::CleanupState;
use bella_core::job::{AD_HOC_RECIPE, Outcome};
use bella_core::protocol::UsageSummary;
use bella_core::resources::{ResourceEnvelope, ResourceVector};
use bella_core::{AttemptId, MachineId, PrincipalId, ProjectId};
use bella_core::{JobId, defaults::MIB};
use bella_ledger::{JobWarningSummary, UtilizationHistory};
use serde_json::json;

const NOW: u64 = 1_800_000_000_000;

mod cache;
mod queue;
mod sizing;

fn make_job(seed: &str, project: &str, recipe: &str, phase: &str, age_ms: u64) -> JobView {
    serde_json::from_value(json!({
        "id": JobId::derive(seed.as_bytes()),
        "project_id": ProjectId::derive(project.as_bytes()),
        "project_name": project,
        "principal_id": PrincipalId::derive(b"p"),
        "snapshot_id": "aa".repeat(32),
        "recipe": recipe,
        "priority": "normal",
        "cache_status": "uncached",
        "phase": phase,
        "cleanup": "not_started",
        "cancel_requested": false,
        "envelope": ResourceEnvelope::fixed(ResourceVector::new(8000, 8 * GIB, 0)),
        "created_at": NOW - age_ms,
        "updated_at": NOW - age_ms,
        "last_event": 1,
    }))
    .unwrap()
}

fn warning_summary(job: JobView, work_key: Option<&str>) -> JobWarningSummary {
    JobWarningSummary::from_view(&job, job.created_at, 0, work_key.map(str::to_owned))
}

fn make_attempt(phase: JobPhase, started_offset: u64, exited_offset: Option<u64>) -> AttemptView {
    AttemptView {
        id: AttemptId::derive(b"att-short"),
        generation: 1,
        machine_id: MachineId::derive(b"m"),
        machine_name: "server1".into(),
        phase,
        outcome: exited_offset.map(|_| Outcome::Succeeded),
        cleanup: if exited_offset.is_some() {
            CleanupState::Released
        } else {
            CleanupState::NotStarted
        },
        uncertain: false,
        start_committed: true,
        reserved: ResourceVector::new(2000, 2 * GIB, 0),
        usage: Some(UsageSummary::default()),
        offered_at: UnixMillis(NOW - started_offset - 500),
        started_at: Some(UnixMillis(NOW - started_offset)),
        observation_started_at: Some(UnixMillis(NOW - started_offset)),
        exited_at: exited_offset.map(|o| UnixMillis(NOW - o)),
        released_at: exited_offset.map(|o| UnixMillis(NOW - o)),
        release_reason: None,
        rejection_detail: None,
        quarantine_reason: None,
        steps: vec![],
    }
}

pub(crate) fn summaries(jobs: &[JobView]) -> Vec<JobWarningSummary> {
    jobs.iter()
        .map(|j| warning_summary(j.clone(), None))
        .collect()
}
