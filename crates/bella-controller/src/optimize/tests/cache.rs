use super::*;

#[test]
fn names_cold_slots_when_other_workspace_caches_are_warm() {
    let mut job = make_job("a", "nessie", "admin-typecheck", "executing", 60_000);
    job.cache_status = Some(CacheStatus::WarmCache);
    job.attempts.push(AttemptView {
        usage: Some(UsageSummary {
            warm_caches: vec!["node-modules".into()],
            cold_caches: vec!["turbo".into()],
            ..Default::default()
        }),
        ..make_attempt(JobPhase::Executing, 45_000, None)
    });

    annotate_job(&mut job, UnixMillis(NOW));

    let hint = job
        .optimization_hints
        .iter()
        .find(|hint| hint.code == OptimizationCode::ColdCachePrime)
        .unwrap();
    assert_eq!(
        hint.message,
        "These workspace caches started empty on this machine: turbo."
    );
    assert_eq!(job.cache_status, Some(CacheStatus::WarmCache));
}

#[test]
fn skips_uncached_hint_for_short_runs_and_keeps_it_for_queued_or_longer_runs() {
    // Fast finished check (270ms): should not warn about missing workspace caches.
    let mut fast_done = make_job("fast-done", "app", "upload-checks", "finished", 5_000);
    fast_done.cache_status = Some(CacheStatus::Uncached);
    fast_done.outcome = Some(Outcome::Succeeded);
    fast_done.cleanup = CleanupState::Released;
    fast_done
        .attempts
        .push(make_attempt(JobPhase::Finished, 1_270, Some(1_000)));
    annotate_job(&mut fast_done, UnixMillis(NOW));
    assert!(
        !fast_done
            .optimization_hints
            .iter()
            .any(|h| h.code == OptimizationCode::UncachedBuild),
        "{:?}",
        fast_done.optimization_hints
    );

    // Freshly started executing job (3s): waits until threshold before warning.
    let mut early_exec = make_job("early-exec", "app", "upload-checks", "executing", 4_000);
    early_exec.cache_status = Some(CacheStatus::Uncached);
    early_exec
        .attempts
        .push(make_attempt(JobPhase::Executing, 3_000, None));
    annotate_job(&mut early_exec, UnixMillis(NOW));
    assert!(
        !early_exec
            .optimization_hints
            .iter()
            .any(|h| h.code == OptimizationCode::UncachedBuild),
        "{:?}",
        early_exec.optimization_hints
    );

    // Longer executing job (12s): emits UncachedBuild warning.
    let mut long_exec = make_job("long-exec", "app", "build", "executing", 13_000);
    long_exec.cache_status = Some(CacheStatus::Uncached);
    long_exec
        .attempts
        .push(make_attempt(JobPhase::Executing, 12_000, None));
    annotate_job(&mut long_exec, UnixMillis(NOW));
    assert!(
        long_exec
            .optimization_hints
            .iter()
            .any(|h| h.code == OptimizationCode::UncachedBuild),
        "{:?}",
        long_exec.optimization_hints
    );

    // Queued uncached job (no attempt started yet): keeps UncachedBuild advisory.
    let mut queued = make_job("queued-uncached", "app", "build", "queued", 1_000);
    queued.cache_status = Some(CacheStatus::Uncached);
    annotate_job(&mut queued, UnixMillis(NOW));
    assert!(
        queued
            .optimization_hints
            .iter()
            .any(|h| h.code == OptimizationCode::UncachedBuild),
        "{:?}",
        queued.optimization_hints
    );
}

#[test]
fn daemon_delegated_jobs_skip_uncached_build_warning() {
    use bella_core::job::JobSpec;
    use bella_core::platform::CapabilityRequirement;
    use std::collections::BTreeMap;

    // List-view job (`spec: None`) with `delegates_to_daemon = true` suppresses UncachedBuild.
    let mut list_docker = make_job(
        "docker-list",
        "nessie",
        "prod-image-web",
        "finished",
        90_000,
    );
    list_docker.cache_status = Some(CacheStatus::Uncached);
    list_docker.delegates_to_daemon = true;
    list_docker.auto_size = false;
    list_docker.outcome = Some(Outcome::Succeeded);
    list_docker.cleanup = CleanupState::Released;
    list_docker
        .attempts
        .push(make_attempt(JobPhase::Finished, 60_000, Some(1000)));
    annotate_job(&mut list_docker, UnixMillis(NOW));
    assert!(
        !list_docker
            .optimization_hints
            .iter()
            .any(|h| h.code == OptimizationCode::UncachedBuild),
        "{:?}",
        list_docker.optimization_hints
    );

    // Detail-view job whose spec requires `docker` also suppresses UncachedBuild.
    let mut detail_docker = make_job(
        "docker-detail",
        "auditor",
        "tool-images",
        "finished",
        90_000,
    );
    detail_docker.cache_status = Some(CacheStatus::Uncached);
    let mut spec: JobSpec = serde_json::from_value(json!({
        "recipe": "tool-images",
        "recipe_digest": "bb".repeat(32),
        "steps": [{
            "name": "main",
            "kind": "task",
            "command": { "type": "shell", "script": "docker build ." }
        }],
        "envelope": ResourceEnvelope::fixed(ResourceVector::new(2000, 4 * GIB, 0)),
        "max_attempts": 1,
        "timeout_secs": 1800,
        "cleanup_timeout_secs": 60
    }))
    .unwrap();
    spec.compatibility.requires.push(CapabilityRequirement {
        name: "docker".into(),
        version: None,
        attributes: BTreeMap::new(),
    });
    detail_docker.spec = Some(spec);
    detail_docker.outcome = Some(Outcome::Succeeded);
    detail_docker.cleanup = CleanupState::Released;
    detail_docker
        .attempts
        .push(make_attempt(JobPhase::Finished, 60_000, Some(1000)));
    annotate_job(&mut detail_docker, UnixMillis(NOW));
    assert!(
        !detail_docker
            .optimization_hints
            .iter()
            .any(|h| h.code == OptimizationCode::UncachedBuild),
        "{:?}",
        detail_docker.optimization_hints
    );

    // A non-daemon uncached job still emits UncachedBuild.
    let mut plain = make_job("plain-uncached", "nessie", "t3-check", "finished", 90_000);
    plain.cache_status = Some(CacheStatus::Uncached);
    plain.outcome = Some(Outcome::Succeeded);
    plain.cleanup = CleanupState::Released;
    plain
        .attempts
        .push(make_attempt(JobPhase::Finished, 60_000, Some(1000)));
    annotate_job(&mut plain, UnixMillis(NOW));
    assert!(
        plain
            .optimization_hints
            .iter()
            .any(|h| h.code == OptimizationCode::UncachedBuild),
        "{:?}",
        plain.optimization_hints
    );
}
