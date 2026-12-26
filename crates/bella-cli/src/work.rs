//! Turning a working tree and a recipe (or a bare command) into a job:
//! recipe resolution, capture, upload, snapshot registration and the
//! idempotent submission. `bella submit`, `bella plan` and the MCP bridge
//! all go through here.
//!
//! Capture writes into a local spool store first, then asks the controller
//! which objects it lacks and uploads only those. An interrupted upload
//! therefore resumes on the next attempt: the controller keeps what arrived,
//! the next capture of the same tree has the same digests, and only the rest
//! is sent.

use bella_capture::{CapturePolicy, CaptureResult, RootSpec};
use bella_client::{BlockingClient, ClientError};
use bella_core::api::{
    JobView, PlanRequest, PlanResponse, ProjectPolicy, RegisterSnapshotRequest, SessionInfo,
    SnapshotView, SubmitJobRequest,
};
use bella_core::job::{CommandSpec, JobSpec};
use bella_core::platform::Platform;
use bella_core::resources::ResourceVector;
use bella_core::snapshot::Entry;
use bella_core::{ApiError, Digest, ErrorCode};
use bella_recipe::{Issue, LoadError, Overrides, PolicyLimits, RecipeFile};
use std::path::{Path, PathBuf};

/// Reservation of a bare command when the caller names none.
pub const DEFAULT_AD_HOC_CPU_MILLI: u64 = 1000;
pub const DEFAULT_AD_HOC_MEMORY: u64 = 1 << 30;

/// What to run, from where.
#[derive(Clone, Debug, Default)]
pub struct WorkRequest {
    /// The directory the work is for. The recipe file is looked for here and
    /// above.
    pub workspace: PathBuf,
    pub recipe: Option<String>,
    pub command: Option<CommandSpec>,
    pub project: Option<String>,
    pub overrides: Overrides,
    /// Reservation of a bare command. Dimensions left at zero take the
    /// default.
    pub resources: Option<ResourceVector>,
    pub cache_context: Option<String>,
}

/// Why preparing or submitting work failed.
#[derive(Debug)]
pub enum WorkError {
    /// Something about the request or the local tree.
    Local(String),
    /// The recipe file or the resolution has errors.
    Recipe {
        file: Option<PathBuf>,
        issues: Vec<Issue>,
    },
    /// The controller refused or could not be reached.
    Client(ClientError),
}

impl From<ClientError> for WorkError {
    fn from(error: ClientError) -> Self {
        WorkError::Client(error)
    }
}

impl WorkError {
    /// Human text: recipe problems one per line, with the file's name in
    /// front of each position.
    pub fn describe(&self) -> String {
        match self {
            WorkError::Local(message) => message.clone(),
            WorkError::Client(error) => error.to_string(),
            WorkError::Recipe { file, issues } => {
                let prefix = file
                    .as_ref()
                    .map(|file| format!("{}: ", file.display()))
                    .unwrap_or_default();
                let mut lines = vec!["the job cannot be built from this recipe:".to_string()];
                lines.extend(issues.iter().map(|issue| format!("{prefix}{issue}")));
                lines.join("\n")
            }
        }
    }

    /// The REST error shape, for the MCP tools.
    pub fn into_api_error(self) -> ApiError {
        match self {
            WorkError::Client(error) => error.into_api_error(),
            other => ApiError::new(ErrorCode::BadRequest, other.describe()),
        }
    }
}

/// A resolved job, not yet captured.
#[derive(Clone)]
pub struct Prepared {
    pub project: String,
    pub spec: JobSpec,
    /// Recipe warnings, formatted with their positions.
    pub warnings: Vec<String>,
    pub recipe_file: Option<PathBuf>,
    config_digest: Option<Digest>,
    roots: Vec<RootSpec>,
    pub inputs: Vec<String>,
    pub shared_inputs: Vec<String>,
    pub capture_policy: CapturePolicy,
}

/// A job that exists on the controller.
pub struct Submitted {
    pub job: JobView,
    pub snapshot: SnapshotView,
    pub source_snapshot_id: bella_core::SnapshotId,
    pub capture: CaptureResult,
    pub uploaded_objects: u64,
    pub uploaded_bytes: u64,
    pub warnings: Vec<String>,
    /// The policy the capture ran with, for reporting what it left out.
    pub capture_policy: CapturePolicy,
}

fn origin_platform() -> Result<Platform, WorkError> {
    Platform::current().ok_or_else(|| {
        WorkError::Local("this operating system or architecture is not a supported platform".into())
    })
}

fn load_recipe_file(workspace: &Path) -> Result<Option<(PathBuf, RecipeFile)>, WorkError> {
    let Some(path) = bella_recipe::find_recipe_file(workspace) else {
        return Ok(None);
    };
    match bella_recipe::load(&path) {
        Ok(file) => Ok(Some((path, file))),
        Err(LoadError::Invalid { path, issues }) => Err(WorkError::Recipe {
            file: Some(path),
            issues,
        }),
        Err(error) => Err(WorkError::Local(format!(
            "{error}: {}",
            std::error::Error::source(&error)
                .map(ToString::to_string)
                .unwrap_or_default()
        ))),
    }
}

/// Resolve the recipe or command against the project's policy. Reads the
/// recipe file and asks the controller for the project's policy; uploads
pub(crate) struct PrepareCache {
    workspace: PathBuf,
    found: Option<(PathBuf, bella_recipe::RecipeFile)>,
    projects: Vec<bella_core::api::ProjectView>,
}

impl PrepareCache {
    pub(crate) fn load(client: &BlockingClient, workspace: &Path) -> Result<Self, WorkError> {
        let workspace = std::path::absolute(workspace).map_err(|error| {
            WorkError::Local(format!(
                "cannot use {} as the workspace: {error}",
                workspace.display()
            ))
        })?;
        if !workspace.is_dir() {
            return Err(WorkError::Local(format!(
                "{} is not a directory",
                workspace.display()
            )));
        }
        let found = load_recipe_file(&workspace)?;
        let projects = client.projects()?;
        Ok(Self {
            workspace,
            found,
            projects,
        })
    }

    pub(crate) fn project_policy(&self, project: &str) -> ProjectPolicy {
        self.projects
            .iter()
            .find(|view| view.name == project)
            .map(|view| view.policy.clone())
            .unwrap_or_else(ProjectPolicy::default)
    }
}

/// nothing.
pub fn prepare(client: &BlockingClient, request: &WorkRequest) -> Result<Prepared, WorkError> {
    let cache = PrepareCache::load(client, &request.workspace)?;
    prepare_with_cache(&cache, request)
}

pub(crate) fn prepare_with_cache(
    cache: &PrepareCache,
    request: &WorkRequest,
) -> Result<Prepared, WorkError> {
    let workspace = &cache.workspace;
    let found = &cache.found;

    let recipe = match (&request.recipe, &request.command, &found) {
        (Some(_), Some(_), _) => {
            return Err(WorkError::Local(
                "give either a recipe name or a command after `--`, not both".into(),
            ));
        }
        (Some(name), None, None) => {
            return Err(WorkError::Local(format!(
                "no {} in {} or any directory above it, so there is no recipe `{name}`",
                bella_recipe::RECIPE_FILE_NAME,
                workspace.display()
            )));
        }
        (Some(name), None, Some(_)) => Some(name.clone()),
        (None, Some(_), _) => None,
        (None, None, None) => {
            return Err(WorkError::Local(format!(
                "no {} in {} or above; name a command after `--` to run one without a recipe",
                bella_recipe::RECIPE_FILE_NAME,
                workspace.display()
            )));
        }
        (None, None, Some((path, file))) => {
            let names: Vec<&str> = file.recipe_names().collect();
            match names.as_slice() {
                [only] => Some((*only).to_string()),
                [] => {
                    return Err(WorkError::Local(format!(
                        "{} defines no recipes; name a command after `--` instead",
                        path.display()
                    )));
                }
                several => {
                    return Err(WorkError::Local(format!(
                        "{} defines several recipes ({}); name one",
                        path.display(),
                        several.join(", ")
                    )));
                }
            }
        }
    };

    let project = match (&request.project, &found) {
        (Some(project), _) => project.clone(),
        (None, Some((_, file))) => file.project.name.clone(),
        (None, None) => workspace
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string)
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| {
                WorkError::Local(
                    "cannot name the project after this directory; pass --project".into(),
                )
            })?,
    };

    let policy = cache.project_policy(&project);
    let limits = PolicyLimits::for_project(&policy);

    let recipe_file = found.as_ref().map(|(path, _)| path.clone());
    let resolved = match (&recipe, &request.command) {
        (Some(name), _) => {
            if request.resources.is_some() {
                return Err(WorkError::Local(format!(
                    "the reservation of recipe `{name}` cannot be overridden per job; change \
                     the recipe, or run a command instead of a recipe to choose cpu and memory"
                )));
            }
            let Some((_, file)) = &found else {
                return Err(WorkError::Local("no recipe file".into()));
            };
            bella_recipe::resolve(file, name, &request.overrides, &limits)
        }
        (None, Some(command)) => {
            let mut resources = request.resources.clone().unwrap_or_default();
            if resources.cpu_milli == 0 {
                resources.cpu_milli = DEFAULT_AD_HOC_CPU_MILLI;
            }
            if resources.memory_bytes == 0 {
                resources.memory_bytes = DEFAULT_AD_HOC_MEMORY;
            }
            bella_recipe::ad_hoc(command.clone(), resources, &request.overrides, &limits)
        }
        (None, None) => return Err(WorkError::Local("nothing to run".into())),
    };
    let resolved = resolved.map_err(|issues| WorkError::Recipe {
        file: recipe.as_ref().and(recipe_file.clone()),
        issues,
    })?;

    let prefix = recipe_file
        .as_ref()
        .map(|file| format!("{}: ", file.display()))
        .unwrap_or_default();
    let mut warnings: Vec<String> = resolved
        .warnings
        .iter()
        .map(|issue| format!("{prefix}{issue}"))
        .collect();
    if let Some((_, file)) = &found {
        for issue in &file.warnings {
            let text = format!("{prefix}{issue}");
            if !warnings.contains(&text) {
                warnings.push(text);
            }
        }
    }

    // The snapshot is of the project: the recipe file's directory when there
    // is one, otherwise the workspace itself.
    let base = recipe_file
        .as_ref()
        .and_then(|file| file.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| workspace.clone());
    let mut roots = vec![RootSpec::single(base.clone())];
    let mut capture_policy = CapturePolicy::default();
    if let Some((_, file)) = &found {
        let capture = &file.capture;
        for (mount, dir) in &capture.roots {
            roots.push(RootSpec::mounted(base.join(dir), mount.clone()));
        }
        capture_policy
            .exclude
            .extend(capture.exclude.iter().cloned());
        capture_policy
            .include_ignored
            .extend(capture.include_ignored.iter().cloned());
        capture_policy
            .secret_patterns
            .extend(capture.secrets.iter().cloned());
        capture_policy
            .allow_secrets
            .extend(capture.allow_secrets.iter().cloned());
    }

    let inputs = found
        .as_ref()
        .and_then(|(_, file)| file.recipes.get(&resolved.spec.recipe))
        .map(|recipe| recipe.inputs.clone())
        .unwrap_or_default();
    let shared_inputs = found
        .as_ref()
        .map(|(_, file)| crate::components::shared_inputs(&inputs, file, &resolved.spec.recipe))
        .unwrap_or_default();
    Ok(Prepared {
        config_digest: found.as_ref().map(|(_, f)| f.source_digest.clone()),
        shared_inputs,
        inputs,
        project,
        spec: resolved.spec,
        warnings,
        recipe_file,
        roots,
        capture_policy,
    })
}

/// Ask the controller where the work could run. Nothing is captured.
pub fn plan(
    client: &BlockingClient,
    request: &WorkRequest,
) -> Result<(Prepared, PlanResponse), WorkError> {
    let prepared = prepare(client, request)?;
    let mut response = client.plan(&PlanRequest {
        project: prepared.project.clone(),
        spec: prepared.spec.clone(),
        origin_platform: origin_platform()?,
    })?;
    response.advice.extend(crate::components::related(
        client,
        &prepared.project,
        &prepared.spec,
        None,
        None,
    ));
    if !prepared.inputs.is_empty() {
        response.advice.insert(0, format!("Component inputs: {}. A change to any captured input invalidates this component snapshot.", prepared.inputs.join(", ")));
    }
    if !prepared.shared_inputs.is_empty() {
        response.advice.push(format!(
            "Shared component inputs: {}",
            prepared.shared_inputs.join(", ")
        ));
    }
    Ok((prepared, response))
}

/// Prepare, capture, upload, register and submit. Returns once the job
/// exists; it does not wait for it.
///
/// Must be called from a plain thread (not one of a Tokio runtime): the
/// object store blocks its caller.
pub fn submit(
    client: &BlockingClient,
    request: &WorkRequest,
    idempotency_key: &str,
    session: Option<SessionInfo>,
) -> Result<Submitted, WorkError> {
    let prepared = prepare(client, request)?;
    if request.cache_context.is_some() {
        require_component_support(client)?;
    }
    let pinned = capture(&prepared)?;
    let full_snapshot = pinned.source.snapshot_id.clone();
    let mut captured = pinned.source;
    scope(&mut captured, &prepared.inputs)?;
    publish(
        client,
        prepared,
        Submission {
            build: None,
            cache_context: request.cache_context.clone(),
            key: idempotency_key,
            session,
            source: full_snapshot,
            already_uploaded: false,
        },
        &pinned.local,
        captured,
    )
}

struct PinnedCapture {
    source: CaptureResult,
    local: bella_store::FsStore,
    _spool: Option<tempfile::TempDir>,
}

/// Persistent local directory for accelerating repeated captures on this host.
/// Stores local content-addressed objects (avoiding rewriting tens of thousands
/// of temp files on every submit) and the stat-to-digest cache.
fn persistent_capture_cache_dir() -> Option<PathBuf> {
    if std::env::var_os("BELLA_DISABLE_CAPTURE_CACHE")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        return None;
    }
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join(".cache")));
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME").map(|p| PathBuf::from(p).join("Library").join("Caches"));
    #[cfg(all(unix, not(target_os = "macos")))]
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache")));
    #[cfg(not(any(unix, windows)))]
    let base: Option<PathBuf> = None;

    base.map(|dir| dir.join("builderella").join("capture-cache"))
}

fn maybe_gc_capture_cache(cache_root: &Path, store: &bella_store::FsStore) {
    let stamp = cache_root.join("last-gc");
    let due = std::fs::metadata(&stamp)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_none_or(|age| age >= std::time::Duration::from_secs(24 * 60 * 60));
    if !due {
        return;
    }
    let _ = std::fs::write(&stamp, b"");
    let _ = store.gc(
        &|_| false,
        std::time::Duration::from_secs(14 * 24 * 60 * 60),
    );
}

fn capture(prepared: &Prepared) -> Result<PinnedCapture, WorkError> {
    // Flushing every captured file made submits of large trees take an hour on Windows;
    // objects are content-addressed and re-verified on upload.
    let options = bella_store::StoreOptions {
        durable: false,
        ..bella_store::StoreOptions::default()
    };
    if let Some(cache_root) = persistent_capture_cache_dir()
        && let Ok(local) =
            bella_store::FsStore::open_with(cache_root.join("objects"), options.clone())
    {
        // Partition the stat cache per workspace root set so small repos never
        // load 100k+ entries from unrelated monorepos into memory.
        let mut root_key = String::new();
        for root in &prepared.roots {
            root_key.push_str(&root.mount);
            root_key.push('\0');
            root_key.push_str(&root.path.to_string_lossy());
            root_key.push('\0');
        }
        let root_hash = Digest::of_bytes(root_key.as_bytes());
        let stat_path = cache_root.join(format!("stat-cache-{}.tsv", &root_hash.as_str()[..16]));
        let captured = bella_capture::capture_with_stat_cache(
            &prepared.roots,
            &prepared.capture_policy,
            &local,
            None,
            Some(&stat_path),
        )
        .map_err(|error| WorkError::Local(format!("capture failed: {error}")))?;
        maybe_gc_capture_cache(&cache_root, &local);
        return Ok(PinnedCapture {
            source: captured,
            local,
            _spool: None,
        });
    }

    let spool = tempfile::Builder::new()
        .prefix("bella-capture-")
        .tempdir()
        .map_err(|error| WorkError::Local(format!("cannot create a capture spool: {error}")))?;
    let local = bella_store::FsStore::open_with(spool.path().join("objects"), options)
        .map_err(|error| WorkError::Local(format!("cannot open the capture spool: {error}")))?;
    let captured = bella_capture::capture(&prepared.roots, &prepared.capture_policy, &local, None)
        .map_err(|error| WorkError::Local(format!("capture failed: {error}")))?;

    Ok(PinnedCapture {
        source: captured,
        local,
        _spool: Some(spool),
    })
}

const UPLOAD_CONCURRENCY: usize = 16;

fn scope(captured: &mut CaptureResult, inputs: &[String]) -> Result<(), WorkError> {
    if !inputs.is_empty() {
        crate::components::scope(&mut captured.manifest, inputs)?;
        refresh_scoped_metadata(captured, inputs);
    }
    Ok(())
}

/// Build a scoped `CaptureResult` directly from `&CaptureResult` without
/// cloning non-matching entries of the full repository manifest.
fn scope_from_capture(
    source: &CaptureResult,
    inputs: &[String],
) -> Result<CaptureResult, WorkError> {
    if inputs.is_empty() {
        return Ok(source.clone());
    }
    let manifest = crate::components::scope_from(&source.manifest, inputs)?;
    let mut scoped = CaptureResult {
        snapshot_id: manifest.id(),
        manifest,
        meta: source.meta.clone(),
        stats: source.stats,
        excluded_secrets: source.excluded_secrets.clone(),
        warnings: source.warnings.clone(),
    };
    refresh_scoped_metadata(&mut scoped, inputs);
    Ok(scoped)
}

fn refresh_scoped_metadata(captured: &mut CaptureResult, inputs: &[String]) {
    captured.snapshot_id = captured.manifest.id();
    captured
        .meta
        .roots
        .retain(|r| captured.manifest.roots.iter().any(|s| s.mount == r.mount));
    // A subset of a Windows-compatible, collision-free manifest is guaranteed
    // to remain Windows-compatible and collision-free; only re-scan when the
    // superset had a finding.
    let recheck_windows = captured.meta.windows_incompatible.is_some();
    let recheck_collisions = captured.meta.case_sensitive_only;
    let mut windows_incompatible = None;
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut symlinks = 0u64;
    let mut has_only_dot = true;
    for root in &captured.manifest.roots {
        if root.mount != "." {
            has_only_dot = false;
        }
        for entry in &root.entries {
            match entry {
                Entry::File { size, .. } => {
                    files += 1;
                    bytes += *size;
                }
                Entry::Symlink { .. } => {
                    symlinks += 1;
                }
                Entry::Dir { .. } => {}
            }
            if recheck_windows && windows_incompatible.is_none() {
                if root.mount == "." {
                    windows_incompatible =
                        bella_core::snapshot::windows_incompatibility(entry.path());
                } else {
                    let full = format!("{}/{}", root.mount, entry.path());
                    windows_incompatible = bella_core::snapshot::windows_incompatibility(&full);
                }
            }
        }
    }
    captured.meta.windows_incompatible = windows_incompatible;
    captured.meta.case_sensitive_only = if !recheck_collisions {
        false
    } else if has_only_dot {
        !bella_core::snapshot::find_collisions(
            captured
                .manifest
                .roots
                .iter()
                .flat_map(|r| r.entries.iter().map(Entry::path)),
        )
        .is_empty()
    } else {
        let paths: Vec<String> = captured
            .manifest
            .roots
            .iter()
            .flat_map(|root| {
                root.entries.iter().map(|entry| {
                    if root.mount == "." {
                        entry.path().to_owned()
                    } else {
                        format!("{}/{}", root.mount, entry.path())
                    }
                })
            })
            .collect();
        !bella_core::snapshot::find_collisions(paths.iter().map(String::as_str)).is_empty()
    };
    captured.stats.files = files;
    captured.stats.bytes = bytes;
    captured.stats.symlinks = symlinks;
    captured.meta.has_symlinks = symlinks > 0;
    let matcher = crate::components::InputMatcher::new(inputs);
    captured
        .excluded_secrets
        .retain(|path| matcher.matches(path));
}

struct Submission<'a> {
    cache_context: Option<String>,
    build: Option<bella_core::api::BuildClaim>,
    key: &'a str,
    session: Option<SessionInfo>,
    source: bella_core::SnapshotId,
    /// When `true`, objects for this component were already uploaded in a
    /// combined batch across the build selection.
    already_uploaded: bool,
}

fn collect_digests<'a>(
    manifest: &'a bella_core::snapshot::Manifest,
    out: &mut Vec<Digest>,
    seen: &mut std::collections::HashSet<&'a Digest>,
) {
    for root in &manifest.roots {
        for entry in &root.entries {
            if let Entry::File { digest, .. } = entry
                && seen.insert(digest)
            {
                out.push(digest.clone());
            }
        }
    }
}

fn publish(
    client: &BlockingClient,
    prepared: Prepared,
    submission: Submission<'_>,
    local: &bella_store::FsStore,
    mut captured: CaptureResult,
) -> Result<Submitted, WorkError> {
    let full_snapshot = submission.source;
    let origin = origin_platform()?;
    let (uploaded_objects, uploaded_bytes) = if submission.already_uploaded {
        (0, 0)
    } else {
        let mut digests = Vec::new();
        let mut seen = std::collections::HashSet::new();
        collect_digests(&captured.manifest, &mut digests, &mut seen);
        let remote = client.object_store();
        let missing = remote.missing(&digests).map_err(store_error)?;
        let bytes = remote
            .put_compressed_batch(&missing, UPLOAD_CONCURRENCY, |digest| {
                local.open_compressed(digest)
            })
            .map_err(store_error)?;
        (missing.len() as u64, bytes)
    };
    tracing::info!(
        files = captured.stats.files,
        bytes = captured.stats.bytes,
        uploaded = uploaded_objects,
        uploaded_bytes,
        "snapshot captured and uploaded"
    );

    let manifest = std::mem::replace(
        &mut captured.manifest,
        bella_core::snapshot::Manifest::new(Vec::new()),
    );
    let register_req = RegisterSnapshotRequest {
        project: prepared.project.clone(),
        manifest,
        meta: captured.meta.clone(),
    };
    let snapshot = client.register_snapshot(&register_req)?;
    captured.manifest = register_req.manifest;
    let job = client.submit_job(
        &SubmitJobRequest {
            build: submission.build,
            cache_context: submission.cache_context,
            project: prepared.project.clone(),
            snapshot_id: snapshot.id.clone(),
            spec: prepared.spec.clone(),
            origin_platform: origin,
            session: submission.session.clone(),
        },
        submission.key,
    )?;
    let mut warnings = prepared.warnings;
    if !prepared.inputs.is_empty() {
        warnings.push(format!("Component {} uses {} declared inputs ({} entries with file content); full source capture {}, component snapshot {}.", prepared.spec.recipe, prepared.inputs.len(), captured.stats.files, full_snapshot, captured.snapshot_id));
    }
    if job.is_settled() {
        warnings.push(format!(
            "Existing terminal job {} returned; inspect its recorded outcome and artifacts.",
            job.id
        ));
    }
    warnings.extend(crate::components::related(
        client,
        &prepared.project,
        &prepared.spec,
        Some(&job),
        submission.session.as_ref(),
    ));
    warnings.extend(job.dependency_warnings.iter().map(|warning| {
        format!(
            "{} skipped: {}. Bella keeps this job on its eligible hosts.",
            warning.machine, warning.message
        )
    }));
    warnings.extend(job.warnings.iter().map(bella_core::api::Warning::line));
    warnings.extend(
        job.optimization_hints
            .iter()
            .map(|h| format!("optimize: {}", h.line())),
    );
    warnings.extend(
        captured
            .warnings
            .iter()
            .map(|warning| format!("warning: capture: {warning}")),
    );
    Ok(Submitted {
        job,
        snapshot,
        source_snapshot_id: full_snapshot,
        uploaded_objects,
        uploaded_bytes,
        capture: captured,
        warnings,
        capture_policy: prepared.capture_policy,
    })
}

pub(super) fn require_component_support(client: &BlockingClient) -> Result<(), WorkError> {
    if client.version()?["component_builds_v1"].as_bool() != Some(true) {
        return Err(WorkError::Local("upgrade the controller to use component builds, result reuse and ownership-checked agent cancellation".into()));
    }
    Ok(())
}

fn validate_key(build: &bella_mcp::BuildSelection) -> Result<(), WorkError> {
    if !(8..=128).contains(&build.build_key.len())
        || !build
            .build_key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".:_-".contains(&b))
    {
        return Err(WorkError::Local(
            "build_key requires 8 to 128 letters, digits or .:_-".into(),
        ));
    }
    Ok(())
}

pub fn plan_build(
    client: &BlockingClient,
    workspace: &Path,
    build: &bella_mcp::BuildSelection,
) -> Result<Vec<bella_mcp::TaskPlan>, WorkError> {
    validate_key(build)?;
    let units = crate::distribute::units(client, workspace, build)?;
    let features = client.version()?;
    let mut plans = Vec::new();
    for unit in units {
        let prepared = unit.prepared;
        let mut plan = client.plan(&PlanRequest {
            project: prepared.project,
            spec: prepared.spec.clone(),
            origin_platform: origin_platform()?,
        })?;
        if features["component_builds_v1"] != true
            || ((unit.share || !unit.imports.is_empty())
                && features["distributed_builds_v1"] != true)
        {
            plan.feasible = false;
            plan.issues
                .push("Upgrade the controller to support this build selection.".into());
        }
        plan.advice.extend(prepared.warnings);
        if plan.placements.iter().any(|p| {
            p.blocker
                .as_ref()
                .is_some_and(|b| b.code == bella_core::job::QueueReasonCode::MissingCapability)
        }) {
            plan.advice.push("Check the named worker's service account PATH and required versions. Install missing tools there and refresh its inventory. Keep the capability requirements in place.".into());
        }
        plans.push(bella_mcp::TaskPlan {
            name: prepared.spec.recipe,
            requires: prepared.spec.compatibility.requires,
            reservation: prepared.spec.envelope.peak,
            imports: unit.imports,
            plan,
        });
    }
    Ok(plans)
}

/// Validate every component before queueing the first. All components use the same local spool.
pub fn submit_build(
    client: &BlockingClient,
    workspace: &Path,
    build: bella_mcp::BuildSelection,
    session: Option<SessionInfo>,
) -> Result<bella_mcp::BuildReceipt, WorkError> {
    validate_key(&build)?;
    require_component_support(client)?;
    let selection_bytes =
        serde_json::to_vec(&build).map_err(|e| WorkError::Local(e.to_string()))?;
    let jobs = crate::distribute::units(client, workspace, &build)?;
    if jobs.iter().any(|j| j.share || !j.imports.is_empty())
        && client.version()?["distributed_builds_v1"].as_bool() != Some(true)
    {
        return Err(WorkError::Local(
            "upgrade the controller before using artifact imports or in-flight sharing".into(),
        ));
    }
    let first = &jobs[0].prepared;
    if jobs.iter().any(|unit| {
        let p = &unit.prepared;
        p.roots != first.roots
            || p.capture_policy != first.capture_policy
            || p.project != first.project
            || p.recipe_file != first.recipe_file
            || p.config_digest != first.config_digest
    }) {
        return Err(WorkError::Local(
            "component configuration changed during planning; retry from the intended revision"
                .into(),
        ));
    }
    let pinned = capture(first)?;
    let config_entry = pinned
        .source
        .manifest
        .roots
        .iter()
        .filter(|r| r.mount == ".")
        .flat_map(|r| &r.entries)
        .find_map(|e| match e {
            Entry::File { path, digest, .. } if path == bella_recipe::RECIPE_FILE_NAME => {
                Some(digest)
            }
            _ => None,
        });
    if config_entry != first.config_digest.as_ref() {
        return Err(WorkError::Local(
            "build selection needs the same captured builderella.toml used to resolve its recipes"
                .into(),
        ));
    }
    let source = pinned.source.snapshot_id.clone();
    let digest =
        Digest::of_bytes(format!("{}:{}", source, Digest::of_bytes(&selection_bytes)).as_bytes());
    let claim = bella_core::api::BuildClaim {
        share: false,
        imports: Vec::new(),
        key: build.build_key.clone(),
        digest,
    };
    let mut receipt = bella_mcp::BuildReceipt {
        source_snapshot_id: source.clone(),
        components: Vec::with_capacity(jobs.len()),
        stopped_at: None,
        error: None,
        warnings: Vec::new(),
    };
    // Validate AND materialize each unit's scoped capture in ONE pass (no double clone/scope).
    let mut scoped_jobs = Vec::with_capacity(jobs.len());
    for unit in jobs {
        let scoped = scope_from_capture(&pinned.source, &unit.prepared.inputs)?;
        scoped_jobs.push((unit, scoped));
    }
    let mut all_digests = Vec::new();
    {
        let mut seen_digests = std::collections::HashSet::new();
        for (_, scoped) in &scoped_jobs {
            collect_digests(&scoped.manifest, &mut all_digests, &mut seen_digests);
        }
    }
    // Single combined missing check + single concurrent compressed upload across all units.
    let remote = client.object_store();
    let missing = remote.missing(&all_digests).map_err(store_error)?;
    if !missing.is_empty() {
        let _ = remote
            .put_compressed_batch(&missing, UPLOAD_CONCURRENCY, |digest| {
                pinned.local.open_compressed(digest)
            })
            .map_err(store_error)?;
    }

    let mut published = std::collections::BTreeMap::new();
    for (
        crate::distribute::Unit {
            prepared,
            context,
            share,
            imports,
        },
        captured,
    ) in scoped_jobs
    {
        let mut selected = claim.clone();
        selected.share = share;
        for import in imports {
            let job_id = published
                .get(&import.from)
                .cloned()
                .ok_or_else(|| WorkError::Local("producer missing from plan".into()))?;
            selected.imports.push(bella_core::api::ArtifactInput {
                job_id,
                path: import.path,
            });
        }
        let recipe = prepared.spec.recipe.clone();
        let key = format!(
            "build-{}",
            Digest::of_bytes(
                format!("{}:{}:{recipe}", prepared.project, build.build_key).as_bytes()
            )
        );
        let params = Submission {
            build: Some(selected),
            cache_context: context,
            key: &key,
            session: session.clone(),
            source: source.clone(),
            already_uploaded: true,
        };
        match publish(client, prepared, params, &pinned.local, captured) {
            Ok(submitted) => {
                published.insert(recipe.clone(), submitted.job.id.clone());
                for line in submitted
                    .job
                    .warnings
                    .iter()
                    .map(bella_core::api::Warning::line)
                {
                    if !receipt.warnings.contains(&line) {
                        receipt.warnings.push(line);
                    }
                }
                receipt.components.push(bella_mcp::ComponentReceipt {
                    recipe,
                    job_id: submitted.job.id,
                    snapshot_id: submitted.job.snapshot_id,
                    submission: submitted.job.submission,
                    advice: submitted.warnings,
                });
            }
            Err(error) => {
                receipt.stopped_at = Some(recipe);
                receipt.error = Some(error.into_api_error());
                break;
            }
        }
    }
    Ok(receipt)
}

fn store_error(error: bella_core::store::StoreError) -> WorkError {
    match error {
        bella_core::store::StoreError::Unavailable(message) => {
            WorkError::Client(ClientError::Transport { message })
        }
        other => WorkError::Local(format!("uploading the snapshot failed: {other}")),
    }
}

#[cfg(test)]
mod component_tests {
    use super::*;
    use bella_core::snapshot::{Consistency, Manifest, RootManifest, SnapshotMeta};

    #[test]
    fn a27_component_metadata_describes_only_the_materialized_tree() {
        let file = |path: &str| Entry::File {
            path: path.into(),
            digest: Digest::of_bytes(b"a"),
            size: 1,
            executable: false,
        };
        let manifest = Manifest::new(vec![RootManifest {
            mount: ".".into(),
            entries: vec![
                file("web/a"),
                file("elsewhere/README"),
                file("elsewhere/readme"),
                file("elsewhere/aux.txt"),
                Entry::Symlink {
                    path: "elsewhere/link".into(),
                    target: "README".into(),
                },
            ],
        }]);
        let mut capture = CaptureResult {
            snapshot_id: manifest.id(),
            manifest,
            meta: SnapshotMeta {
                consistency: Consistency::BestEffort,
                captured_at: bella_core::UnixMillis(1),
                roots: vec![],
                windows_incompatible: Some("reserved name".into()),
                case_sensitive_only: true,
                has_symlinks: true,
            },
            stats: Default::default(),
            excluded_secrets: vec!["web/.env".into(), "elsewhere/.env".into()],
            warnings: vec![],
        };
        scope(&mut capture, &["web".into()]).unwrap();
        assert!(capture.meta.windows_incompatible.is_none());
        assert!(!capture.meta.has_symlinks && !capture.meta.case_sensitive_only);
        assert_eq!(
            (
                capture.stats.files,
                capture.stats.bytes,
                capture.stats.symlinks
            ),
            (1, 1, 0)
        );
        assert_eq!(capture.excluded_secrets, ["web/.env"]);
    }
}
