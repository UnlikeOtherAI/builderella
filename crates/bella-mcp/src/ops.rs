//! The operations the bridge needs from the fleet.
//!
//! The server in this crate knows nothing about HTTP, capture or upload. The
//! `bella` binary supplies an implementation of [`FleetOps`] that does those
//! things; tests supply a fake.

use bella_core::api::{
    ArtifactView, EnvironmentView, ExplainResponse, FailureEvidence, FleetOverview, JobView,
    LogPage, LogQuery, PlanResponse, SessionInfo, WaitQuery, WaitResponse,
};
use bella_core::job::{CommandSpec, Priority};
use bella_core::platform::PlacementChoice;
use bella_core::resources::ResourceVector;
use bella_core::snapshot::Consistency;
use bella_core::{ApiError, EnvironmentId, JobId, SnapshotId};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What a job would run, without the parts that only matter once it is
/// submitted. Exactly one of `recipe` and `command` is set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanArgs {
    /// Canonical directory inside one of the server's allowed roots. The
    /// recipe file is read from here; nothing is uploaded for a plan.
    pub workspace: PathBuf,
    /// Recipe name from the workspace's `builderella.toml`.
    pub recipe: Option<String>,
    /// Ad-hoc command, pinned to the submitting platform unless `placement`
    /// says otherwise.
    pub command: Option<CommandSpec>,
    pub priority: Option<Priority>,
    pub placement: Option<PlacementChoice>,
    pub env: BTreeMap<String, String>,
    /// Requested overrides. A dimension left at zero is not overridden.
    pub resources: Option<ResourceVector>,
    /// Override idle silence timeout in seconds (`Some(0)` disables it).
    pub no_output_timeout_secs: Option<u64>,
}

/// One submission. Exactly one of `recipe` and `command` is set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmitArgs {
    pub cache_context: Option<String>,
    /// Canonical directory inside one of the server's allowed roots. This is
    /// the only directory the implementation may capture and upload.
    pub workspace: PathBuf,
    pub recipe: Option<String>,
    pub command: Option<CommandSpec>,
    pub priority: Option<Priority>,
    pub placement: Option<PlacementChoice>,
    pub env: BTreeMap<String, String>,
    /// Requested overrides. A dimension left at zero is not overridden.
    pub resources: Option<ResourceVector>,
    /// Override idle silence timeout in seconds (`Some(0)` disables it).
    pub no_output_timeout_secs: Option<u64>,
    /// Supplied by the caller or generated once per tool call. The same key
    /// with the same request returns the same job.
    pub idempotency_key: String,
    pub session: SessionInfo,
}

/// What `submit` reports once the job exists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmitOutcome {
    pub source_snapshot_id: SnapshotId,
    pub job: JobView,
    pub snapshot_id: SnapshotId,
    /// How coherent the capture was.
    pub consistency: Consistency,
    /// Paths left out of the snapshot because they matched a secret pattern.
    pub excluded_secrets: Vec<String>,
    pub warnings: Vec<String>,
}

/// Blocking fleet operations.
///
/// Every method may be called from several threads at once: each
/// `tools/call` runs on its own thread. Errors use the REST error shape so
/// the bridge can tell a policy denial from an infrastructure failure.
///
/// Nothing here changes machine policy, project policy, cloud budgets or
/// enrollment, and the server never calls [`FleetOps::cancel`] on its own:
/// only an explicit `cancel_job` tool call reaches it.
pub trait FleetOps: Send + Sync {
    /// Dry run: could the fleet run this, and where?
    fn plan(&self, req: PlanArgs) -> Result<PlanResponse, ApiError>;

    /// Capture `req.workspace`, upload it and create the job idempotently.
    /// Returns as soon as the job exists; it does not wait for the build.
    fn submit(&self, req: SubmitArgs) -> Result<SubmitOutcome, ApiError>;

    fn plan_build(
        &self,
        workspace: &Path,
        build: BuildSelection,
    ) -> Result<Vec<TaskPlan>, ApiError>;

    fn submit_build(
        &self,
        workspace: &Path,
        build: BuildSelection,
        session: SessionInfo,
    ) -> Result<BuildReceipt, ApiError>;

    fn job(&self, id: &JobId) -> Result<JobView, ApiError>;

    /// Long poll for at most `query.timeout_ms`. A timeout is a normal
    /// result with `timed_out` set and must not affect the job.
    fn wait(&self, id: &JobId, query: WaitQuery) -> Result<WaitResponse, ApiError>;

    /// Long poll like [`FleetOps::wait`] that aborts early and returns
    /// `Ok(None)` when `abandoned()` becomes `true`.
    ///
    /// Returning `None` means the implementation does not support in-flight
    /// cancellation and the caller should fall back to sliced [`FleetOps::wait`]
    /// calls.
    fn wait_cancellable(
        &self,
        id: &JobId,
        query: WaitQuery,
        abandoned: &(dyn Fn() -> bool + Send + Sync),
    ) -> Option<Result<Option<WaitResponse>, ApiError>> {
        let _ = (id, query, abandoned);
        None
    }

    /// One bounded page of log output, at most `query.limit_bytes` of text.
    fn logs(&self, id: &JobId, query: LogQuery) -> Result<LogPage, ApiError>;

    /// The lines of a failed job's output that look like errors.
    fn evidence(&self, id: &JobId) -> Result<FailureEvidence, ApiError>;

    /// Request cancellation. The returned view shows how far cleanup got.
    fn cancel(
        &self,
        id: &JobId,
        guard: &bella_core::api::SessionCancellation,
    ) -> Result<JobView, ApiError>;

    fn artifacts(&self, id: &JobId) -> Result<Vec<ArtifactView>, ApiError>;

    /// Download the artifact stored under `path` into the directory `dest`
    /// and return the file that was written, which is `dest` joined with
    /// `path`. The server has already checked that `dest` is inside an
    /// allowed root and that the target does not exist. Implementations
    /// must create the file exclusively and fail with
    /// [`bella_core::ErrorCode::Conflict`] rather than overwrite. When
    /// several attempts produced the same path, the newest attempt's
    /// artifact is the one to fetch.
    fn fetch_artifact(&self, id: &JobId, path: &str, dest: &Path) -> Result<PathBuf, ApiError>;

    /// Download a previously listed artifact without re-fetching job and
    /// artifact metadata for every file. Implementations that have direct
    /// object download access can override this; the default delegates to
    /// [`Self::fetch_artifact`].
    fn fetch_artifact_view(
        &self,
        id: &JobId,
        artifact: &ArtifactView,
        dest: &Path,
    ) -> Result<PathBuf, ApiError> {
        self.fetch_artifact(id, &artifact.path, dest)
    }

    fn environment(&self, id: &EnvironmentId) -> Result<EnvironmentView, ApiError>;

    /// Renew the lease. The returned view carries the deadline that now
    /// applies; a refusal is `PolicyDenied` or `InvalidState`.
    fn renew_environment(&self, id: &EnvironmentId) -> Result<EnvironmentView, ApiError>;

    /// Ask for the environment to be torn down.
    fn finish_environment(&self, id: &EnvironmentId) -> Result<EnvironmentView, ApiError>;

    fn explain(&self, id: &JobId) -> Result<ExplainResponse, ApiError>;

    fn reports(&self) -> Result<bella_core::api::FleetReports, ApiError>;

    fn fleet(&self) -> Result<FleetOverview, ApiError>;
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct TaskPlan {
    pub name: String,
    pub requires: Vec<bella_core::platform::CapabilityRequirement>,
    pub reservation: bella_core::resources::ResourceVector,
    pub imports: Vec<Import>,
    pub plan: PlanResponse,
}

/// A set of recipes or one-shot agent tasks resolved against one source capture.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildSelection {
    pub build_key: String,
    /// Override the selected recipes' priorities for this submission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    #[serde(default)]
    pub components: Vec<ComponentSelection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<BuildTask>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Import {
    pub from: String,
    pub path: String,
}

#[derive(Clone, Copy, Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShardRunner {
    Node,
    Playwright,
    Nextest,
}

/// An agent's one-shot recipe. No shell interpolation or implicit portability.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildTask {
    pub name: String,
    pub command: Vec<String>,
    pub cacheable: bool,
    pub cache_context: Option<String>,
    #[serde(default)]
    pub share: bool,
    pub priority: Option<Priority>,
    pub cpu: Option<f64>,
    pub memory: Option<String>,
    pub disk: Option<String>,
    pub timeout: Option<String>,
    pub target: Option<String>,
    #[serde(default)]
    pub tokens: BTreeMap<String, u64>,
    #[serde(default)]
    pub hosts: Vec<String>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub imports: Vec<Import>,
    pub shards: Option<u32>,
    pub runner: Option<ShardRunner>,
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentSelection {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub share: bool,
    pub recipe: String,
    pub cacheable: bool,
    pub cache_context: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct BuildReceipt {
    pub source_snapshot_id: SnapshotId,
    pub components: Vec<ComponentReceipt>,
    /// If publication stopped, earlier receipts still identify real jobs.
    pub stopped_at: Option<String>,
    pub error: Option<ApiError>,
    /// The controller's warnings across the components, each once: a
    /// component no machine can run, machines out of contact, stuck jobs.
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ComponentReceipt {
    pub recipe: String,
    pub job_id: JobId,
    pub snapshot_id: SnapshotId,
    pub submission: Option<bella_core::api::SubmissionKind>,
    pub advice: Vec<String>,
}
