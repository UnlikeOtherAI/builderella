//! Cross-worker inputs and shared producers. Only a released, canonical
//! attempt can supply an artifact. A pending consumer never holds capacity.
use crate::db::{Ctx, all_rows, count, exec, id, opt_row, text, to_json};
use crate::events::emit;
use crate::{Ledger, LedgerError, Result, jobs, projects};
use bella_core::api::{ArtifactInput, BuildClaim, EntityKind, SessionCancellation};
use bella_core::job::{JobPhase, Outcome, QueueReason, QueueReasonCode};
use bella_core::{Digest, JobId, PrincipalId, ProjectId, SnapshotId};
use rusqlite::params;
use serde_json::json;

pub(crate) fn pending(c: &Ctx<'_>, job: &JobId) -> Result<bool> {
    Ok(count(
        c.conn,
        "SELECT count(*) FROM build_inputs WHERE consumer=?1 AND resolved=0",
        params![job.as_str()],
    )? > 0)
}

pub(crate) fn attach(c: &Ctx<'_>, job: &JobId, build: &BuildClaim) -> Result<()> {
    if build.share {
        exec(
            c.conn,
            "INSERT INTO build_subscribers(job_id,build_key) VALUES(?1,?2)",
            params![job.as_str(), build.key],
        )?;
    }
    if build.imports.len() > 256 {
        return Err(LedgerError::Invalid(
            "a job can import at most 256 artifacts".into(),
        ));
    }
    for input in &build.imports {
        bella_core::snapshot::validate_rel_path(&input.path).map_err(LedgerError::Invalid)?;
        if input.path.contains(['\\', ':']) || input.path.chars().any(char::is_control) {
            return Err(LedgerError::Invalid(
                "expected a relative artifact path".into(),
            ));
        }
        let n = exec(
            c.conn,
            "INSERT OR IGNORE INTO build_inputs(consumer,producer,path,base_snapshot)
             SELECT j.id,p.id,?3,j.snapshot_id FROM jobs j JOIN jobs p
               ON p.project_id=j.project_id AND p.principal_id=j.principal_id AND p.seq<j.seq
             WHERE j.id=?1 AND p.id=?2",
            params![job.as_str(), input.job_id.as_str(), input.path],
        )?;
        if n != 1 {
            return Err(LedgerError::Invalid(
                "duplicate destination or producer outside this project and principal".into(),
            ));
        }
    }
    if !build.imports.is_empty() {
        jobs::set_queue_reason(
            c,
            job,
            &QueueReason::new(
                QueueReasonCode::WaitingForCapacity,
                format!(
                    "Waiting for released build artifacts from {}",
                    build
                        .imports
                        .iter()
                        .map(|i| i.job_id.as_str())
                        .collect::<std::collections::BTreeSet<_>>()
                        .into_iter()
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ),
        )?;
    }
    Ok(())
}

/// Subscription and request-key binding run in the same transaction.
pub(crate) fn join(
    c: &Ctx<'_>,
    project: &ProjectId,
    principal: &PrincipalId,
    digest: &Digest,
    key: &str,
) -> Result<Option<JobId>> {
    const CANDIDATE: &str = "SELECT j.id FROM jobs j
          WHERE j.project_id=?1 AND j.principal_id=?2 AND j.result_cache_key=?3
            AND j.phase != 'finished' AND j.phase IN ('queued','offered','preparing','executing')
            AND j.cancel_requested=0 AND j.outcome IS NULL
            AND EXISTS(SELECT 1 FROM build_subscribers s WHERE s.job_id=j.id AND s.detached=0)
            AND NOT EXISTS(SELECT 1 FROM attempts a WHERE a.job_id=j.id AND a.held=1 AND a.uncertain=1)
          ORDER BY j.seq LIMIT 1";
    let candidate = opt_row(
        c.conn,
        CANDIDATE,
        params![project.as_str(), principal.as_str(), digest.as_str()],
        |row| id::<JobId, _>(row, 0),
    )?;
    if let Some(job) = &candidate {
        exec(
            c.conn,
            "INSERT INTO build_subscribers(job_id,build_key) VALUES(?1,?2)",
            params![job.as_str(), key],
        )?;
        emit(
            c,
            EntityKind::Job,
            job.as_str(),
            Some(job),
            "job.subscribed",
            json!({}),
        )?;
    }
    Ok(candidate)
}

pub(crate) fn detach(
    c: &Ctx<'_>,
    job: &JobId,
    guard: Option<&SessionCancellation>,
) -> Result<bool> {
    let key = guard.and_then(|g| g.build_key.as_deref());
    let total = count(
        c.conn,
        "SELECT count(*) FROM build_subscribers WHERE job_id=?1",
        params![job.as_str()],
    )?;
    if total == 0 && key.is_none() {
        return Ok(false);
    }
    let key = key.ok_or_else(|| {
        LedgerError::PolicyDenied("shared job requires its subscription build_key".into())
    })?;
    if guard.is_some_and(|g| g.replacement.is_some()) {
        return Err(LedgerError::Invalid(
            "detach a subscription separately from replacement".into(),
        ));
    }
    if count(
        c.conn,
        "SELECT count(*) FROM build_subscribers WHERE job_id=?1 AND build_key=?2",
        params![job.as_str(), key],
    )? == 0
    {
        return Err(LedgerError::PolicyDenied(
            "no such build subscription".into(),
        ));
    }
    if exec(
        c.conn,
        "UPDATE build_subscribers SET detached=1 WHERE job_id=?1 AND build_key=?2 AND detached=0",
        params![job.as_str(), key],
    )? != 0
    {
        emit(
            c,
            EntityKind::Job,
            job.as_str(),
            Some(job),
            "job.unsubscribed",
            json!({}),
        )?;
    }
    // A downstream job also consumes this producer. Detaching the last
    // named subscriber cannot cancel work that the graph still needs.
    Ok(count(
        c.conn,
        "SELECT count(*) FROM build_inputs WHERE producer=?1 AND resolved=0",
        params![job.as_str()],
    )? > 0
        || count(
            c.conn,
            "SELECT count(*) FROM build_subscribers WHERE job_id=?1 AND detached=0",
            params![job.as_str()],
        )? > 0)
}

pub struct PendingInputs {
    pub job: JobId,
    pub project: String,
    pub base: SnapshotId,
    pub imports: Vec<ArtifactInput>,
}

impl Ledger {
    /// Cheap index-only probe for whether any unresolved build input edges exist.
    pub fn has_unresolved_build_inputs(&self) -> Result<bool> {
        self.read_single(|c| {
            Ok(opt_row(
                c.conn,
                "SELECT 1 FROM build_inputs WHERE resolved = 0 LIMIT 1",
                [],
                |_| Ok(()),
            )?
            .is_some())
        })
    }

    /// Select work only once its inputs have settled, or immediately on a failed edge.
    pub fn pending_inputs(&self) -> Result<Vec<PendingInputs>> {
        const READY: &str = "SELECT j.id,p.name,j.snapshot_id
            FROM jobs j JOIN projects p ON p.id=j.project_id
            WHERE j.phase='queued' AND j.id IN (
                SELECT b.consumer FROM build_inputs b JOIN jobs parent ON parent.id=b.producer
                WHERE b.resolved=0 GROUP BY b.consumer
                HAVING min(parent.phase='finished')=1
                    OR max(parent.phase='finished' AND parent.outcome!=?1)=1
            ) ORDER BY j.seq LIMIT 32";
        const INPUTS: &str = "SELECT producer,path FROM build_inputs
            WHERE consumer=?1 AND resolved=0 ORDER BY path";
        self.read(|c| {
            if opt_row(
                c.conn,
                "SELECT 1 FROM build_inputs WHERE resolved = 0 LIMIT 1",
                [],
                |_| Ok(()),
            )?
            .is_none()
            {
                return Ok(Vec::new());
            }
            let mut ready = all_rows(c.conn, READY, params![to_json(&Outcome::Succeeded)?], |r| {
                Ok(PendingInputs {
                    job: id(r, 0)?,
                    project: text(r, 1)?,
                    base: crate::db::snapshot_id(r, 2)?,
                    imports: Vec::new(),
                })
            })?;
            for item in &mut ready {
                item.imports = all_rows(c.conn, INPUTS, params![item.job.as_str()], |r| {
                    Ok(ArtifactInput {
                        job_id: id(r, 0)?,
                        path: text(r, 1)?,
                    })
                })?;
            }
            Ok(ready)
        })
    }

    /// A cancellation that raced materialization wins. A restart before this
    /// transaction simply rebuilds the same content-addressed manifest.
    pub fn resolve_inputs(
        &self,
        item: &PendingInputs,
        result: Result<SnapshotId, String>,
    ) -> Result<()> {
        const UNRELEASED: &str =
            "SELECT count(*) FROM build_inputs b JOIN jobs p ON p.id=b.producer
            WHERE b.consumer=?1 AND (p.phase!='finished' OR p.outcome IS NOT ?2
                OR p.cleanup!='released' OR p.cancel_requested=1)";
        self.write(|c| {
            let job = jobs::load_row(c, &item.job)?;
            if job.phase != JobPhase::Queued
                || job.snapshot_id != item.base
                || !pending(c, &item.job)?
            {
                return Ok(());
            }
            let snapshot = match result {
                Ok(snapshot) => snapshot,
                Err(detail) => {
                    return jobs::finish(c, &job, &Outcome::Rejected { detail }, job.cleanup);
                }
            };
            projects::snapshot(c, &snapshot)?;
            let id = item.job.as_str();
            if count(
                c.conn,
                UNRELEASED,
                params![id, to_json(&Outcome::Succeeded)?],
            )? != 0
            {
                return Err(LedgerError::InvalidState(
                    "producer is not released successfully".into(),
                ));
            }
            exec(
                c.conn,
                "UPDATE jobs SET snapshot_id=?1,queue_reason=NULL WHERE id=?2",
                params![snapshot.digest().as_str(), id],
            )?;
            emit(
                c,
                EntityKind::Job,
                id,
                Some(&item.job),
                "job.inputs_ready",
                json!({"source":item.base,"snapshot":snapshot,"inputs":item.imports}),
            )?;
            exec(
                c.conn,
                "UPDATE build_inputs SET resolved=1 WHERE consumer=?1",
                params![id],
            )?;
            Ok(())
        })
    }
}
