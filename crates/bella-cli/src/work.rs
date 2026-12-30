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
    JobView, PlanRequest, PlanResponse, ProjectPolicy, ProjectView, RegisterSnapshotRequest,
    SessionInfo, SnapshotView, SubmitJobRequest,
};
use bella_core::job::{CommandSpec, JobSpec};
use bella_core::platform::Platform;
use bella_core::resources::ResourceVector;
use bella_core::snapshot::Entry;
use bella_core::{ApiError, Digest, ErrorCode};
use bella_recipe::{Issue, LoadError, Overrides, PolicyLimits, RecipeFile};
use std::collections::{BTreeSet, HashMap};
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

/// Look up a project in a controller list: exact match first (preserving direct
/// lookup when legacy case-only duplicates exist), falling back to the oldest
/// ASCII case-insensitive match.
pub(crate) fn find_project<'a>(projects: &'a [ProjectView], name: &str) -> Option<&'a ProjectView> {
    projects
        .iter()
        .find(|project| project.name == name)
        .or_else(|| {
            projects
                .iter()
                .filter(|project| project.name.eq_ignore_ascii_case(name))
                .min_by(|a, b| {
                    a.created_at
                        .cmp(&b.created_at)
                        .then_with(|| a.id.cmp(&b.id))
                })
        })
}

/// Reusable workspace recipe file and project list so multi-component
/// planning and submission read `builderella.toml` and `GET /projects` once.
pub(crate) struct PrepareCache {
    workspace: PathBuf,
    found: Option<(PathBuf, RecipeFile)>,
    projects: Vec<ProjectView>,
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

    pub(crate) fn canonical_name(&self, project: &str) -> String {
        find_project(&self.projects, project)
            .map_or_else(|| project.to_string(), |view| view.name.clone())
    }

    pub(crate) fn policy(&self, project: &str) -> ProjectPolicy {
        find_project(&self.projects, project)
            .map(|view| view.policy.clone())
            .unwrap_or_default()
    }
}

/// Resolve the recipe or command against the project's policy. Reads the
/// recipe file and asks the controller for the project's policy; uploads
/// nothing.
pub fn prepare(client: &BlockingClient, request: &WorkRequest) -> Result<Prepared, WorkError> {
    let cache = PrepareCache::load(client, &request.workspace)?;
    prepare_cached(&cache, request)
}

pub(crate) fn prepare_cached(
    cache: &PrepareCache,
    request: &WorkRequest,
) -> Result<Prepared, WorkError> {
    let workspace = &cache.workspace;
    let found = &cache.found;

    let recipe = match (&request.recipe, &request.command, found) {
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

    let requested_project = match (&request.project, found) {
        // When `--project` only differs in ASCII case from `builderella.toml`'s
        // declared `[project].name`, keep the recipe file's canonical casing so
        // callers passing `--project Nessie` still hit `nessie`'s warm caches.
        (Some(project), Some((_, file))) if project.eq_ignore_ascii_case(&file.project.name) => {
            file.project.name.clone()
        }
        (Some(project), _) => project.clone(),
        (None, Some((_, file))) => file.project.name.clone(),
        (None, None) => infer_project_name(workspace).ok_or_else(|| {
            WorkError::Local("cannot name the project after this directory; pass --project".into())
        })?,
    };
    let project = cache.canonical_name(&requested_project);

    let policy = cache.policy(&project);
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
            let Some((_, file)) = found else {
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
    if let Some((_, file)) = found {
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
    if let Some((_, file)) = found {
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
            registered_snapshot: None,
            active_jobs: None,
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
    let _ = store.gc(&|_| false, CAPTURE_CACHE_GRACE);
    prune_stat_indexes(&cache_root.join("stat-indexes"));
}

const CAPTURE_CACHE_GRACE: std::time::Duration = std::time::Duration::from_secs(14 * 24 * 60 * 60);

fn capture_stat_index(cache_root: &Path, root: &RootSpec) -> PathBuf {
    // Each index maps absolute source paths. Other checkouts can still share
    // the captured objects without loading each other's file metadata.
    let key = Digest::of_bytes(root.path.as_os_str().as_encoded_bytes());
    cache_root.join("stat-indexes").join(key.as_str())
}

fn prune_stat_indexes(index_dir: &Path) {
    let Ok(indexes) = std::fs::read_dir(index_dir) else {
        return;
    };
    for index in indexes.flatten() {
        if index.file_type().is_ok_and(|kind| kind.is_file())
            && index
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| {
                    modified
                        .elapsed()
                        .is_ok_and(|age| age >= CAPTURE_CACHE_GRACE)
                })
        {
            let _ = std::fs::remove_file(index.path());
        }
    }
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
        let stat_path = prepared
            .roots
            .first()
            .map(|root| capture_stat_index(&cache_root, root));
        let captured = bella_capture::capture_with_stat_cache(
            &prepared.roots,
            &prepared.capture_policy,
            &local,
            None,
            stat_path.as_deref(),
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

const UPLOAD_CONCURRENCY: usize = 24;

fn scope(captured: &mut CaptureResult, inputs: &[String]) -> Result<(), WorkError> {
    if !inputs.is_empty() {
        crate::components::scope(&mut captured.manifest, inputs)?;
        captured.snapshot_id = captured.manifest.id();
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
        bella_core::snapshot::has_collisions(
            captured
                .manifest
                .roots
                .iter()
                .flat_map(|r| r.entries.iter().map(Entry::path)),
        )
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
        bella_core::snapshot::has_collisions(paths.iter().map(String::as_str))
    };
    captured.stats.files = files;
    captured.stats.bytes = bytes;
    captured.stats.symlinks = symlinks;
    captured.meta.has_symlinks = symlinks > 0;
    if !captured.excluded_secrets.is_empty() {
        let matcher = crate::components::InputMatcher::new(inputs);
        captured
            .excluded_secrets
            .retain(|path| matcher.matches(path));
    }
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
    /// Pre-registered snapshot when multiple units in a build share inputs.
    registered_snapshot: Option<SnapshotView>,
    /// Pre-fetched active jobs for the project (when complete), avoiding
    /// one `GET /jobs` per component/shard in a multi-unit build.
    active_jobs: Option<Result<&'a [JobView], ()>>,
}

fn collect_digests(
    manifest: &bella_core::snapshot::Manifest,
    out: &mut Vec<Digest>,
    seen: &mut BTreeSet<Digest>,
) {
    for root in &manifest.roots {
        for entry in &root.entries {
            if let Entry::File { digest, .. } = entry
                && seen.insert(digest.clone())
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
    captured: CaptureResult,
) -> Result<Submitted, WorkError> {
    let full_snapshot = submission.source;
    let origin = origin_platform()?;
    let (uploaded_objects, uploaded_bytes) = if submission.already_uploaded {
        (0, 0)
    } else {
        let mut digests = Vec::new();
        let mut seen = BTreeSet::new();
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

    let snapshot = match submission.registered_snapshot {
        Some(snapshot) => snapshot,
        None => client.register_snapshot(&RegisterSnapshotRequest {
            project: prepared.project.clone(),
            manifest: captured.manifest.clone(),
            meta: captured.meta.clone(),
        })?,
    };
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
    let related = match submission.active_jobs {
        Some(Ok(jobs)) => crate::components::related_from_jobs(
            jobs,
            &prepared.spec,
            Some(&job),
            submission.session.as_ref(),
        ),
        Some(Err(())) if prepared.spec.recipe != "(ad-hoc)" => {
            vec!["Active job comparison unavailable.".into()]
        }
        Some(Err(())) => Vec::new(),
        None => crate::components::related(
            client,
            &prepared.project,
            &prepared.spec,
            Some(&job),
            submission.session.as_ref(),
        ),
    };
    warnings.extend(related);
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
    let version = client.version()?;
    if version["component_builds_v1"].as_bool() != Some(true) {
        return Err(WorkError::Local("upgrade the controller to use component builds, result reuse and ownership-checked agent cancellation".into()));
    }
    let selection_bytes =
        serde_json::to_vec(&build).map_err(|e| WorkError::Local(e.to_string()))?;
    let jobs = crate::distribute::units(client, workspace, &build)?;
    if jobs.iter().any(|j| j.share || !j.imports.is_empty())
        && version["distributed_builds_v1"].as_bool() != Some(true)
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
        .find(|r| r.mount == ".")
        .and_then(|r| {
            r.entries
                .binary_search_by(|e| e.path().cmp(bella_recipe::RECIPE_FILE_NAME))
                .ok()
                .and_then(|idx| match &r.entries[idx] {
                    Entry::File { digest, .. } => Some(digest),
                    _ => None,
                })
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
    // Deduplicate scoping and snapshot registration across units sharing the
    // exact same `inputs` (for example, sharded test suites).
    let mut unique_scopes: Vec<(CaptureResult, Option<SnapshotView>)> = Vec::new();
    let mut scope_by_inputs: HashMap<Vec<String>, usize> = HashMap::new();
    let mut unit_scopes: Vec<(crate::distribute::Unit, usize)> = Vec::with_capacity(jobs.len());
    let mut all_digests = Vec::new();
    let mut seen_digests = BTreeSet::new();
    for unit in jobs {
        let scope_idx = if let Some(&idx) = scope_by_inputs.get(&unit.prepared.inputs) {
            idx
        } else {
            let scoped = scope_from_capture(&pinned.source, &unit.prepared.inputs)?;
            collect_digests(&scoped.manifest, &mut all_digests, &mut seen_digests);
            let idx = unique_scopes.len();
            scope_by_inputs.insert(unit.prepared.inputs.clone(), idx);
            unique_scopes.push((scoped, None));
            idx
        };
        unit_scopes.push((unit, scope_idx));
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

    // Pre-fetch active jobs for this project once instead of one `GET /jobs` per unit.
    const ACTIVE_PREFETCH_LIMIT: u32 = 200;
    let prefetched_active = if unit_scopes
        .iter()
        .any(|(u, _)| u.prepared.spec.recipe != "(ad-hoc)")
    {
        match client.jobs(&bella_core::api::ListJobsQuery {
            project: Some(unit_scopes[0].0.prepared.project.clone()),
            active: Some(true),
            limit: Some(ACTIVE_PREFETCH_LIMIT),
            ..Default::default()
        }) {
            Ok(list) if list.len() < ACTIVE_PREFETCH_LIMIT as usize => Some(Ok(list)),
            Ok(_) => None, // Truncated: fall back to per-recipe query.
            Err(_) => Some(Err(())),
        }
    } else {
        None
    };

    let mut published = std::collections::BTreeMap::new();
    for (
        crate::distribute::Unit {
            prepared,
            context,
            share,
            imports,
        },
        scope_idx,
    ) in unit_scopes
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
        let registered = unique_scopes[scope_idx].1.clone();
        let captured = unique_scopes[scope_idx].0.clone();
        let active_jobs = match &prefetched_active {
            Some(Ok(list)) => Some(Ok(list.as_slice())),
            Some(Err(())) => Some(Err(())),
            None => None,
        };
        let params = Submission {
            build: Some(selected),
            cache_context: context,
            key: &key,
            session: session.clone(),
            source: source.clone(),
            already_uploaded: true,
            registered_snapshot: registered,
            active_jobs,
        };
        match publish(client, prepared, params, &pinned.local, captured) {
            Ok(submitted) => {
                if unique_scopes[scope_idx].1.is_none() {
                    unique_scopes[scope_idx].1 = Some(submitted.snapshot.clone());
                }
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

fn infer_project_name(workspace: &Path) -> Option<String> {
    linked_worktree_project_name(workspace).or_else(|| {
        workspace
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
    })
}

/// When `workspace` sits inside a linked Git worktree (where `.git` is a file
/// pointing at `<common-git-dir>/worktrees/<name>`), return the canonical
/// repository name from the common Git directory instead of the worktree slug.
fn linked_worktree_project_name(workspace: &Path) -> Option<String> {
    let mut current = Some(workspace);
    while let Some(dir) = current {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return None;
        }
        if dot_git.is_file() {
            let content = std::fs::read_to_string(&dot_git).ok()?;
            let gitdir_raw = content.lines().find_map(|line| {
                line.trim()
                    .strip_prefix("gitdir:")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })?;
            let gitdir = resolve_git_path(dir, Path::new(gitdir_raw));
            let commondir_raw = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
            let commondir_rel = commondir_raw.trim();
            if commondir_rel.is_empty() {
                return None;
            }
            let commondir = resolve_git_path(&gitdir, Path::new(commondir_rel));
            let common_name = commondir.file_name()?.to_str()?;
            let repo_name = if common_name == ".git" {
                commondir.parent()?.file_name()?.to_str()?
            } else {
                common_name.strip_suffix(".git").unwrap_or(common_name)
            };
            let trimmed = repo_name.trim();
            return (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        current = dir.parent();
    }
    None
}

fn resolve_git_path(base: &Path, target: &Path) -> PathBuf {
    let joined = if target.is_absolute() {
        target.to_path_buf()
    } else {
        base.join(target)
    };
    std::fs::canonicalize(&joined).unwrap_or_else(|_| normalize_lexically(&joined))
}

fn normalize_lexically(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(component.as_os_str()),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod component_tests {
    use super::*;
    use bella_core::snapshot::{Consistency, Manifest, RootManifest, SnapshotMeta};

    #[test]
    fn capture_indexes_are_scoped_to_the_checkout() {
        let cache = tempfile::tempdir().unwrap();
        let project = cache.path().join("project");
        let first = capture_stat_index(cache.path(), &RootSpec::single(&project));
        let same = capture_stat_index(cache.path(), &RootSpec::single(&project));
        let other = capture_stat_index(
            cache.path(),
            &RootSpec::single(cache.path().join("another-checkout")),
        );
        assert_eq!(first, same);
        assert_ne!(first, other);
        assert_eq!(
            first.parent(),
            Some(cache.path().join("stat-indexes").as_path())
        );
    }

    #[test]
    fn only_expired_stat_index_files_are_pruned() {
        use std::time::{Duration, SystemTime};

        let indexes = tempfile::tempdir().unwrap();
        let old = indexes.path().join("old");
        let recent = indexes.path().join("recent");
        let directory = indexes.path().join("directory");
        let file = std::fs::File::create(&old).unwrap();
        file.set_modified(SystemTime::now() - CAPTURE_CACHE_GRACE - Duration::from_secs(1))
            .unwrap();
        drop(file);
        std::fs::File::create(&recent).unwrap();
        std::fs::create_dir(&directory).unwrap();

        prune_stat_indexes(indexes.path());

        assert!(!old.exists());
        assert!(recent.is_file());
        assert!(directory.is_dir());
    }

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

    #[test]
    fn infer_project_name_resolves_linked_git_worktree_to_repo_name() {
        let dir = tempfile::tempdir().unwrap();
        let common_git = dir.path().join("ledger").join(".git");
        let wt_gitdir = common_git.join("worktrees").join("fix-security-audit-abc");
        let wt_root = dir.path().join("worktrees").join("fix-security-audit-abc");
        let wt_subdir = wt_root.join("api");
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::create_dir_all(&wt_subdir).unwrap();
        std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt_root.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();

        assert_eq!(infer_project_name(&wt_root).as_deref(), Some("ledger"));
        assert_eq!(infer_project_name(&wt_subdir).as_deref(), Some("ledger"));
    }

    #[test]
    fn infer_project_name_strips_dot_git_for_bare_repo_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let bare_git = dir.path().join("eliskarafajova-com.git");
        let wt_gitdir = bare_git.join("worktrees").join("feature-photo-123");
        let wt_root = dir.path().join("wt").join("feature-photo-123");
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::create_dir_all(&wt_root).unwrap();
        std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt_root.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();

        assert_eq!(
            infer_project_name(&wt_root).as_deref(),
            Some("eliskarafajova-com")
        );
    }

    #[test]
    fn infer_project_name_keeps_directory_name_for_normal_repo_and_submodules() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("my-service");
        let subpkg = repo.join("packages").join("web");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&subpkg).unwrap();

        assert_eq!(infer_project_name(&repo).as_deref(), Some("my-service"));
        assert_eq!(infer_project_name(&subpkg).as_deref(), Some("web"));

        // Submodule `.git` file has no `commondir` and keeps its own directory name.
        let submod_gitdir = repo.join(".git").join("modules").join("executor");
        let submod = repo.join("executor");
        std::fs::create_dir_all(&submod_gitdir).unwrap();
        std::fs::create_dir_all(&submod).unwrap();
        std::fs::write(submod.join(".git"), "gitdir: ../.git/modules/executor\n").unwrap();
        assert_eq!(infer_project_name(&submod).as_deref(), Some("executor"));
    }

    #[test]
    fn prepare_canonicalizes_project_case_against_recipe_and_existing_projects() {
        let recipe_file = bella_recipe::parse(
            r#"
[project]
name = "nessie"

[recipes.lint]
hosts = ["any"]
cpu = 1
memory = "1GiB"
run = ["echo", "ok"]
"#,
        )
        .unwrap();

        let make_project = |name: &str, created_at: u64| ProjectView {
            id: bella_core::ProjectId::generate(),
            name: name.into(),
            policy: ProjectPolicy::default(),
            created_at: bella_core::UnixMillis(created_at),
        };

        // Even when legacy case-only duplicates exist on the controller, a
        // recipe file declaring `name = "nessie"` canonicalizes `--project Nessie`.
        let cache = PrepareCache {
            workspace: PathBuf::from("/tmp/Nessie"),
            found: Some((PathBuf::from("/tmp/Nessie/builderella.toml"), recipe_file)),
            projects: vec![
                make_project("Nessie", 2000),
                make_project("nessie", 1000),
                make_project("deeptest2", 500),
            ],
        };
        let req = WorkRequest {
            workspace: PathBuf::from("/tmp/Nessie"),
            recipe: Some("lint".into()),
            project: Some("Nessie".into()),
            ..WorkRequest::default()
        };
        let prepared = prepare_cached(&cache, &req).unwrap();
        assert_eq!(prepared.project, "nessie");

        // An explicitly distinct project name is preserved (and matched
        // case-insensitively against existing controller projects).
        let req_other = WorkRequest {
            workspace: PathBuf::from("/tmp/Nessie"),
            recipe: Some("lint".into()),
            project: Some("DeepTest2".into()),
            ..WorkRequest::default()
        };
        let prepared_other = prepare_cached(&cache, &req_other).unwrap();
        assert_eq!(prepared_other.project, "deeptest2");

        // Without a recipe file, directory-derived project names reuse the
        // existing controller project case-insensitively.
        let adhoc_cache = PrepareCache {
            workspace: PathBuf::from("/tmp/DeepTest2"),
            found: None,
            projects: vec![make_project("deeptest2", 500)],
        };
        let adhoc_req = WorkRequest {
            workspace: PathBuf::from("/tmp/DeepTest2"),
            command: Some(CommandSpec::Argv {
                argv: vec!["echo".into(), "hi".into()],
            }),
            ..WorkRequest::default()
        };
        let prepared_adhoc = prepare_cached(&adhoc_cache, &adhoc_req).unwrap();
        assert_eq!(prepared_adhoc.project, "deeptest2");
    }
}
