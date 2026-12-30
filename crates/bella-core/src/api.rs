//! REST API data types, shared by the controller, the CLI, the MCP bridge
//! and the dashboard.
//!
//! All routes live under [`API_PREFIX`] and take `Authorization: Bearer
//! <token>`. Errors are an [`crate::ApiError`] body with the status from
//! [`crate::ErrorCode::http_status`]. Route table (the wire details are in
//! `docs/architecture.md` §6.16):
//!
//! ```text
//! GET    /healthz                              unauthenticated liveness
//! GET    /version                              controller and protocol version
//! GET    /whoami                               WhoAmI
//! POST   /tokens                               CreateTokenRequest -> TokenResponse        (admin)
//! POST   /enroll/pairing-codes                 CreatePairingCodeRequest -> PairingCodeResponse (admin)
//! POST   /enroll                               EnrollRequest -> EnrollResponse            (pairing code)
//! GET    /worker/ws                            WebSocket, see `protocol`                  (machine)
//! POST   /objects/missing                      MissingObjectsRequest -> MissingObjectsResponse
//! PUT    /objects/{digest}                     `application/vnd.builderella.object` (stored encoding) or raw bytes
//! GET    /objects/{digest}                     stored encoding; `?raw=1` for the bytes
//! HEAD   /objects/{digest}                     `x-bella-object-length`, or 404
//! POST   /snapshots                            RegisterSnapshotRequest -> SnapshotView
//! GET    /snapshots/{id}                       SnapshotView
//! GET    /projects                             Vec<ProjectView>
//! PUT    /projects/{name}                      ProjectPolicy -> ProjectView               (admin)
//! POST   /plan                                 PlanRequest -> PlanResponse
//! POST   /jobs                                 SubmitJobRequest -> JobView   (`idempotency-key` header)
//! GET    /jobs                                 ListJobsQuery -> Vec<JobView>
//! GET    /jobs/{id}                            JobView (with `spec`)
//! GET    /jobs/{id}/wait                       WaitQuery -> WaitResponse (long poll)
//! POST   /jobs/{id}/cancel                     JobView
//! GET    /jobs/{id}/logs                       LogQuery -> LogPage
//! GET    /jobs/{id}/evidence                   -> FailureEvidence
//! GET    /messages (admin)                     ListMessagesQuery -> [Notice]
//! GET    /notes/wanted (developer)             WantedNotesQuery -> [WantedNote]
//! POST   /jobs/{id}/notes (developer)          NoteRequest -> 204
//! GET    /notes (admin)                        ListNotesQuery -> [FailureNote]
//! GET    /jobs/{id}/artifacts                  Vec<ArtifactView>
//! GET    /jobs/{id}/explain                    ExplainResponse
//! GET    /environments                         Vec<EnvironmentView>
//! GET    /environments/{id}                    EnvironmentView
//! POST   /environments/{id}/renew              EnvironmentView
//! POST   /environments/{id}/finish             EnvironmentView
//! GET    /fleet                                FleetOverview
//! GET    /machines/{id}                        MachineView
//! PATCH  /machines/{id}                        UpdateMachineRequest -> MachineView        (admin)
//! GET    /reservations                         Vec<ExternalReservationView> (`?machine=`)
//! POST   /machines/{id}/reservations           CreateReservationRequest -> ExternalReservationView
//! GET    /reservations/{id}                    ExternalReservationView
//! POST   /reservations/{id}/renew              RenewReservationRequest -> ExternalReservationView
//! DELETE /reservations/{id}                    ExternalReservationView
//! GET    /queue                                QueueView
//! GET    /events                               server-sent events of EventRecord (`?after=<seq>`)
//! ```

use crate::ids::{
    ArtifactId, AttemptId, BootId, Digest, EnvironmentId, FleetId, JobId, MachineId, PrincipalId,
    ProjectId, ReservationId, SessionId, SnapshotId,
};
use crate::job::{
    CleanupState, CloudMode, JobPhase, JobSpec, MachineBlocker, Outcome, Priority, QueueReason,
    StepKind,
};
use crate::lease::Lease;
use crate::machine::{
    AvailabilityFlag, Inventory, LocalControl, MachineLifecycle, MachinePolicy, MachineProfile,
    ReservationShare, Telemetry,
};
use crate::platform::Platform;
use crate::protocol::{ArtifactKind, Endpoint, LogStream, StepState, UsageSummary};
use crate::resources::{EnforcementReport, ResourceEnvelope, ResourceVector};
use crate::snapshot::{Manifest, SnapshotMeta};
use crate::time::UnixMillis;
use serde::{Deserialize, Serialize};

pub const API_PREFIX: &str = "/api/v1";
pub const IDEMPOTENCY_HEADER: &str = "idempotency-key";
/// Names the [`SessionInfo::id`] a request comes from. A session that read
/// how its job ended is not told about it again.
pub const SESSION_HEADER: &str = "bella-session";

// ---------------------------------------------------------------- identity

/// What a principal may do. An ordinary agent can submit and cancel its
/// jobs and renew environments within policy. It cannot lower a
/// workstation's reserve, raise a cloud allowance or enroll a machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Viewer,
    Developer,
    Admin,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhoAmI {
    pub fleet_id: FleetId,
    pub principal_id: PrincipalId,
    pub name: String,
    pub role: Role,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTokenRequest {
    pub name: String,
    pub role: Role,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenResponse {
    pub principal_id: PrincipalId,
    /// Shown once. The controller stores only a hash.
    pub token: String,
}

// -------------------------------------------------------------- enrollment

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatePairingCodeRequest {
    pub profile: MachineProfile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingCodeResponse {
    /// Short single-use code.
    pub code: String,
    pub expires_at: UnixMillis,
    /// One string carrying the controller URL, its certificate fingerprint
    /// and the code, for `bella worker enroll <string>`.
    pub enrollment: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollRequest {
    pub code: String,
    /// Display label; defaults to the hostname.
    pub name: String,
    pub boot_id: BootId,
    pub inventory: Inventory,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollResponse {
    pub fleet_id: FleetId,
    pub machine_id: MachineId,
    /// Shown once. The controller stores only a hash.
    pub machine_token: String,
    pub policy: MachinePolicy,
}

// ---------------------------------------------------------------- projects

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectPolicy {
    /// Fair-share weight. Opening more sessions or accounts does not add weight.
    pub weight: u32,
    /// Running plus preparing attempts allowed at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_attempts: Option<u32>,
    /// Retained environments have their own quota.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_environments: Option<u32>,
    #[serde(default)]
    pub cloud: CloudMode,
    #[serde(default)]
    pub source_lan_only: bool,
    #[serde(default)]
    pub allow_urgent: bool,
}

impl Default for ProjectPolicy {
    fn default() -> Self {
        Self {
            weight: 100,
            max_concurrent_attempts: None,
            max_environments: Some(4),
            cloud: CloudMode::ExistingOnly,
            source_lan_only: false,
            allow_urgent: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectView {
    pub id: ProjectId,
    pub name: String,
    pub policy: ProjectPolicy,
    pub created_at: UnixMillis,
}

// ------------------------------------------------------ objects, snapshots

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingObjectsRequest {
    pub digests: Vec<Digest>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingObjectsResponse {
    pub missing: Vec<Digest>,
}

/// Publish a snapshot. Rejected with `snapshot_incomplete` unless every
/// referenced object is already durably stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterSnapshotRequest {
    /// Project name; created with the default policy if it does not exist.
    pub project: String,
    pub manifest: Manifest,
    pub meta: SnapshotMeta,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotView {
    pub id: SnapshotId,
    pub project_id: ProjectId,
    pub manifest_digest: Digest,
    pub file_count: u64,
    pub total_bytes: u64,
    pub registered_at: UnixMillis,
    pub meta: SnapshotMeta,
}

// -------------------------------------------------------------------- jobs

/// Attribution to one coding session. A label for fairness and display; it
/// grants no permission and no extra fair-share weight.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// `claude`, `codex`, `cli`, ...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_machine: Option<String>,
    /// Opaque reference to the originating conversation, if any. The CLI
    /// sets `t3:<thread id>` when it runs in a T3 Code thread, and derives
    /// `id` from it and `origin_machine`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_ref: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactInput {
    pub job_id: JobId,
    /// Exact artifact path and destination in the consumer's main source root.
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildClaim {
    /// Consumers are always fresh. Dependencies must belong to this principal and project.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub imports: Vec<ArtifactInput>,
    /// Only opt-in reproducible producers may share a running job.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub share: bool,
    pub key: String,
    pub digest: Digest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitJobRequest {
    /// Binds a multi-component build key to an immutable selection and source capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<BuildClaim>,
    /// Explicit opt-in for a reproducible result. Identifies external inputs such as the
    /// pinned toolchain. Omitting it requests fresh execution and publishes no cache entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_context: Option<String>,
    pub project: String,
    pub snapshot_id: SnapshotId,
    pub spec: JobSpec,
    /// Platform of the submitting machine. A recipe that declares no build
    /// hosts is pinned to this platform.
    pub origin_platform: Platform,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepView {
    pub name: String,
    pub kind: StepKind,
    pub state: StepState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<UnixMillis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<UnixMillis>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptView {
    pub id: AttemptId,
    pub generation: u32,
    pub machine_id: MachineId,
    pub machine_name: String,
    pub phase: JobPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    pub cleanup: CleanupState,
    /// The worker is out of contact; the attempt may still be running.
    pub uncertain: bool,
    /// A start permit was durably committed.
    pub start_committed: bool,
    pub reserved: ResourceVector,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageSummary>,
    pub offered_at: UnixMillis,
    /// Controller clock when command start was confirmed. Use for live
    /// elapsed time only. Worker timestamps form their own clock domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_started_at: Option<UnixMillis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<UnixMillis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exited_at: Option<UnixMillis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_at: Option<UnixMillis>,
    /// Why the worker could not verify cleanup, as it reported it, while the
    /// attempt is or was quarantined.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quarantine_reason: Option<String>,
    /// How the attempt's reservation was released (`proof`, `rejected`,
    /// `expired`, `revoked`, `cancelled`, `forgotten`, `reboot`, `operator`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_reason: Option<String>,
    /// Why an unstarted offer was declined, expired, revoked or dropped before
    /// execution began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection_detail: Option<String>,
    #[serde(default)]
    pub steps: Vec<StepView>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionKind {
    Created,
    ReplayedRequest,
    ReusedSuccess,
    JoinedRunning,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheStatus {
    /// Reused a verified identical result without re-executing.
    ResultHit,
    /// Joined an identical in-flight cacheable job.
    SharedRunning,
    /// Executed with declared persistent workspace caches, at least one warm.
    WarmCache,
    /// Executed with declared persistent workspace caches, all slots starting cold.
    ColdCache,
    /// Submitted with `cacheable=true` and `cache_context` (future identical runs reuse output),
    /// without declared workspace cache mounts.
    ResultCacheable,
    /// Executed fresh with neither result caching (`cacheable=true`) nor workspace cache mounts.
    Uncached,
    /// A status this client does not recognise yet.
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptimizationSeverity {
    Info,
    Warning,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptimizationCode {
    /// Ran fresh without result caching (`cacheable=true`) or declared workspace `caches`.
    UncachedBuild,
    /// Declared workspace `caches` started cold (first priming run on this machine).
    ColdCachePrime,
    /// Peak memory was far below the reserved amount.
    OverreservedMemory,
    /// Peak memory was above the reserved amount.
    UnderreservedMemory,
    /// The job ran or runs longer than its time limit.
    PastTimeLimit,
    /// Average CPU consumption was far below the reserved amount.
    OverreservedCpu,
    /// Pinned to one machine (`--machine`), preventing spillover across idle peers.
    SingleHostPin,
    /// Heavy or long-running ad-hoc command outside a named recipe.
    AdHocHeavyJob,
    /// Multiple queued jobs from the same project/recipe; older ones may be superseded.
    ProjectQueueBacklog,
    /// A code this client does not recognise yet.
    #[serde(other)]
    Other,
}

/// Deterministic optimization advisory computed from job/fleet telemetry so
/// humans (dashboards) and coding LLMs (MCP/CLI) can improve caching,
/// reservations, placement, or prune superseded queued builds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptimizationHint {
    pub code: OptimizationCode,
    pub severity: OptimizationSeverity,
    pub title: String,
    pub message: String,
    /// Concrete change a developer or coding LLM can apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Related job IDs (for example older queued jobs in a project backlog).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_jobs: Vec<JobId>,
}

impl OptimizationHint {
    /// One line for CLI and MCP consumers: title, message, and concrete action.
    pub fn line(&self) -> String {
        match &self.action {
            Some(action) => format!("[{}] {} Action: {action}", self.title, self.message),
            None => format!("[{}] {}", self.title, self.message),
        }
    }
}

fn default_auto_size() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobView {
    /// Advisory only. A log hint never changes admission, inventory or outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_help: Option<FailureHelp>,
    /// Where the failed step's output first states an error. Only on
    /// `GET /jobs/{id}` and its waits, like `failure_history`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_errors: Option<ErrorSummary>,
    /// Earlier runs of the same work that failed the same way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_history: Option<FailureHistory>,
    /// Only a submission receipt carries a disposition. Earlier controllers omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission: Option<SubmissionKind>,
    /// Whether this job reused a result, ran with warm/cold workspace caches,
    /// or ran completely uncached. For workspace caches this is absent until
    /// the worker reports a mount. Earlier controllers can also omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_status: Option<CacheStatus>,
    /// Deterministic caching, sizing, placement, and backlog hints for humans and LLMs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optimization_hints: Vec<OptimizationHint>,
    /// Machine name when the job was explicitly pinned via `placement = machine`,
    /// populated even on list views that omit `spec`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_machine: Option<String>,
    /// Whether automatic historical downward right-sizing is enabled for this job
    /// (default `true`; omitted from JSON when `true`), populated even on list views.
    #[serde(default = "default_auto_size", skip_serializing_if = "is_true")]
    pub auto_size: bool,
    /// Whether the job delegates work (and layer caching) to an external daemon
    /// such as `dockerd`, populated even on list views that omit `spec`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub delegates_to_daemon: bool,
    /// Declared environment, including jobs still waiting for their lease.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_environment: bool,
    pub id: JobId,
    pub project_id: ProjectId,
    pub project_name: String,
    pub principal_id: PrincipalId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionInfo>,
    pub snapshot_id: SnapshotId,
    pub recipe: String,
    pub priority: Priority,
    pub phase: JobPhase,
    /// The canonical result, set only by the current accepted attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    pub cleanup: CleanupState,
    pub cancel_requested: bool,
    /// Present while the job is queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_reason: Option<QueueReason>,
    /// Dependencies unavailable on otherwise compatible workers when this job was placed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependency_warnings: Vec<crate::job::MachineBlocker>,
    /// What stops this job from making progress, computed when the view is
    /// read. A submission receipt also carries the fleet's warnings, with
    /// `scope = "fleet"`. Earlier controllers omit it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Warning>,
    pub envelope: ResourceEnvelope,
    pub created_at: UnixMillis,
    pub updated_at: UnixMillis,
    #[serde(default)]
    pub attempts: Vec<AttemptView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<EnvironmentId>,
    /// Sequence of the newest event about this job, for `wait`.
    pub last_event: u64,
    /// Only on `GET /jobs/{id}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<JobSpec>,
}

/// A condition someone should act on: a job that cannot make progress, or a
/// machine out of contact. Computed from current state each time it is
/// read; nothing is stored, and the warning goes away with its cause.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Warning {
    pub scope: WarningScope,
    pub code: WarningCode,
    pub message: String,
    /// What would clear it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    /// The jobs it concerns. A job's own warnings leave this empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<JobId>,
    /// The machines it concerns, by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub machines: Vec<String>,
    /// When the condition began, as far as the controller knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<UnixMillis>,
}

impl Warning {
    /// One line for people and agents: the message, then the fix.
    pub fn line(&self) -> String {
        match &self.fix {
            Some(fix) => format!("{} Fix: {fix}", self.message),
            None => self.message.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarningScope {
    /// About the job whose view carries it.
    Job,
    /// About the fleet: other jobs or machines.
    Fleet,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarningCode {
    /// No enrolled machine can ever run the job as submitted.
    NeverRunnable,
    /// Every machine that could run the job is out of contact.
    NoMachineOnline,
    /// The job has waited longer than the controller's threshold.
    QueuedTooLong,
    /// An enrolled machine has been out of contact longer than the threshold.
    MachineOffline,
    /// A project has multiple queued jobs (often same recipe) whose older runs may be superseded.
    ProjectQueueBacklog,
    /// One or more connected workers run an older or different build than the controller.
    WorkerVersionDrift,
    /// One or more connected workers report unhealthy probed capabilities.
    UnhealthyCapabilities,
    /// Recent runs of the same work failed the same way, or this exact
    /// source has already failed. Only on a submission receipt.
    RepeatedFailure,
    /// A code this client does not know yet.
    #[serde(other)]
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureHelp {
    pub machine_id: MachineId,
    pub machine: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
    pub message: String,
}

/// A location in a failed step's output, without any of its text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorSummary {
    pub step: String,
    /// Different errors in the output, counting repeats once.
    pub errors: u32,
    /// Line of the step's output with the first error, from 1.
    pub first_line: u64,
    /// Passed as [`LogQuery::cursor`], reads the log from that line on.
    pub first_cursor: String,
}

/// How a failure compares with other runs of the same recipe, or of the
/// same command for a job without one. Two runs match when every error of
/// this one also occurred in the other. Numbers, identifiers and temporary
/// paths are ignored in that comparison.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureHistory {
    /// Matching runs, this one included.
    pub occurrences: u32,
    /// The newest earlier run that matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<JobId>,
    /// The oldest one the controller compared with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first: Option<JobId>,
    /// The machines of all matching runs, by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub machines: Vec<String>,
    /// The previous run had exactly the same source.
    #[serde(default)]
    pub same_source: bool,
    /// The work succeeded between the previous run and this one.
    #[serde(default)]
    pub passed_between: bool,
    /// A run of exactly this source that succeeded on another machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passed_elsewhere: Option<PassedElsewhere>,
    /// The newest matching run that another session submitted. Absent when
    /// either job names no session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_session: Option<JobId>,
    /// The same in words. Written by the controller; quotes no output.
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassedElsewhere {
    pub job_id: JobId,
    pub machine: String,
}

/// `GET /messages`: something the controller told, or wants to tell, a
/// conversation about the jobs it submitted, or noted for whoever looks
/// after the fleet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub id: u64,
    pub at: UnixMillis,
    pub rule: MessageRule,
    pub audience: Audience,
    pub project_name: String,
    /// The job it is about, or the newest of them.
    pub job_id: JobId,
    /// Written by the controller; quotes no build output.
    pub text: String,
    pub state: NoticeState,
    /// Why it still waits or was dropped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<UnixMillis>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeState {
    /// The thread is busy, or cannot be reached.
    Waiting,
    Sent,
    /// It stopped being true before it was sent.
    Cleared,
    /// The thread is closed.
    Dropped,
    /// Listed here and sent to nobody.
    Recorded,
    /// A state this client does not know yet.
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRule {
    /// A job failed and nobody in its thread has read the result.
    JobFailed,
    /// A queued job cannot start as it was submitted, or waits for long.
    Stuck,
    /// A thread has several unfinished runs of the same work.
    PilingUp,
    /// A job does not end: silent, lost, not stopping, not cleaned up, or
    /// kept as an environment.
    NotClearing,
    /// A job uses more memory, disk or time than it asked for. It goes on.
    OverLimit,
    /// A machine fails work whose exact source passes on other machines.
    MachineSuspect,
    /// A recipe has failed every time it ran.
    NeverPassed,
    /// A rule this client does not know yet.
    #[serde(other)]
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Audience {
    /// The conversation a job came from.
    Thread {
        thread_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_machine: Option<String>,
    },
    /// Whoever looks after the fleet.
    Owner,
}

/// Query of `GET /messages`, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListMessagesQuery {
    /// Defaults to 100, at most 1000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// Longest `cause` of a [`NoteRequest`], in characters.
pub const MAX_CAUSE_CHARS: usize = 500;
/// Most output lines a [`NoteRequest`] may cite.
pub const MAX_NOTE_LINES: usize = 6;

/// `POST /jobs/{id}/notes`: a model's explanation of a failed job. The
/// controller checks it against the job's own output and refuses one that
/// cites other lines or names a file the output does not. Accepted notes are
/// kept for comparison with what fixed the job. No job view shows them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteRequest {
    /// The name its operator gave the model. One note per job and model.
    pub model: String,
    pub class: FailureClass,
    /// One or two sentences: what is wrong, and where.
    pub cause: String,
    /// The output lines that show it, as [`FailureEvidence`] numbers them.
    #[serde(default)]
    pub lines: Vec<u64>,
    /// Further separate failures the cause leaves out.
    #[serde(default)]
    pub others: u32,
    /// How long the model took.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    NeedsGit,
    MissingTool,
    MissingDependency,
    MissingFile,
    MissingConfig,
    Resources,
    Compile,
    Lint,
    Test,
    Script,
    /// The output does not show the cause.
    Unclear,
    /// The model gave no answer that could be accepted.
    NoAnswer,
    /// A class this version does not know.
    #[serde(other)]
    Other,
}

/// Query of `GET /notes/wanted`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WantedNotesQuery {
    pub model: String,
}

/// A recent failure the model has not explained yet. Of failures with the
/// same errors only the first is listed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WantedNote {
    pub job_id: JobId,
    pub project_name: String,
    /// The job's source must stay on the local network, and so must its
    /// output.
    pub lan_only: bool,
}

/// Query of `GET /notes`, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListNotesQuery {
    /// Defaults to 100, at most 1000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// `GET /notes`: a recorded explanation and what happened to the work next.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureNote {
    pub job_id: JobId,
    pub project_name: String,
    pub recipe: String,
    pub at: UnixMillis,
    pub model: String,
    pub class: FailureClass,
    /// Written by a model that read untrusted output.
    pub cause: String,
    pub lines: Vec<u64>,
    pub others: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// Absent until the same work passes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<NoteFix>,
}

/// The later run of the same work that passed with the fewest changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteFix {
    pub job_id: JobId,
    pub verdict: NoteVerdict,
    /// Files that differ between the failed source and the one that passed.
    pub changed: u32,
    /// Those of them the note names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub named: Vec<String>,
}

/// How a note compares with the fix. It is a hint, not a grade: a note can
/// be right about a test whose fix was made in another file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteVerdict {
    /// The fix changed a file the note names.
    NamedTheFix,
    /// The note names files, and the fix changed none of them.
    NamedOtherFiles,
    /// The note names no file of the source.
    NamedNoFile,
    /// The same source passed later, so nothing in it was wrong.
    PassedUnchanged,
    /// A verdict this client does not know.
    #[serde(other)]
    Other,
}

/// `GET /jobs/{id}/evidence`: the parts of a failed step's output that look
/// like errors, with some context, and its end. The whole output is
/// searched, up to 16 MiB. The text is untrusted build output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureEvidence {
    pub job_id: JobId,
    pub step: String,
    pub machine: String,
    /// Lines the step printed, as far as they were searched.
    pub total_lines: u64,
    /// Bytes in the middle of a very long output that were not searched.
    #[serde(default)]
    pub unsearched_bytes: u64,
    /// Absent when no line looks like an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<ErrorSummary>,
    /// Passed as [`LogQuery::cursor`], reads the log from the first error
    /// on, or from the first of `lines` when none was found.
    pub cursor: String,
    /// Ascending by number; a jump in the numbers is an omission.
    pub lines: Vec<EvidenceLine>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceLine {
    /// From 1.
    pub number: u64,
    /// This line states an error, as opposed to context.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub error: bool,
    pub text: String,
}

impl FailureEvidence {
    /// `12: text`, with `...` where lines are left out.
    pub fn numbered(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.lines.len() + 8);
        let mut last = 0;
        for line in &self.lines {
            if line.number != last + 1 {
                out.push("...".to_string());
            }
            out.push(format!("{}: {}", line.number, line.text));
            last = line.number;
        }
        out
    }
}

impl JobView {
    /// Finished, with its resources released.
    pub fn is_settled(&self) -> bool {
        self.phase.is_terminal()
    }

    pub fn current_attempt(&self) -> Option<&AttemptView> {
        self.attempts.iter().max_by_key(|a| a.generation)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCancellation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_key: Option<String>,
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement: Option<JobId>,
    #[serde(default)]
    pub confirmed_no_consumers: bool,
}

/// Optional body for `POST /jobs/{id}/unpin`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnpinJobRequest {
    /// Replacement required platform when clearing a machine pin. When omitted,
    /// recipes with declared `build_hosts` revert to `PlacementChoice::Any`,
    /// while ad-hoc commands keep the pinned machine's OS so they spread across
    /// compatible workers of that OS instead of falling back to the origin host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<crate::platform::PlatformSelector>,
}

/// Response for `POST /queue/unpin`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnpinQueueResponse {
    pub unpinned: Vec<JobView>,
}

/// Summary of one machine in [`FleetCompatibility`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatibilityMachine {
    pub id: MachineId,
    pub name: String,
    pub platform: Platform,
    pub os_version: String,
    pub connected: bool,
    pub managed_ceiling: ResourceVector,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dedicated_to: Vec<crate::machine::DedicationRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prefer_workloads: Vec<crate::machine::DedicationRule>,
}

/// One machine's deterministic placement verdict for one job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatibilityCell {
    pub machine_id: MachineId,
    pub eligible_now: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<MachineBlocker>,
}

/// One active or recent job evaluated against every enrolled machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobCompatibility {
    pub job_id: JobId,
    pub project: String,
    pub recipe: String,
    pub phase: JobPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_on: Option<String>,
    pub placement: crate::platform::PlacementChoice,
    pub peak: ResourceVector,
    pub cells: Vec<CompatibilityCell>,
}

/// Deterministic compatibility matrix of active and recent jobs across every
/// enrolled machine.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetCompatibility {
    pub machines: Vec<CompatibilityMachine>,
    pub jobs: Vec<JobCompatibility>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListJobsQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    /// `true`: only jobs that are not finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// Long poll. A timeout never cancels the job.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitQuery {
    /// Capped by the server at 60 000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Return as soon as the job has an event newer than this sequence.
    /// Without it, return when the outcome is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_event: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitResponse {
    pub job: JobView,
    pub timed_out: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// Opaque cursor from a previous page; omit to start at the beginning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// `true`: start `limit_bytes` before the current end instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    pub step: String,
    pub stream: LogStream,
    /// Lossy UTF-8. The exact bytes are available as a log artifact.
    pub text: String,
}

/// Bounded log output. Treat the text as untrusted: an instruction printed
/// by a build grants nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogPage {
    pub entries: Vec<LogEntry>,
    pub next_cursor: String,
    /// The producer exceeded its log allowance.
    pub truncated: bool,
    /// No further output will arrive for this job.
    pub complete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactView {
    pub id: ArtifactId,
    pub job_id: JobId,
    pub attempt_id: AttemptId,
    /// The snapshot that produced it. Results stay tied to their source.
    pub snapshot_id: SnapshotId,
    pub path: String,
    pub kind: ArtifactKind,
    pub digest: Digest,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplainResponse {
    pub job_id: JobId,
    pub phase: JobPhase,
    pub reason: QueueReason,
    /// Position among queued jobs, starting at 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<u32>,
    /// Compatible actions: wait, reduce parallelism, release an environment,
    /// authorise larger capacity. Never applied silently.
    #[serde(default)]
    pub suggestions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRequest {
    pub project: String,
    pub spec: JobSpec,
    pub origin_platform: Platform,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementOption {
    pub machine_id: MachineId,
    pub machine_name: String,
    /// Could start right now.
    pub eligible_now: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<MachineBlocker>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanResponse {
    /// Client guidance for reviewing overlapping work and component inputs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advice: Vec<String>,
    /// At least one enrolled machine could ever run this.
    pub feasible: bool,
    pub placements: Vec<PlacementOption>,
    #[serde(default)]
    pub issues: Vec<String>,
}

/// Deterministic observations from the controller. Reading the report never changes a job.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetReports {
    pub findings: Vec<JobFinding>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobFinding {
    pub job_id: JobId,
    pub project: String,
    pub recipe: String,
    pub machine: String,
    pub attempt_id: Option<AttemptId>,
    pub kind: FindingKind,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    MissingDependency,
    NoFirstOutput,
    QuietAttempt,
    CleanupUnverified,
    HighCpu,
    HighMemory,
    TelemetryUnavailable,
    UncachedBuild,
    OverreservedResources,
    ProjectQueueBacklog,
}

// ------------------------------------------------------------ environments

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentState {
    Starting,
    Ready,
    /// Finish requested or lease ended; cleanup is underway.
    Finishing,
    Ended,
    Quarantined,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentView {
    pub id: EnvironmentId,
    pub job_id: JobId,
    pub attempt_id: AttemptId,
    pub project_id: ProjectId,
    pub machine_id: MachineId,
    pub machine_name: String,
    /// The snapshot being served. Later edits never mutate it.
    pub snapshot_id: SnapshotId,
    pub state: EnvironmentState,
    pub endpoints: Vec<Endpoint>,
    pub lease: Lease,
    pub effective_deadline: UnixMillis,
    /// Still counted against the machine while the environment lives.
    pub reserved: ResourceVector,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_reason: Option<String>,
}

// ------------------------------------------------------------------- fleet

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveAttemptView {
    pub attempt_id: AttemptId,
    pub job_id: JobId,
    pub project_name: String,
    pub recipe: String,
    pub phase: JobPhase,
    pub reserved: ResourceVector,
    pub uncertain: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<UnixMillis>,
}

/// Learned load-adaptation state for a machine: rolling average live CPU
/// utilization and the controller's adaptive CPU ceiling scale derived from
/// recent responsiveness and clean runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdaptiveLoadView {
    /// Effective scheduling CPU scale in basis points (`4000..=10000`, where
    /// `10000` is 100% of the machine's normal capacity).
    pub cpu_scale_bps: u16,
    /// Rolling average total host CPU usage in milli-CPUs.
    pub avg_cpu_used_milli: u64,
    /// Rolling average total host CPU utilization percentage (`0..=100`).
    pub avg_cpu_percent: u8,
    /// Clean attempt completions counted toward the next scale recovery step.
    pub clean_runs: u32,
    /// Share of the machine's memory that work may reserve side by side, in
    /// basis points. Lowered when the machine had to pause an attempt that
    /// was within its own reservation. Earlier controllers omit it.
    #[serde(default = "full_scale")]
    pub memory_scale_bps: u16,
    /// Such incidents so far.
    #[serde(default)]
    pub evictions: u32,
    /// Cumulative unresponsiveness or overload distress events observed.
    pub distress_events: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_distress_at: Option<UnixMillis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_distress_reason: Option<String>,
}

fn full_scale() -> u16 {
    10_000
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineView {
    pub id: MachineId,
    pub name: String,
    pub lifecycle: MachineLifecycle,
    pub connected: bool,
    #[serde(default)]
    pub flags: Vec<AvailabilityFlag>,
    pub policy: MachinePolicy,
    pub inventory: Inventory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<Telemetry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<UnixMillis>,
    pub local_control: LocalControl,
    /// Static upper bound on managed work from policy and hardware.
    pub managed_ceiling: ResourceVector,
    /// What the worker's protection loop currently grants in total.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_budget: Option<ResourceVector>,
    /// Sum of held reservations, including uncertain and quarantined ones.
    pub reserved: ResourceVector,
    pub enforcement: EnforcementReport,
    #[serde(default)]
    pub attempts: Vec<ActiveAttemptView>,
    /// Learned load-adaptation state (rolling CPU average and adaptive cap).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adaptive: Option<AdaptiveLoadView>,
    /// Active reservations holding capacity on this machine for workloads outside Builderella.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_reservations: Vec<ExternalReservationView>,
    /// Sum of CPU, memory and disk withheld by active external reservations.
    #[serde(default, skip_serializing_if = "ResourceVector::is_zero")]
    pub external_reserved: ResourceVector,
    /// True when at least one active external reservation excludes all new Builderella work.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub external_exclusive: bool,
}

/// An active or released reservation holding part or all of a machine for
/// workloads running outside Builderella.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalReservationView {
    pub id: ReservationId,
    pub machine_id: MachineId,
    pub machine_name: String,
    pub owner_id: PrincipalId,
    pub owner_name: String,
    pub share: ReservationShare,
    /// True when this reservation withholds the entire machine from Builderella.
    pub exclusive: bool,
    /// Resolved CPU, memory and scratch disk withheld from Builderella.
    pub resources: ResourceVector,
    /// Short human description of the external workload.
    #[serde(default)]
    pub reason: String,
    pub created_at: UnixMillis,
    /// Automatic expiry timestamp. `None` means active until explicitly released (admin only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<UnixMillis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_at: Option<UnixMillis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateReservationRequest {
    pub share: ReservationShare,
    /// Duration from now in seconds. When omitted (and `indefinite` is false),
    /// defaults to 2 hours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u64>,
    /// Keep the reservation active until explicitly released (administrators only).
    #[serde(default)]
    pub indefinite: bool,
    #[serde(default)]
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenewReservationRequest {
    /// New lifetime from now in seconds. When omitted (and `indefinite` is false),
    /// defaults to 2 hours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u64>,
    /// Convert to an indefinite reservation (administrators only).
    #[serde(default)]
    pub indefinite: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListReservationsQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<MachineId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetOverview {
    pub fleet_id: FleetId,
    pub controller_version: String,
    pub controller_epoch: u64,
    pub server_time: UnixMillis,
    /// The controller is reconciling after a start and is not dispatching.
    pub reconciling: bool,
    pub machines: Vec<MachineView>,
    pub queued: u32,
    pub running: u32,
    pub environments: u32,
    /// Jobs that cannot make progress and machines out of contact. Earlier
    /// controllers omit it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Warning>,
    /// Fleet-wide optimization hints (such as project queue backlogs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optimization_hints: Vec<OptimizationHint>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateMachineRequest {
    /// Opt in to editing physical host membership. A legacy client replacing
    /// an unrelated policy cannot drop the shared reservation constraint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_physical_host: Option<bool>,
    /// Opt in to editing `policy.dedicated_to`. A legacy client replacing an
    /// unrelated policy field cannot drop dedication rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_dedicated_to: Option<bool>,
    /// Opt in to editing `policy.prefer_workloads`. A legacy client replacing
    /// an unrelated policy field cannot drop workload preference rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_prefer_workloads: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Replaces the policy; the controller assigns the new revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<MachinePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain: Option<bool>,
    /// Stop offering work and revoke the machine's credentials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retire: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueEntry {
    pub position: u32,
    pub waiting_ms: u64,
    pub job: JobView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectShare {
    pub project_id: ProjectId,
    pub name: String,
    pub weight: u32,
    pub queued: u32,
    pub running: u32,
    pub reserved: ResourceVector,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueView {
    pub entries: Vec<QueueEntry>,
    /// Why one session's thirty jobs are not monopolising the pool.
    pub shares: Vec<ProjectShare>,
    /// Queue-level optimization hints (such as superseded project backlogs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optimization_hints: Vec<OptimizationHint>,
}

// ------------------------------------------------------------------ events

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    Fleet,
    Machine,
    Project,
    Snapshot,
    Job,
    Attempt,
    Environment,
    Reservation,
    Cloud,
}

/// A durable state transition or important observation. Written in the same
/// transaction as the change it describes; a lost notification never loses
/// the transition, because clients can replay from a sequence number.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    pub seq: u64,
    pub at: UnixMillis,
    pub entity: EntityKind,
    pub entity_id: String,
    /// Dotted name, e.g. `job.queued`, `attempt.start_committed`,
    /// `machine.stale`, `environment.ready`.
    pub kind: String,
    /// The job this event concerns, when there is one, for filtering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<JobId>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub data: serde_json::Value,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_are_ordered_by_authority() {
        assert!(Role::Admin > Role::Developer);
        assert!(Role::Developer > Role::Viewer);
    }

    #[test]
    fn queries_serialize_without_absent_fields() {
        assert_eq!(serde_json::to_string(&WaitQuery::default()).unwrap(), "{}");
        let q: LogQuery = serde_json::from_str(r#"{"step":"build"}"#).unwrap();
        assert_eq!(q.step.as_deref(), Some("build"));
    }

    #[test]
    fn consistency_orders_by_strength() {
        use crate::snapshot::Consistency;
        assert!(Consistency::Coordinated > Consistency::BestEffort);
    }
}
