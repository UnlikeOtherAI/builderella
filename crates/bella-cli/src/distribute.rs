//! Expand agent tasks into ordinary jobs. All steps of one recipe still run
//! together. Only explicit artifacts cross between independent jobs.
use crate::work::{Prepared, WorkError, WorkRequest, prepare};
use bella_client::BlockingClient;
use bella_core::api::ProjectPolicy;
use bella_core::job::{CommandSpec, Priority};
use bella_mcp::{BuildSelection, BuildTask, Import, ShardRunner};
use bella_recipe::{Overrides, PolicyLimits};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub(crate) struct Unit {
    pub prepared: Prepared,
    pub context: Option<String>,
    pub share: bool,
    pub imports: Vec<Import>,
}

fn invalid(message: impl Into<String>) -> WorkError {
    WorkError::Local(message.into())
}

fn expand(tasks: &[BuildTask]) -> Result<Vec<BuildTask>, WorkError> {
    let mut expanded = Vec::new();
    for task in tasks {
        if task.name.is_empty()
            || !task
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
        {
            return Err(invalid("task names use a-z, digits, underscore and dash"));
        }
        let count = match (task.shards, task.runner) {
            (None, None) => 1,
            (Some(n @ 2..=128), Some(_)) => n,
            _ => return Err(invalid("give shards (2 to 128) and runner together")),
        };
        if task.command.first().is_none_or(|p| p.trim().is_empty())
            || task.command.iter().any(|arg| arg.contains('\0'))
        {
            return Err(invalid(format!(
                "{} requires a program and arguments",
                task.name
            )));
        }
        if task.runner.is_some()
            && task.command.iter().any(|a| {
                a == "--"
                    || a.starts_with("--shard")
                    || a.starts_with("--partition")
                    || a.starts_with("--test-shard")
            })
        {
            return Err(invalid(
                "let Bella append the shard flag before any test filters",
            ));
        }
        if matches!(task.runner, Some(ShardRunner::Node))
            && !matches!(task.command.as_slice(), [p, arg, ..] if p=="node" && arg=="--test")
        {
            return Err(invalid(
                "the node runner needs a command starting with node --test",
            ));
        }
        if expanded.len() + count as usize > 128 {
            return Err(invalid("at most 128 tasks after sharding"));
        }
        for index in 1..=count {
            let mut part = task.clone();
            if let Some(runner) = part.runner {
                part.name = format!("{}-{index}-of-{count}", task.name);
                match runner {
                    ShardRunner::Node => part
                        .command
                        .insert(2, format!("--test-shard={index}/{count}")),
                    ShardRunner::Playwright => {
                        part.command.push(format!("--shard={index}/{count}"))
                    }
                    ShardRunner::Nextest => part
                        .command
                        .extend(["--partition".into(), format!("hash:{index}/{count}")]),
                }
            }
            expanded.push(part);
        }
    }
    let mut names = BTreeMap::new();
    for (i, t) in expanded.iter().enumerate() {
        if t.name.len() > 64 || names.insert(t.name.clone(), i).is_some() {
            return Err(invalid(format!("duplicate or long task name {}", t.name)));
        }
    }
    for t in &expanded {
        let mut paths = BTreeSet::new();
        if !t.imports.is_empty() && (t.cacheable || t.imports.len() > 256) {
            return Err(invalid(
                "consumers must be fresh and import at most 256 files",
            ));
        }
        for input in &t.imports {
            let Some(&source) = names.get(&input.from) else {
                return Err(invalid(format!("unknown producer {}", input.from)));
            };
            bella_core::snapshot::validate_rel_path(&input.path).map_err(invalid)?;
            if input.path.contains(['\\', ':'])
                || input.path.chars().any(char::is_control)
                || !paths.insert(&input.path)
                || !expanded[source].artifacts.contains(&input.path)
            {
                return Err(invalid(format!(
                    "{} requires a unique, literal output declared by {}",
                    t.name, input.from
                )));
            }
        }
    }
    // Topological order also propagates the highest consumer priority up
    // the critical path. The project still has to allow that priority.
    let mut ordered = Vec::new();
    let mut done = BTreeSet::new();
    while ordered.len() < expanded.len() {
        let Some(task) = expanded
            .iter()
            .find(|t| !done.contains(&t.name) && t.imports.iter().all(|i| done.contains(&i.from)))
        else {
            return Err(invalid("cycle in artifact dependencies"));
        };
        done.insert(task.name.clone());
        ordered.push(task.clone());
    }
    let mut inherited = BTreeMap::new();
    for task in ordered.iter_mut().rev() {
        let priority = task.priority.unwrap_or_default().max(
            inherited
                .get(&task.name)
                .copied()
                .unwrap_or(Priority::Maintenance),
        );
        task.priority = Some(priority);
        for input in &task.imports {
            let p = inherited
                .entry(input.from.clone())
                .or_insert(Priority::Maintenance);
            *p = (*p).max(priority);
        }
    }
    Ok(ordered)
}

// Use the same parser for inline and checked-in recipes. The only bare
// identifiers are fixed fields and a validated name. JSON strings, arrays of
// strings and numbers here are also TOML values. No shell or file is involved.
fn resolve(
    task: &BuildTask,
    priority: Option<Priority>,
    limits: &PolicyLimits,
) -> Result<bella_recipe::Resolved, WorkError> {
    let cpu = task.cpu.unwrap_or(1.0);
    let milli = bella_recipe::units::cpu_milli(cpu).map_err(invalid)?;
    let memory = task.memory.as_deref().unwrap_or("1GiB");
    if milli == 0
        || bella_recipe::units::parse_bytes(memory).map_err(invalid)? == 0
        || task.tokens.values().any(|v| *v == 0)
    {
        return Err(invalid(
            "cpu, memory and token reservations must be positive",
        ));
    }
    let mut body = format!(
        "[project]\nname='agent'\n[recipes.{}]\nlan_only=true\nparallelism={}\n",
        task.name,
        (milli / 1000).max(1)
    );
    let mut requires = task.requires.clone();
    // A compiler wrapper still needs an installed compiler on the worker.
    let tools = if task.command.first().is_some_and(|p| p == "sccache") {
        2
    } else {
        1
    };
    for tool in task.command.iter().take(tools).map(String::as_str) {
        let capability = match tool {
            "rustc" => Some("rust"),
            "python3" | "python" => Some("python"),
            "rustfmt" => Some("rustfmt"),
            "cargo-clippy" => Some("clippy"),
            "java" => Some("jdk"),
            "xcodebuild" => Some("xcode"),
            "pnpm" | "npm" | "node" | "cargo" | "git" | "yarn" | "bun" | "go" | "swift"
            | "clang" | "gcc" | "dotnet" | "cmake" | "ninja" | "make" | "sccache" => Some(tool),
            _ => None,
        };
        if let Some(cap) = capability
            && !requires
                .iter()
                .any(|r| bella_recipe::parse_requirement(r).is_ok_and(|parsed| parsed.name == cap))
        {
            requires.push(cap.to_owned());
        }
    }
    let component = match task.command.as_slice() {
        [program, subcommand, ..] if program == "cargo" => match subcommand.as_str() {
            "fmt" => Some("rustfmt"),
            "clippy" => Some("clippy"),
            "nextest" => Some("cargo-nextest"),
            _ => None,
        },
        _ => None,
    };
    let runner = matches!(task.runner, Some(ShardRunner::Nextest)).then_some("cargo-nextest");
    for name in [component, runner].into_iter().flatten() {
        if !requires
            .iter()
            .any(|r| bella_recipe::parse_requirement(r).is_ok_and(|p| p.name == name))
        {
            requires.push(name.into());
        }
    }
    let fields = serde_json::json!({"run":task.command,"hosts":task.hosts,"target":task.target,"requires":requires,
        "inputs":task.inputs,"artifacts":task.artifacts,"cpu":cpu,"memory":memory,"disk":task.disk,"timeout":task.timeout});
    for (key, value) in fields.as_object().into_iter().flatten() {
        if !value.is_null() && !value.as_array().is_some_and(Vec::is_empty) {
            body.push_str(&format!("{key}={value}\n"));
        }
    }
    for (name, count) in &task.tokens {
        body.push_str(&format!("tokens.{}={count}\n", serde_json::json!(name)));
    }
    let recipe_error = |issues| WorkError::Recipe { file: None, issues };
    let parsed = bella_recipe::parse(&body).map_err(recipe_error)?;
    let mut resolved = bella_recipe::resolve(
        &parsed,
        &task.name,
        &Overrides {
            priority: priority.or(task.priority),
            ..Default::default()
        },
        limits,
    )
    .map_err(recipe_error)?;
    if matches!(task.runner, Some(ShardRunner::Node)) {
        // Intersect the CLI feature floor with any user-specified version.
        for req in &mut resolved.spec.compatibility.requires {
            if req.name == "node" {
                req.version = Some(match &req.version {
                    Some(version) => format!("{version},>=20.5"),
                    None => ">=20.5".into(),
                });
            }
        }
    }
    if let Some(cmd @ ("python" | "python3")) = task.command.first().map(String::as_str) {
        for req in &mut resolved.spec.compatibility.requires {
            if req.name == "python" {
                req.attributes.insert("command".into(), cmd.into());
            }
        }
    }
    Ok(resolved)
}

pub(crate) fn units(
    client: &BlockingClient,
    workspace: &Path,
    build: &BuildSelection,
) -> Result<Vec<Unit>, WorkError> {
    if build.components.is_empty() == build.tasks.is_empty() || build.components.len() > 32 {
        return Err(invalid(
            "select either 1 to 32 named components or 1 to 128 tasks",
        ));
    }
    let mut jobs = Vec::new();
    let mut seen = BTreeSet::new();
    for part in &build.components {
        if !seen.insert(&part.recipe) {
            return Err(invalid(format!("duplicate component {}", part.recipe)));
        }
        let prepared = prepare(
            client,
            &WorkRequest {
                workspace: workspace.into(),
                recipe: Some(part.recipe.clone()),
                overrides: Overrides {
                    priority: build.priority,
                    ..Default::default()
                },
                ..Default::default()
            },
        )?;
        let context =
            crate::components::cache_context(part.cacheable, part.cache_context.as_deref())
                .map_err(invalid)?;
        jobs.push(Unit {
            prepared,
            context,
            share: part.share,
            imports: Vec::new(),
        });
    }
    if !build.tasks.is_empty() {
        let tasks = expand(&build.tasks)?;
        let base = prepare(
            client,
            &WorkRequest {
                workspace: workspace.into(),
                command: Some(CommandSpec::Argv {
                    argv: tasks[0].command.clone(),
                }),
                ..Default::default()
            },
        )?;
        let mut project = base.project.clone();
        if base.recipe_file.is_none()
            && let Some(name) = &build.project
        {
            project = name.clone();
        }
        let policy = client
            .projects()?
            .into_iter()
            .find(|view| view.name == project)
            .map(|v| v.policy)
            .unwrap_or_else(ProjectPolicy::default);
        let limits = PolicyLimits::for_project(&policy);
        for task in tasks {
            let mut prepared = base.clone();
            prepared.project = project.clone();
            let resolved = resolve(&task, build.priority, &limits)?;
            prepared.spec = resolved.spec;
            prepared
                .warnings
                .extend(resolved.warnings.iter().map(ToString::to_string));
            prepared.inputs = task.inputs;
            let context =
                crate::components::cache_context(task.cacheable, task.cache_context.as_deref())
                    .map_err(invalid)?;
            jobs.push(Unit {
                prepared,
                context,
                share: task.share,
                imports: task.imports,
            });
        }
    }
    for unit in &jobs {
        let prepared = &unit.prepared;
        if build
            .project
            .as_ref()
            .is_some_and(|p| p != &prepared.project)
        {
            return Err(invalid("project differs from builderella.toml"));
        }
        if unit.share
            && (unit.context.is_none()
                || prepared.spec.retry_class != bella_core::job::RetryClass::Pure)
        {
            return Err(invalid(
                "sharing requires pure work, cacheable=true and a pinned context",
            ));
        }
        if unit.context.is_some()
            && (prepared.spec.environment.is_some()
                || prepared
                    .spec
                    .steps
                    .iter()
                    .any(|s| s.kind == bella_core::job::StepKind::Service))
        {
            return Err(invalid(format!(
                "{} runs a service and needs cacheable=false",
                prepared.spec.recipe
            )));
        }
    }
    Ok(jobs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn a21_shard_flags_are_native_and_scoped() {
        let task:BuildTask=serde_json::from_value(json!({"name":"tests","command":["cargo","nextest","run"],
            "runner":"nextest","shards":3,"cacheable":false,"cpu":1.5,"memory":"2GiB","hosts":["any"]})).unwrap();
        let tasks = expand(&[task]).unwrap();
        assert_eq!(tasks.len(), 3);
        assert_eq!(tasks[1].command[4], "hash:2/3");
        let spec = resolve(&tasks[1], None, &PolicyLimits::default())
            .unwrap()
            .spec;
        assert_eq!(spec.envelope.peak.cpu_milli, 1500);
        assert!(spec.source_lan_only);
        assert!(
            spec.compatibility
                .requires
                .iter()
                .any(|r| r.name == "cargo-nextest")
        );
        let task:BuildTask=serde_json::from_value(json!({"name":"web","command":["pnpm","exec","playwright","test"],"runner":"playwright","shards":2,"cacheable":false})).unwrap();
        assert_eq!(expand(&[task]).unwrap()[0].command[4], "--shard=1/2");
        let cached: BuildTask = serde_json::from_value(
            json!({"name":"cached","command":["sccache","gcc","-c","main.c"],"cacheable":false}),
        )
        .unwrap();
        let spec = resolve(&cached, None, &PolicyLimits::default())
            .unwrap()
            .spec;
        for name in ["sccache", "gcc"] {
            assert!(spec.compatibility.requires.iter().any(|r| r.name == name));
        }
    }
    #[test]
    fn a21_node_partitions_before_file_arguments_and_preserves_version_bounds() {
        let mut task: BuildTask = serde_json::from_value(json!({
            "name":"unit","command":["node","--test","tests/a.test.mjs"],
            "runner":"node","shards":2,"requires":["node>=22"],"cacheable":false
        }))
        .unwrap();
        let shards = expand(std::slice::from_ref(&task)).unwrap();
        assert_eq!(
            shards[1].command,
            ["node", "--test", "--test-shard=2/2", "tests/a.test.mjs"]
        );
        let spec = resolve(&shards[1], None, &PolicyLimits::default())
            .unwrap()
            .spec;
        let requirement = spec
            .compatibility
            .requires
            .iter()
            .find(|r| r.name == "node")
            .unwrap();
        assert_eq!(requirement.version.as_deref(), Some(">=22,>=20.5"));
        task.command.push("--test-shard=1/2".into());
        assert!(expand(std::slice::from_ref(&task)).is_err());
        task.command = vec!["node".into(), "other.mjs".into()];
        assert!(expand(&[task]).is_err());
    }

    #[test]
    fn a40_capabilities_follow_the_actual_subcommand_and_interpreter() {
        for (command, cap) in [
            (json!(["cargo", "fmt"]), "rustfmt"),
            (json!(["cargo", "clippy"]), "clippy"),
            (json!(["python3", "run.py"]), "python"),
        ] {
            let task: BuildTask =
                serde_json::from_value(json!({"name":"check","command":command,"cacheable":false}))
                    .unwrap();
            let spec = resolve(&task, None, &PolicyLimits::default()).unwrap().spec;
            let req = spec
                .compatibility
                .requires
                .iter()
                .find(|r| r.name == cap)
                .unwrap();
            if cap == "python" {
                assert_eq!(req.attributes["command"], "python3");
            }
        }
    }

    #[test]
    fn a21_validate_entire_graph_before_submitting() {
        let mut tasks:Vec<BuildTask>=serde_json::from_value(json!([
            {"name":"link","command":["cc","x.o"],"imports":[{"from":"compile","path":"x.o"}],"priority":"interactive","cacheable":false,"artifacts":["app"]},
            {"name":"compile","command":["cc","-c","x.c"],"cacheable":false,"artifacts":["x.o"]}
        ])).unwrap();
        let ordered = expand(&tasks).unwrap();
        assert_eq!(ordered[0].name, "compile");
        assert_eq!(ordered[0].priority, Some(Priority::Interactive));
        tasks[1].imports.push(Import {
            from: "link".into(),
            path: "app".into(),
        });
        assert!(expand(&tasks).is_err());
        tasks[1].imports.clear();
        tasks[0].imports[0].path = "../outside".into();
        assert!(expand(&tasks).is_err());
    }
}
