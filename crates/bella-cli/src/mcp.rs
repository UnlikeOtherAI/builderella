//! `bella mcp`: the MCP server of `bella-mcp` over standard input and
//! output, with the fleet operations implemented by the blocking client and
//! the same capture and submission path as `bella submit`.

use crate::cli::McpArgs;
use crate::ctx::Ctx;
use crate::error::{CliError, CliResult, Exit};
use crate::jobs::{download_artifact, newest_artifacts};
use crate::work::{self, WorkRequest};
use bella_client::{BlockingClient, Client};
use bella_core::api::{
    ArtifactView, EnvironmentView, ExplainResponse, FailureEvidence, FleetOverview, JobView,
    LogPage, LogQuery, PlanResponse, SessionInfo, WaitQuery, WaitResponse,
};
use bella_core::{ApiError, EnvironmentId, ErrorCode, JobId, SessionId};
use bella_mcp::{FleetOps, PlanArgs, ServerOptions, SubmitArgs, SubmitOutcome};
use bella_recipe::Overrides;
use bella_recipe::units::parse_duration_secs;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// [`FleetOps`] over the blocking client. Every call runs on the thread
/// the server gives it, none of which belongs to a Tokio runtime.
struct Fleet {
    client: BlockingClient,
}

fn request(
    workspace: PathBuf,
    recipe: Option<String>,
    command: Option<bella_core::job::CommandSpec>,
    overrides: Overrides,
    resources: Option<bella_core::resources::ResourceVector>,
) -> WorkRequest {
    WorkRequest {
        workspace,
        recipe,
        command,
        project: None,
        cache_context: None,
        overrides,
        resources,
    }
}

fn overrides(
    priority: Option<bella_core::job::Priority>,
    placement: Option<bella_core::platform::PlacementChoice>,
    env: std::collections::BTreeMap<String, String>,
    no_output_timeout_secs: Option<u64>,
) -> Overrides {
    Overrides {
        priority,
        placement,
        env,
        no_output_timeout_secs,
        ..Overrides::default()
    }
}

impl FleetOps for Fleet {
    fn plan(&self, req: PlanArgs) -> Result<PlanResponse, ApiError> {
        let request = request(
            req.workspace,
            req.recipe,
            req.command,
            overrides(
                req.priority,
                req.placement,
                req.env,
                req.no_output_timeout_secs,
            ),
            req.resources,
        );
        let result = work::plan(&self.client, &request)
            .map(|(_, response)| response)
            .map_err(work::WorkError::into_api_error);
        bella_store::shrink_pools();
        result
    }

    fn submit(&self, req: SubmitArgs) -> Result<SubmitOutcome, ApiError> {
        let mut request = request(
            req.workspace,
            req.recipe,
            req.command,
            overrides(
                req.priority,
                req.placement,
                req.env,
                req.no_output_timeout_secs,
            ),
            req.resources,
        );
        request.cache_context = req.cache_context;
        let result = work::submit(
            &self.client,
            &request,
            &req.idempotency_key,
            Some(req.session),
        )
        .map_err(work::WorkError::into_api_error);
        bella_store::shrink_pools();
        let submitted = result?;
        Ok(SubmitOutcome {
            source_snapshot_id: submitted.source_snapshot_id,
            job: submitted.job,
            snapshot_id: submitted.snapshot.id,
            consistency: submitted.capture.meta.consistency,
            excluded_secrets: submitted.capture.excluded_secrets,
            warnings: submitted.warnings,
        })
    }

    fn plan_build(
        &self,
        workspace: &Path,
        build: bella_mcp::BuildSelection,
    ) -> Result<Vec<bella_mcp::TaskPlan>, ApiError> {
        let result = work::plan_build(&self.client, workspace, &build)
            .map_err(work::WorkError::into_api_error);
        bella_store::shrink_pools();
        result
    }

    fn submit_build(
        &self,
        workspace: &Path,
        build: bella_mcp::BuildSelection,
        session: SessionInfo,
    ) -> Result<bella_mcp::BuildReceipt, ApiError> {
        let result = work::submit_build(&self.client, workspace, build, Some(session))
            .map_err(work::WorkError::into_api_error);
        bella_store::shrink_pools();
        result
    }

    fn job(&self, id: &JobId) -> Result<JobView, ApiError> {
        self.client.job(id).map_err(|e| e.into_api_error())
    }

    fn wait(&self, id: &JobId, query: WaitQuery) -> Result<WaitResponse, ApiError> {
        self.client
            .wait_job(id, &query)
            .map_err(|e| e.into_api_error())
    }

    fn wait_cancellable(
        &self,
        id: &JobId,
        query: WaitQuery,
        abandoned: &(dyn Fn() -> bool + Sync),
    ) -> Option<Result<Option<WaitResponse>, ApiError>> {
        Some(
            self.client
                .wait_job_cancellable(id, &query, abandoned)
                .map_err(|e| e.into_api_error()),
        )
    }

    fn logs(&self, id: &JobId, query: LogQuery) -> Result<LogPage, ApiError> {
        self.client
            .job_logs(id, &query)
            .map_err(|e| e.into_api_error())
    }

    fn evidence(&self, id: &JobId) -> Result<FailureEvidence, ApiError> {
        self.client.job_evidence(id).map_err(|e| e.into_api_error())
    }

    fn cancel(
        &self,
        id: &JobId,
        guard: &bella_core::api::SessionCancellation,
    ) -> Result<JobView, ApiError> {
        let version = self.client.version().map_err(|e| e.into_api_error())?;
        if version["component_builds_v1"].as_bool() != Some(true) {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                "upgrade the controller to use component builds, result reuse and ownership-checked agent cancellation",
            ));
        }
        if guard.build_key.is_some() && version["distributed_builds_v1"] != true {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                "upgrade the controller before detaching a subscription",
            ));
        }
        self.client
            .cancel_session_job(id, guard)
            .map_err(|e| e.into_api_error())
    }

    fn artifacts(&self, id: &JobId) -> Result<Vec<ArtifactView>, ApiError> {
        self.client
            .job_artifacts(id)
            .map_err(|e| e.into_api_error())
    }

    fn fetch_artifact(&self, id: &JobId, path: &str, dest: &Path) -> Result<PathBuf, ApiError> {
        let job = self.client.job(id).map_err(|e| e.into_api_error())?;
        let listed = self
            .client
            .job_artifacts(id)
            .map_err(|e| e.into_api_error())?;
        let artifact = newest_artifacts(&job, listed)
            .into_iter()
            .find(|artifact| artifact.path == path)
            .ok_or_else(|| {
                ApiError::new(
                    ErrorCode::NotFound,
                    format!("job {id} has no artifact `{path}`"),
                )
            })?;
        let result =
            download_artifact(&self.client, dest, &artifact).map_err(|(exists, message)| {
                let code = if exists {
                    ErrorCode::Conflict
                } else {
                    ErrorCode::Internal
                };
                ApiError::new(code, message)
            });
        bella_store::shrink_pools();
        result
    }

    fn fetch_artifact_view(
        &self,
        _id: &JobId,
        artifact: &ArtifactView,
        dest: &Path,
    ) -> Result<PathBuf, ApiError> {
        let result =
            download_artifact(&self.client, dest, artifact).map_err(|(exists, message)| {
                let code = if exists {
                    ErrorCode::Conflict
                } else {
                    ErrorCode::Internal
                };
                ApiError::new(code, message)
            });
        bella_store::shrink_pools();
        result
    }

    fn environment(&self, id: &EnvironmentId) -> Result<EnvironmentView, ApiError> {
        self.client.environment(id).map_err(|e| e.into_api_error())
    }

    fn renew_environment(&self, id: &EnvironmentId) -> Result<EnvironmentView, ApiError> {
        self.client
            .renew_environment(id)
            .map_err(|e| e.into_api_error())
    }

    fn finish_environment(&self, id: &EnvironmentId) -> Result<EnvironmentView, ApiError> {
        self.client
            .finish_environment(id)
            .map_err(|e| e.into_api_error())
    }

    fn explain(&self, id: &JobId) -> Result<ExplainResponse, ApiError> {
        self.client.explain_job(id).map_err(|e| e.into_api_error())
    }

    fn reports(&self) -> Result<bella_core::api::FleetReports, ApiError> {
        self.client.reports().map_err(|e| e.into_api_error())
    }

    fn fleet(&self) -> Result<FleetOverview, ApiError> {
        self.client.fleet().map_err(|e| e.into_api_error())
    }
}

pub fn run(ctx: &Ctx, args: &McpArgs) -> CliResult<Exit> {
    let credentials = ctx.credentials()?;
    let roots = if args.roots.is_empty() {
        vec![std::env::current_dir().map_err(|error| {
            CliError::local(format!("cannot read the current directory: {error}"))
        })?]
    } else {
        args.roots.clone()
    };
    let session = crate::session::of_thread("mcp").unwrap_or_else(|| SessionInfo {
        id: SessionId::generate(),
        label: None,
        agent: Some("mcp".into()),
        origin_machine: Some(crate::ctx::hostname()),
        thread_ref: None,
    });
    let client = BlockingClient::from_client(
        Client::from_credentials(&credentials)?.for_session(&session.id),
    )?;
    let mut options = ServerOptions::new(roots, session);
    options.dashboard_url = Some(credentials.url.to_string());
    if let Some(text) = &args.max_wait {
        let secs = parse_duration_secs(text)
            .map_err(|error| CliError::local(format!("--max-wait: {error}")))?;
        options.max_wait = Duration::from_secs(secs.max(1));
    }
    tracing::info!("serving MCP on standard input and output");
    bella_mcp::serve(
        BufReader::new(std::io::stdin()),
        std::io::stdout(),
        Arc::new(Fleet { client }),
        options,
    )
    .map_err(|error| CliError::local(format!("reading standard input failed: {error}")))?;
    Ok(Exit::Success)
}

/// Keep registration with the host CLI. Neither the credential nor an
/// environment dump belongs in a command line, client file or diagnostic.
pub fn setup(ctx: &Ctx, agent: crate::cli::Agent, dir: &Path, dry_run: bool) -> CliResult<Exit> {
    use crate::cli::Agent;
    use std::process::Command;

    let root = std::fs::canonicalize(dir)
        .map_err(|e| CliError::local(format!("cannot open project directory: {e}")))?;
    if !root.is_dir() || root.parent().is_none() {
        return Err(CliError::local("choose a specific project directory"));
    }
    if ctx.credentials.is_some() && !dry_run {
        return Err(CliError::local(
            "agent setup uses the default Bella login. Configure custom credentials in the agent's own environment.",
        ));
    }
    let exe = std::env::current_exe().map_err(|e| CliError::local(e.to_string()))?;
    let text = |p: &Path| {
        p.to_str()
            .map(str::to_owned)
            .ok_or_else(|| CliError::local("agent registration needs UTF-8 paths"))
    };
    let (program, mut args) = match agent {
        Agent::Claude => (
            "claude",
            vec![
                "mcp",
                "add",
                "--transport",
                "stdio",
                "--scope",
                "local",
                "bella",
                "--",
            ],
        ),
        Agent::Codex => ("codex", vec!["mcp", "add", "bella", "--"]),
    };
    let (exe, project) = (text(&exe)?, text(&root)?);
    args.extend([exe.as_str(), "mcp", "--root", project.as_str()]);
    if dry_run {
        ctx.out
            .print_json(&serde_json::json!({"program":program,"args":args,"directory":root}));
        return Ok(Exit::Success);
    }
    ctx.blocking()?.whoami()?;
    let invoke = |argv: &[&str]| {
        Command::new(program)
            .current_dir(&root)
            .args(argv)
            .output()
            .map_err(|e| CliError::local(format!("cannot run {program}: {e}")))
    };
    // Codex 'add' can replace an existing registration. Check only the
    // names and never include this response in the CLI's output.
    if matches!(agent, Agent::Codex) {
        let list = invoke(&["mcp", "list", "--json"])?;
        let existing = serde_json::from_slice::<Vec<serde_json::Value>>(&list.stdout)
            .ok()
            .filter(|items| list.status.success() && items.iter().all(|v| v["name"].is_string()))
            .ok_or_else(|| {
                CliError::local("cannot check existing Codex servers. No settings changed.")
            })?;
        if existing.iter().any(|item| item["name"] == "bella") {
            return Err(CliError::local(
                "Codex already has a bella server. Review it with codex mcp get bella.",
            ));
        }
    } else if invoke(&["mcp", "get", "bella"])?.status.success() {
        return Err(CliError::local(
            "Claude Code already has a bella server. Review it with claude mcp get bella.",
        ));
    }
    if !invoke(&args)?.status.success() {
        return Err(CliError::local(format!(
            "{program} refused registration. Inspect existing servers or use --dry-run to review the arguments."
        )));
    }
    ctx.out
        .emit(&serde_json::json!({"agent":program,"root":root}), || {
            format!("Registered bella with {program} for {}", root.display())
        });
    Ok(Exit::Success)
}
