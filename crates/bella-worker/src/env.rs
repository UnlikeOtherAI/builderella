//! The environment and command line of a step.

use bella_core::job::CommandSpec;
use bella_core::platform::{Capability, CapabilityRequirement};
use bella_core::protocol::Offer;
use bella_core::snapshot::validate_rel_path;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// System variables a step inherits from the daemon, by exact name.
#[cfg(unix)]
const INHERITED: &[&str] = &["PATH", "HOME", "USER", "LANG"];
#[cfg(windows)]
const INHERITED: &[&str] = &[
    "PATH",
    "SystemRoot",
    "SystemDrive",
    "ComSpec",
    "PATHEXT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
];

/// Windows only: every variable whose name starts with this is inherited
/// (`ProgramFiles`, `ProgramFiles(x86)`).
#[cfg(windows)]
const INHERITED_PREFIX: &str = "ProgramFiles";

/// The system part of a step environment, read from the daemon's own
/// environment once per attempt.
///
/// Only the names in the list above are taken; on Windows they are stored
/// under the canonical spelling so a recipe's `PATH` replaces the system's
/// `Path`. Variables that are not valid Unicode are left out.
pub(crate) fn system_env() -> BTreeMap<String, String> {
    system_env_from(
        std::env::vars_os().filter_map(|(name, value)| {
            Some((name.into_string().ok()?, value.into_string().ok()?))
        }),
    )
}

fn system_env_from(vars: impl Iterator<Item = (String, String)>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (name, value) in vars {
        if let Some(canonical) = inherited_name(&name) {
            out.insert(canonical, value);
        }
    }
    out
}

#[cfg(unix)]
fn inherited_name(name: &str) -> Option<String> {
    INHERITED
        .iter()
        .find(|wanted| **wanted == name)
        .map(|wanted| (*wanted).to_string())
}

#[cfg(windows)]
fn inherited_name(name: &str) -> Option<String> {
    if let Some(wanted) = INHERITED
        .iter()
        .find(|wanted| wanted.eq_ignore_ascii_case(name))
    {
        return Some((*wanted).to_string());
    }
    let prefix = name.get(..INHERITED_PREFIX.len())?;
    prefix
        .eq_ignore_ascii_case(INHERITED_PREFIX)
        .then(|| name.to_string())
}

/// Set a variable. Windows treats names case-insensitively, so there an
/// existing spelling of the same name is replaced rather than duplicated.
fn set(env: &mut BTreeMap<String, String>, name: &str, value: &str) {
    if cfg!(windows) {
        let clash: Vec<String> = env
            .keys()
            .filter(|existing| existing.eq_ignore_ascii_case(name) && existing.as_str() != name)
            .cloned()
            .collect();
        for existing in clash {
            env.remove(&existing);
        }
    }
    env.insert(name.to_string(), value.to_string());
}

/// Worker-provided persistent cache paths injected into a step's environment.
#[derive(Clone, Copy)]
pub(crate) struct StepCaches<'a> {
    pub shared: Option<(&'a Path, &'a Path)>,
    pub mounts: &'a BTreeMap<String, PathBuf>,
}

/// Build the complete environment of one step.
///
/// In this order, later entries replacing earlier ones: the system set
/// (`system`), the temporary directory variables pointing at `tmp_dir`,
/// the `BELLA_*` variables and `CI=true`, the job's `env`, the acquired
/// cache slot variables (`BELLA_CACHE_*` and any custom `mount.env`), and
/// the step's `env`. Nothing else is added; in particular nothing else of
/// the daemon's environment, no token and no controller address.
///
/// `BELLA_WORKSPACE` is the root of the materialized source set.
/// `BELLA_JOBS` is the job's `parallelism`, or the granted CPUs rounded up,
/// at least 1.
pub(crate) fn step_env(
    system: &BTreeMap<String, String>,
    offer: &Offer,
    capabilities: &[Capability],
    src: &Path,
    tmp_dir: &Path,
    step: &BTreeMap<String, String>,
    caches: StepCaches<'_>,
) -> BTreeMap<String, String> {
    let mut env = system.clone();
    let tmp = tmp_dir.to_string_lossy();
    if cfg!(windows) {
        set(&mut env, "TEMP", &tmp);
        set(&mut env, "TMP", &tmp);
    } else {
        set(&mut env, "TMPDIR", &tmp);
    }
    let cpu_milli = offer.reservation.cpu_milli;
    let jobs = offer
        .spec
        .parallelism
        .map(u64::from)
        .unwrap_or_else(|| cpu_milli.div_ceil(1000))
        .max(1);
    set(&mut env, "BELLA_JOB_ID", offer.job_id.as_str());
    set(
        &mut env,
        "BELLA_ATTEMPT_ID",
        offer.attempt.attempt_id.as_str(),
    );
    set(
        &mut env,
        "BELLA_SNAPSHOT_ID",
        offer.snapshot_id.digest().as_str(),
    );
    set(&mut env, "BELLA_WORKSPACE", &src.to_string_lossy());
    set(&mut env, "BELLA_JOBS", &jobs.to_string());
    set(&mut env, "BELLA_CPU_MILLI", &cpu_milli.to_string());
    set(
        &mut env,
        "BELLA_MEMORY_BYTES",
        &offer.reservation.memory_bytes.to_string(),
    );
    set(&mut env, "CI", "true");
    if offer
        .spec
        .compatibility
        .requires
        .iter()
        .any(|req| req.name == "playwright-chromium")
        && let Some(cache) = bella_probe::playwright_cache()
        && let Some(path) = cache.to_str()
    {
        set(&mut env, "PLAYWRIGHT_BROWSERS_PATH", path);
    }
    for (name, value) in &offer.spec.env {
        set(&mut env, name, value);
    }
    for (name, path) in caches.mounts {
        set(&mut env, name, &path.to_string_lossy());
    }
    for (name, value) in step {
        set(&mut env, name, value);
    }
    if let Some((tool_root, project_dir)) = caches.shared {
        add_auto_caches(&mut env, tool_root, project_dir);
    }
    add_android_home(&mut env, &offer.spec.compatibility.requires, capabilities);
    env
}

fn env_has(env: &BTreeMap<String, String>, name: &str) -> bool {
    env.keys().any(|key| {
        if cfg!(windows) {
            key.eq_ignore_ascii_case(name)
        } else {
            key == name
        }
    })
}

fn set_if_absent(env: &mut BTreeMap<String, String>, name: &str, value: &Path) {
    if !env_has(env, name) {
        set(env, name, &value.to_string_lossy());
    }
}

/// Automatically inject concurrency-safe persistent worker tool caches and
/// per-project cache paths unless explicitly overridden by the recipe/step or
/// disabled with `BELLA_DISABLE_AUTO_CACHE=1`.
fn add_auto_caches(env: &mut BTreeMap<String, String>, tool_root: &Path, project_dir: &Path) {
    let disabled = env.iter().any(|(k, v)| {
        let matched = if cfg!(windows) {
            k.eq_ignore_ascii_case("BELLA_DISABLE_AUTO_CACHE")
        } else {
            k == "BELLA_DISABLE_AUTO_CACHE"
        };
        matched && (v == "1" || v.eq_ignore_ascii_case("true"))
    });
    if disabled {
        return;
    }
    set_if_absent(env, "BELLA_CACHE_DIR", tool_root);
    set_if_absent(env, "BELLA_PROJECT_CACHE_DIR", project_dir);
    set_if_absent(env, "PNPM_STORE_DIR", &tool_root.join("pnpm-store"));
    set_if_absent(env, "npm_config_cache", &tool_root.join("npm-cache"));
    set_if_absent(env, "YARN_CACHE_FOLDER", &tool_root.join("yarn-cache"));
    set_if_absent(env, "BUN_INSTALL_CACHE_DIR", &tool_root.join("bun-cache"));
    set_if_absent(env, "GRADLE_USER_HOME", &tool_root.join("gradle"));
    set_if_absent(env, "UV_CACHE_DIR", &tool_root.join("uv"));
    set_if_absent(env, "PIP_CACHE_DIR", &tool_root.join("pip"));
    set_if_absent(env, "GOCACHE", &tool_root.join("go-build"));
    set_if_absent(env, "GOMODCACHE", &tool_root.join("go-mod"));
    set_if_absent(env, "TURBO_CACHE_DIR", &tool_root.join("turbo"));
    set_if_absent(env, "CCACHE_DIR", &tool_root.join("ccache"));
    set_if_absent(env, "SCCACHE_DIR", &tool_root.join("sccache"));
    #[cfg(target_os = "macos")]
    set_if_absent(env, "CP_HOME_DIR", &tool_root.join("cocoapods"));
}

/// Gradle discovers the SDK through ANDROID_HOME. Use the installed SDK that
/// satisfied the recipe unless the job or step supplied its own location.
fn add_android_home(
    env: &mut BTreeMap<String, String>,
    requires: &[CapabilityRequirement],
    capabilities: &[Capability],
) {
    let Some(requirement) = requires.iter().find(|req| req.name == "android-sdk") else {
        return;
    };
    let overridden = env.keys().any(|key| {
        ["ANDROID_HOME", "ANDROID_SDK_ROOT"].iter().any(|name| {
            if cfg!(windows) {
                key.eq_ignore_ascii_case(name)
            } else {
                key == *name
            }
        })
    });
    if !overridden
        && let Some(path) = capabilities
            .iter()
            .filter(|cap| cap.name == requirement.name)
            .find(|cap| requirement.check(std::slice::from_ref(*cap)).is_ok())
            .and_then(|cap| cap.attributes.get("path"))
    {
        set(env, "ANDROID_HOME", path);
    }
}

/// The default shell that runs a `Shell` command without one of its own.
pub(crate) fn default_shell() -> Vec<String> {
    if cfg!(windows) {
        [
            "powershell.exe",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
        ]
        .map(str::to_string)
        .to_vec()
    } else {
        ["/bin/sh", "-c"].map(str::to_string).to_vec()
    }
}

/// The argument vector for a command: `Argv` as given, `Shell` as the
/// explicit shell (or the default one) with the script as its last argument.
pub(crate) fn resolve_command(command: &CommandSpec) -> Result<Vec<String>, String> {
    match command {
        CommandSpec::Argv { argv } => {
            if argv.first().is_none_or(|program| program.is_empty()) {
                return Err("the command has no program".to_string());
            }
            Ok(argv.clone())
        }
        CommandSpec::Shell { script, shell } => {
            let mut argv = match shell {
                Some(shell) if shell.first().is_some_and(|program| !program.is_empty()) => {
                    shell.clone()
                }
                Some(_) => return Err("the shell of the command has no program".to_string()),
                None => default_shell(),
            };
            argv.push(script.clone());
            Ok(argv)
        }
    }
}

/// The working directory of a step: `src` joined with its relative `cwd`.
///
/// The path must be relative, `/`-separated, without `.`/`..` components,
/// without `\` and, on Windows, without a drive or stream separator, so the
/// join cannot leave `src`.
pub(crate) fn step_cwd(src: &Path, cwd: Option<&str>) -> Result<PathBuf, String> {
    let Some(cwd) = cwd else {
        return Ok(src.to_path_buf());
    };
    let trimmed = cwd.strip_suffix('/').unwrap_or(cwd);
    if trimmed == "." || trimmed.is_empty() {
        return Ok(src.to_path_buf());
    }
    if trimmed.contains('\\') {
        return Err(format!("working directory `{cwd}` uses `\\`"));
    }
    if cfg!(windows) && trimmed.contains(':') {
        return Err(format!("working directory `{cwd}` contains `:`"));
    }
    validate_rel_path(trimmed)
        .map_err(|reason| format!("working directory `{cwd}` is not usable: {reason}"))?;
    let mut path = src.to_path_buf();
    for component in trimmed.split('/') {
        path.push(component);
    }
    Ok(path)
}

/// Is `name` usable as a step name in spool file names and log streams:
/// `[a-z0-9_-]`, 1 to 64 characters?
pub(crate) fn valid_step_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_listed_system_variables_are_taken() {
        let vars = [
            ("PATH", "/usr/bin"),
            ("HOME", "/home/u"),
            ("SECRET_TOKEN", "x"),
            ("BELLA_CONTROLLER_URL", "https://c"),
            ("LD_PRELOAD", "evil.so"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()));
        let env = system_env_from(vars);
        assert!(env.contains_key("PATH"));
        assert!(!env.contains_key("SECRET_TOKEN"));
        assert!(!env.contains_key("BELLA_CONTROLLER_URL"));
        assert!(!env.contains_key("LD_PRELOAD"));
    }

    #[test]
    fn android_jobs_receive_the_verified_sdk_unless_the_recipe_overrides_it() {
        let mut env = BTreeMap::new();
        let requires = [CapabilityRequirement::named("android-sdk")];
        let mut sdk = Capability {
            name: "android-sdk".into(),
            version: Some("37.0.1".into()),
            state: bella_core::platform::CapabilityState::Unhealthy,
            attributes: BTreeMap::from([("path".into(), "/sdk".into())]),
        };
        add_android_home(&mut env, &requires, std::slice::from_ref(&sdk));
        assert!(env.is_empty());
        sdk.state = bella_core::platform::CapabilityState::Installed;
        add_android_home(&mut env, &[], std::slice::from_ref(&sdk));
        assert!(env.is_empty());
        add_android_home(&mut env, &requires, std::slice::from_ref(&sdk));
        assert_eq!(env["ANDROID_HOME"], "/sdk");
        let mut override_env = BTreeMap::from([("ANDROID_SDK_ROOT".into(), "/other".into())]);
        add_android_home(&mut override_env, &requires, &[sdk]);
        assert!(!override_env.contains_key("ANDROID_HOME"));
    }

    #[test]
    fn cwd_cannot_leave_the_source_root() {
        let src = Path::new("ws").join("src");
        assert_eq!(step_cwd(&src, None).unwrap(), src);
        assert_eq!(step_cwd(&src, Some(".")).unwrap(), src);
        assert_eq!(
            step_cwd(&src, Some("a/b/")).unwrap(),
            src.join("a").join("b")
        );
        assert!(step_cwd(&src, Some("../x")).is_err());
        assert!(step_cwd(&src, Some("/abs")).is_err());
        assert!(step_cwd(&src, Some("a\\b")).is_err());
        assert!(step_cwd(&src, Some("a//b")).is_err());
    }

    #[test]
    fn shell_commands_get_an_explicit_interpreter() {
        let argv = resolve_command(&CommandSpec::Shell {
            script: "echo hi".into(),
            shell: Some(vec!["bash".into(), "-c".into()]),
        })
        .unwrap();
        assert_eq!(argv, ["bash", "-c", "echo hi"]);
        let argv = resolve_command(&CommandSpec::Shell {
            script: "echo hi".into(),
            shell: None,
        })
        .unwrap();
        assert_eq!(argv.last().map(String::as_str), Some("echo hi"));
        assert!(argv.len() >= 3);
        assert!(resolve_command(&CommandSpec::Argv { argv: vec![] }).is_err());
    }

    #[test]
    fn step_names_are_restricted() {
        assert!(valid_step_name("build-1_x"));
        assert!(!valid_step_name(""));
        assert!(!valid_step_name("Build"));
        assert!(!valid_step_name("a/b"));
        assert!(!valid_step_name(&"a".repeat(65)));
    }

    #[test]
    fn auto_caches_inject_defaults_respect_overrides_and_opt_out() {
        let tool = Path::new("/caches/tools");
        let proj = Path::new("/caches/projects/demo");

        let mut env = BTreeMap::new();
        add_auto_caches(&mut env, tool, proj);
        assert_eq!(env["BELLA_CACHE_DIR"], tool.to_string_lossy());
        assert_eq!(env["BELLA_PROJECT_CACHE_DIR"], proj.to_string_lossy());
        assert_eq!(
            env["PNPM_STORE_DIR"],
            tool.join("pnpm-store").to_string_lossy()
        );
        assert_eq!(
            env["GRADLE_USER_HOME"],
            tool.join("gradle").to_string_lossy()
        );

        // Recipe override is preserved.
        let mut overridden = BTreeMap::from([("PNPM_STORE_DIR".into(), "/custom/pnpm".into())]);
        add_auto_caches(&mut overridden, tool, proj);
        assert_eq!(overridden["PNPM_STORE_DIR"], "/custom/pnpm");
        assert!(overridden.contains_key("npm_config_cache"));

        // Opt-out disables all automatic cache injections.
        let mut opted_out = BTreeMap::from([("BELLA_DISABLE_AUTO_CACHE".into(), "1".into())]);
        add_auto_caches(&mut opted_out, tool, proj);
        assert!(!opted_out.contains_key("BELLA_CACHE_DIR"));
        assert!(!opted_out.contains_key("PNPM_STORE_DIR"));
    }
}
