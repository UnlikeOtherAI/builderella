//! `plan_job`, `submit_job`, `get_job`, `wait_job`, `cancel_job` and
//! `explain_queue`.

use super::render::{
    self, JOB_SUMMARY_REQUIRED, add_note, failure_fields, failure_lines, job_summary,
    job_summary_properties, message, name, tag,
};
use super::work::{self, Work};
use super::{
    Call, Failure, Output, ToolResult, count_arg, flag_arg, job_id_arg, job_id_schema, text_arg,
};
use crate::ops::{PlanArgs, SubmitArgs};
use crate::sanitize::inline;
use bella_core::CommandId;
use bella_core::api::{JobView, WaitQuery};
use bella_core::job::MachineBlocker;
use serde_json::{Map, Value, json};
use std::time::{Duration, Instant};

const MAX_PLACEMENTS: usize = 25;
const MAX_ISSUES: usize = 10;
const MAX_BLOCKERS: usize = 20;
const MAX_SUGGESTIONS: usize = 10;
const MAX_EXCLUDED: usize = 50;
pub(super) const MAX_WARNINGS: usize = 10;
const MAX_STEPS: usize = 50;
const MAX_ATTEMPTS_SHOWN: usize = 10;

fn object_schema(properties: Map<String, Value>, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": properties,
        "required": required,
    })
}

fn output_schema(properties: Map<String, Value>, required: &[&str]) -> Value {
    json!({"type": "object", "properties": properties, "required": required})
}

fn blocker(blocker: &MachineBlocker) -> Value {
    json!({
        "machine": name(&blocker.machine),
        "code": tag(&blocker.code),
        "message": message(&blocker.message),
        "permanent": blocker.permanent,
    })
}

fn blocker_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "machine": {"type": "string"},
            "code": {"type": "string"},
            "message": {"type": "string"},
            "permanent": {"type": "boolean", "description": "true when waiting cannot fix it."}
        },
        "required": ["machine", "code", "message", "permanent"]
    })
}

// ---------------------------------------------------------------- plan_job

pub(super) fn plan_input() -> Value {
    object_schema(work::properties(), &[])
}

pub(super) fn plan_output() -> Value {
    let properties = json!({
        "feasible": {"type": "boolean", "description": "At least one enrolled machine could ever run this."},
        "eligible_now": {"type": "integer", "description": "Machines that could start it right now."},
        "advice": {"type":"array","items":{"type":"string"}},
        "machines_considered": {"type": "integer"},
        "placements": {
            "type": "array",
            "items": {
                "type": "object",
                "properties": {
                    "machine": {"type": "string"},
                    "machine_id": {"type": "string"},
                    "eligible_now": {"type": "boolean"},
                    "blocker": blocker_schema()
                },
                "required": ["machine", "machine_id", "eligible_now"]
            }
        },
        "placements_omitted": {"type": "integer"},
        "issues": {"type": "array", "items": {"type": "string"}}
    });
    output_schema(
        as_map(properties),
        &[
            "feasible",
            "eligible_now",
            "machines_considered",
            "placements",
            "placements_omitted",
            "issues",
        ],
    )
}

pub(super) fn plan(call: &Call<'_>, arguments: &Map<String, Value>) -> ToolResult {
    let Work {
        workspace,
        recipe,
        command,
        priority,
        placement,
        env,
        resources,
        no_output_timeout_secs,
    } = work::parse(call, arguments)?;
    let response = call.fleet.plan(PlanArgs {
        workspace,
        recipe,
        command,
        priority,
        placement,
        env,
        resources,
        no_output_timeout_secs,
    })?;

    let considered = response.placements.len();
    let eligible = response
        .placements
        .iter()
        .filter(|option| option.eligible_now)
        .count();
    // Machines that can start now are the useful ones; show them first.
    let mut ordered: Vec<_> = response.placements.iter().collect();
    ordered.sort_by_key(|option| !option.eligible_now);

    let mut lines = vec![format!(
        "feasible: {}; {eligible} of {considered} machine(s) could start it now",
        render::yes_no(response.feasible)
    )];
    let mut placements = Vec::new();
    for option in ordered.iter().take(MAX_PLACEMENTS) {
        let machine = name(&option.machine_name);
        let mut entry = Map::new();
        entry.insert("machine".into(), json!(machine));
        entry.insert("machine_id".into(), json!(option.machine_id.as_str()));
        entry.insert("eligible_now".into(), json!(option.eligible_now));
        match &option.blocker {
            Some(reason) => {
                lines.push(format!(
                    "- {machine}: blocked {} ({}): {}",
                    if reason.permanent {
                        "permanently"
                    } else {
                        "for now"
                    },
                    tag(&reason.code),
                    message(&reason.message)
                ));
                entry.insert("blocker".into(), blocker(reason));
            }
            None => lines.push(format!(
                "- {machine}: {}",
                if option.eligible_now {
                    "can start now"
                } else {
                    "not eligible right now"
                }
            )),
        }
        placements.push(Value::Object(entry));
    }
    let omitted = considered.saturating_sub(MAX_PLACEMENTS);
    if omitted > 0 {
        lines.push(format!("({omitted} more machine(s) not shown)"));
    }
    let issues: Vec<String> = response
        .issues
        .iter()
        .take(MAX_ISSUES)
        .map(|issue| message(issue))
        .collect();
    for issue in &issues {
        lines.push(format!("issue: {issue}"));
    }
    lines.push("Nothing was uploaded, queued or reserved.".into());

    let mut fields = Map::new();
    let advice: Vec<_> = response
        .advice
        .iter()
        .take(10)
        .map(|item| message(item))
        .collect();
    lines.extend(advice.iter().cloned());
    fields.insert("advice".into(), json!(advice));
    fields.insert("feasible".into(), json!(response.feasible));
    fields.insert("eligible_now".into(), json!(eligible));
    fields.insert("machines_considered".into(), json!(considered));
    fields.insert("placements".into(), Value::Array(placements));
    fields.insert("placements_omitted".into(), json!(omitted));
    fields.insert("issues".into(), json!(issues));
    Ok(Output::new(lines, fields))
}

// -------------------------------------------------------------- submit_job

pub(super) fn build_input() -> Value {
    let paths = json!({"type":"array","items":{"type":"string","minLength":1},"maxItems":256});
    let task = object_schema(
        as_map(json!({
            "name":{"type":"string","minLength":1,"maxLength":64,"description":"Unique task name, using a-z, digits, underscore and dash."},
            "command":{"type":"array","items":{"type":"string"},"minItems":1,"description":"Program and arguments. Run without a shell."},
            "hosts": {"type":"array","items":{"type":"string"},"description":"Compatible build hosts. Use [\"any\"] (or every working OS) for portable tasks; restrict to a single platform such as [\"linux-x86_64\"] only when there is no other option. Omit to stay on the origin platform."},
            "requires":{"type":"array","items":{"type":"string"},"description":"Required worker capabilities, e.g. node>=22 and pnpm."},
            "inputs":paths, "artifacts":paths,
            "imports":{"type":"array","maxItems":256,"description":"Wait for each producer, then materialize its exact published file at the same relative path.",
                "items":{"type":"object","additionalProperties":false,"required":["from","path"],"properties":{"from":{"type":"string"},"path":{"type":"string"}}}},
            "priority":work::properties()["priority"],
            "cpu":{"type":"number","minimum":0.001}, "memory":{"type":"string"}, "disk":{"type":"string"},
            "timeout":{"type":"string"},"target":{"type":"string"},
            "tokens":{"type":"object","additionalProperties":{"type":"integer","minimum":1}},
            "cacheable":{"type":"boolean","description":"False for fresh checks and every consumer of imports."},
            "cache_context":{"type":"string","minLength":1,"maxLength":256},
            "share":{"type":"boolean","description":"Opt in to sharing an identical running cacheable producer. Detach with the build key."},
            "shards":{"type":"integer","minimum":2,"maximum":128},
            "runner":{"type":"string","enum":["node","playwright","nextest"],"description":"Used with shards. Bella appends runner-native partition flags."}
        })),
        &["name", "command", "cacheable"],
    );
    let component = object_schema(
        as_map(json!({
            "share":{"type":"boolean","description":"Share an identical in-flight cacheable producer."},
            "recipe": {"type":"string","minLength":1,"description":"Named recipe defining this component's execution and captured inputs."},
            "cacheable": {"type":"boolean","description":"Choose true to reuse verified reproducible output, or false to require a fresh execution."},
            "cache_context": {"type":"string","minLength":1,"maxLength":256,"description":"Required only when cacheable. Give the pinned toolchain and other external input versions in at most 256 bytes."}
        })),
        &["recipe", "cacheable"],
    );
    object_schema(
        as_map(json!({
            "workspace":work::properties()["workspace"],
            "priority":work::properties()["priority"],
            "build_key":{"type":"string","minLength":8,"maxLength":128,"description":"Stable key for retrying the same source and selection, including after reconnect. Use a new key for a changed selection."},
            "tasks":{"type":"array","minItems":1,"maxItems":128,"items":task,"description":"One-shot compile, link or test tasks. Use tasks or components."},
            "project":{"type":"string","minLength":1,"description":"Canonical project name when no builderella.toml exists."},
            "components":{"type":"array","minItems":1,"maxItems":32,"items":component,"description":"Independent named recipes from this workspace. Include every component affected by changed shared inputs."}
        })),
        &["build_key"],
    )
}

pub(super) fn plan_build_output() -> Value {
    output_schema(
        as_map(
            json!({"tasks":{"type":"array","items":{"type":"object"}},"feasible":{"type":"boolean"}}),
        ),
        &["tasks", "feasible"],
    )
}

pub(super) fn plan_build(call: &Call<'_>, arguments: &Map<String, Value>) -> ToolResult {
    let workspace = work::workspace(call, arguments)?;
    let mut selection = arguments.clone();
    selection.remove("workspace");
    let build = serde_json::from_value(Value::Object(selection))
        .map_err(|e| Failure::Invalid(e.to_string()))?;
    let mut plans = call.fleet.plan_build(&workspace, build)?;
    let mut lines = Vec::new();
    let feasible = plans
        .iter()
        .all(|p| p.plan.feasible && p.plan.issues.is_empty());
    for item in &mut plans {
        let eligible = item
            .plan
            .placements
            .iter()
            .filter(|p| p.eligible_now)
            .count();
        lines.push(format!("{} — {eligible} eligible now", name(&item.name)));
        item.plan.placements.sort_by_key(|p| !p.eligible_now);
        item.plan.placements.truncate(MAX_PLACEMENTS);
        item.plan.advice.truncate(MAX_WARNINGS);
        for p in &item.plan.placements {
            if let Some(b) = &p.blocker
                && b.code == bella_core::job::QueueReasonCode::MissingCapability
                && lines.len() < 60
            {
                lines.push(format!(
                    "{} — {}",
                    name(&p.machine_name),
                    message(&b.message)
                ));
            }
        }
        for advice in &item.plan.advice {
            if (advice.starts_with("[Over-reserved") || advice.starts_with("[Under-utilized"))
                && lines.len() < 60
            {
                lines.push(format!(
                    "optimization ({}): {}",
                    name(&item.name),
                    message(advice)
                ));
            }
        }
    }
    Ok(Output::new(
        lines,
        as_map(json!({"tasks":plans,"feasible":feasible})),
    ))
}

pub(super) fn status_input() -> Value {
    object_schema(
        as_map(
            json!({"job_ids":{"type":"array","description":"All job IDs from the build receipt, including reused and shared jobs.","items":job_id_schema(),"minItems":1,"maxItems":128}}),
        ),
        &["job_ids"],
    )
}

pub(super) fn status_output() -> Value {
    output_schema(
        as_map(
            json!({"jobs":{"type":"array","items":{"type":"object"}},"settled":{"type":"boolean"},"successful":{"type":"boolean"}}),
        ),
        &["jobs", "settled", "successful"],
    )
}

pub(super) fn status(call: &Call<'_>, arguments: &Map<String, Value>) -> ToolResult {
    let ids: Vec<bella_core::JobId> = serde_json::from_value(arguments["job_ids"].clone())
        .map_err(|_| Failure::Invalid("invalid job id".into()))?;
    let fetched: Vec<Result<JobView, Failure>> = if ids.len() <= 1 {
        let mut out = Vec::with_capacity(ids.len());
        for id in &ids {
            if call.abandoned() {
                return Err(Failure::Abandoned);
            }
            out.push(call.fleet.job(id).map_err(Failure::from));
        }
        out
    } else {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let concurrency = ids.len().min(8);
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        type JobFetchResult = Result<JobView, Failure>;
        let slots: Vec<Mutex<Option<JobFetchResult>>> =
            (0..ids.len()).map(|_| Mutex::new(None)).collect();
        std::thread::scope(|scope| {
            for _ in 0..concurrency {
                let next = &next;
                let stop = &stop;
                let ids = &ids;
                let slots = &slots;
                scope.spawn(move || {
                    loop {
                        if stop.load(Ordering::Acquire) || call.abandoned() {
                            break;
                        }
                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        if idx >= ids.len() {
                            break;
                        }
                        let res = call.fleet.job(&ids[idx]).map_err(Failure::from);
                        if res.is_err() {
                            stop.store(true, Ordering::Release);
                        }
                        if let Ok(mut guard) = slots[idx].lock() {
                            *guard = Some(res);
                        }
                    }
                });
            }
        });
        if call.abandoned() {
            return Err(Failure::Abandoned);
        }
        slots
            .into_iter()
            .map(|slot| {
                slot.into_inner()
                    .ok()
                    .flatten()
                    .unwrap_or(Err(Failure::Abandoned))
            })
            .collect()
    };
    let mut jobs = Vec::with_capacity(ids.len());
    let mut lines = Vec::new();
    let mut settled = true;
    let mut successful = true;
    for (id, job) in ids.into_iter().zip(fetched) {
        let job = job?;
        settled &= job.is_settled();
        successful &= job.is_settled()
            && job.cleanup == bella_core::job::CleanupState::Released
            && job
                .outcome
                .as_ref()
                .is_some_and(bella_core::job::Outcome::is_success);
        lines.push(format!("{} {} {}", name(&job.recipe), id, tag(&job.phase)));
        if let Some(help) = &job.failure_help {
            lines.push(format!(
                "{} — {}",
                name(&help.machine),
                message(&help.message)
            ));
        }
        lines.extend(failure_lines(&job));
        let warnings: Vec<String> = job
            .warnings
            .iter()
            .take(MAX_WARNINGS)
            .map(|warning| message(&warning.line()))
            .collect();
        lines.extend(warnings.iter().map(|warning| format!("warning: {warning}")));
        let hints: Vec<Value> = job
            .optimization_hints
            .iter()
            .take(MAX_WARNINGS)
            .map(render::optimization_hint_value)
            .collect();
        for hint in job.optimization_hints.iter().take(MAX_WARNINGS) {
            lines.push(format!("optimization: {}", message(&hint.line())));
        }
        let mut entry = as_map(
            json!({"job_id":id,"task":name(&job.recipe),"phase":job.phase,"outcome":job.outcome,
            "machine":job.current_attempt().map(|a|name(&a.machine_name)),"cleanup":job.cleanup,"failure_help":job.failure_help,"snapshot_id":job.snapshot_id,"warnings":warnings,"cache_status":job.cache_status,"optimization_hints":hints}),
        );
        entry.extend(failure_fields(&job));
        jobs.push(Value::Object(entry));
    }
    Ok(Output::new(
        lines,
        as_map(json!({"jobs":jobs,"successful":successful,"settled":settled})),
    ))
}

pub(super) fn build_output() -> Value {
    output_schema(
        as_map(json!({
            "source_snapshot_id":{"type":"string"},
            "components":{"type":"array","items":{"type":"object"}},
            "stopped_at":{"type":["string","null"]},
            "error":{"type":["object","null"]},
            "warnings":{"type":"array","items":{"type":"string"},"description":"The controller's warnings across the components, each once, with their fixes: a component no machine can run, machines out of contact, stuck jobs."}
        })),
        &[
            "source_snapshot_id",
            "components",
            "stopped_at",
            "error",
            "warnings",
        ],
    )
}

pub(super) fn build(call: &Call<'_>, arguments: &Map<String, Value>) -> ToolResult {
    let workspace = work::workspace(call, arguments)?;
    let mut selection = arguments.clone();
    selection.remove("workspace");
    let build = serde_json::from_value(Value::Object(selection))
        .map_err(|_| Failure::Invalid("invalid component build selection".into()))?;
    let receipt = call
        .fleet
        .submit_build(&workspace, build, call.config.session.clone())?;
    let mut lines = vec![format!(
        "Source {}. {} component receipts.",
        receipt.source_snapshot_id,
        receipt.components.len()
    )];
    for part in &receipt.components {
        lines.push(format!(
            "{}: {} ({:?})",
            inline(&part.recipe, 128),
            part.job_id,
            part.submission
        ));
    }
    let mut shown_hints = 0usize;
    for part in &receipt.components {
        for item in &part.advice {
            if let Some(hint) = item.strip_prefix("optimize: ")
                && shown_hints < MAX_WARNINGS
            {
                lines.push(format!(
                    "optimization ({}): {}",
                    inline(&part.recipe, 128),
                    message(hint)
                ));
                shown_hints += 1;
            }
        }
    }
    if let Some(recipe) = &receipt.stopped_at {
        lines.push(format!(
            "Stopped at {}. Previously accepted jobs keep their IDs.",
            inline(recipe, 128)
        ));
    }
    let partial = receipt.error.is_some();
    if let Some(error) = &receipt.error {
        lines.push(inline(&error.message, 512));
    }
    let mut output = Output::new(
        lines,
        as_map(
            serde_json::to_value(receipt)
                .map_err(|_| Failure::Other("cannot encode build receipt".into()))?,
        ),
    );
    output.is_error = partial;
    Ok(output)
}

pub(super) fn submit_input() -> Value {
    let mut properties = work::properties();
    properties.insert(
        "idempotency_key".into(),
        json!({
            "type": "string",
            "minLength": 8,
            "maxLength": 128,
            "description": "Optional. Repeating a submission of unchanged files with the same key returns the existing job instead of creating another, which makes a retry after a lost reply safe. Letters, digits, `.`, `_`, `:` and `-` only. A fresh key is generated for each call when omitted."
        }),
    );
    properties.insert("cacheable".into(), json!({"type":"boolean","description":"Choose true only for a reproducible, side-effect-free component with pinned external inputs. False always requests fresh execution and publishes no reusable result."}));
    properties.insert("cache_context".into(), json!({"type":"string","minLength":1,"maxLength":256,"description":"Required with cacheable=true. Non-secret identity of the pinned toolchain, dependencies and other external inputs. Change it when any changes."}));
    object_schema(properties, &["cacheable"])
}

pub(super) fn submit_output() -> Value {
    let properties = json!({
        "job_id": {"type": "string"},
        "phase": {"type": "string"},
        "queue_reason": {
            "type": "object",
            "properties": {"code": {"type": "string"}, "message": {"type": "string"}},
            "required": ["code", "message"]
        },
        "snapshot_id": {"type": "string", "description": "The immutable snapshot that was captured for this job."},
        "submission": {"type":"string","enum":["created","replayed_request","reused_success","unknown"]},
        "source_snapshot_id": {"type":"string","description":"Full source capture before component input selection."},
        "consistency": {"type": "string", "description": "best_effort, filesystem_snapshot or coordinated."},
        "excluded_secrets": {"type": "array", "items": {"type": "string"}, "description": "Paths left out of the snapshot because they match a secret pattern."},
        "excluded_secrets_omitted": {"type": "integer"},
        "warnings": {"type": "array", "items": {"type": "string"}},
        "cache_status": {"type": "string", "description": "result_hit, shared_running, warm_cache, cold_cache, result_cacheable or uncached."},
        "optimization_hints": render::optimization_hints_schema(),
        "idempotency_key": {"type": "string"},
        "last_event": {"type": "integer"},
        "dashboard_url": {"type": "string"},
        "note": {"type": "string"}
    });
    output_schema(
        as_map(properties),
        &[
            "job_id",
            "phase",
            "snapshot_id",
            "consistency",
            "excluded_secrets",
            "excluded_secrets_omitted",
            "warnings",
            "idempotency_key",
            "last_event",
            "note",
        ],
    )
}

const SUBMIT_NOTE: &str = "The job exists but has not finished; this call did not wait for it. Use wait_job to follow it and read_logs for its output.";

pub(super) fn submit(call: &Call<'_>, arguments: &Map<String, Value>) -> ToolResult {
    let idempotency_key = match text_arg(arguments, "idempotency_key") {
        Some(key) => {
            let valid = key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'));
            if !valid {
                return Err(Failure::Invalid(
                    "`idempotency_key` may contain only letters, digits, `.`, `_`, `:` and `-`"
                        .into(),
                ));
            }
            key.to_string()
        }
        None => new_idempotency_key(),
    };
    let Work {
        workspace,
        recipe,
        command,
        priority,
        placement,
        env,
        resources,
        no_output_timeout_secs,
    } = work::parse(call, arguments)?;
    let cache_context = match (
        flag_arg(arguments, "cacheable"),
        text_arg(arguments, "cache_context"),
    ) {
        (Some(false), None) => None,
        (Some(true), Some(value))
            if !value.trim().is_empty()
                && value.len() <= 256
                && !value.chars().any(char::is_control) =>
        {
            Some(value.to_owned())
        }
        _ => {
            return Err(Failure::Invalid(
                "choose cacheable true with a pinned cache_context, or false without a context"
                    .into(),
            ));
        }
    };
    let outcome = call.fleet.submit(SubmitArgs {
        cache_context,
        workspace,
        recipe,
        command,
        priority,
        placement,
        env,
        resources,
        no_output_timeout_secs,
        idempotency_key: idempotency_key.clone(),
        session: call.config.session.clone(),
    })?;

    let job = &outcome.job;
    let id = job.id.as_str();
    let snapshot = outcome.snapshot_id.to_string();
    let consistency = tag(&outcome.consistency);
    let mut fields = Map::new();
    let mut lines = vec![format!("submitted job {id} (phase: {})", tag(&job.phase))];
    fields.insert("job_id".into(), json!(id));
    fields.insert("phase".into(), json!(tag(&job.phase)));
    if let Some(reason) = &job.queue_reason {
        fields.insert("queue_reason".into(), render::queue_reason(reason));
        lines.push(format!(
            "queue: {}: {}",
            tag(&reason.code),
            message(&reason.message)
        ));
    }
    let disposition = job
        .submission
        .map(|kind| tag(&kind))
        .unwrap_or_else(|| "unknown".into());
    fields.insert(
        "source_snapshot_id".into(),
        json!(outcome.source_snapshot_id),
    );
    fields.insert("submission".into(), json!(disposition));
    lines.push(format!("submission: {disposition}"));
    fields.insert("snapshot_id".into(), json!(snapshot));
    fields.insert("consistency".into(), json!(consistency));
    lines.push(format!("snapshot: {snapshot} (consistency: {consistency})"));

    let excluded: Vec<String> = outcome
        .excluded_secrets
        .iter()
        .take(MAX_EXCLUDED)
        .map(|path| inline(path, 200))
        .collect();
    let excluded_omitted = outcome.excluded_secrets.len().saturating_sub(MAX_EXCLUDED);
    if !outcome.excluded_secrets.is_empty() {
        lines.push(format!(
            "left out as secrets ({}): {}{}",
            outcome.excluded_secrets.len(),
            excluded.join(", "),
            if excluded_omitted > 0 { ", ..." } else { "" }
        ));
    }
    fields.insert("excluded_secrets".into(), json!(excluded));
    fields.insert("excluded_secrets_omitted".into(), json!(excluded_omitted));

    let warnings: Vec<String> = outcome
        .warnings
        .iter()
        .take(MAX_WARNINGS)
        .map(|warning| message(warning))
        .collect();
    for warning in &warnings {
        lines.push(format!("warning: {warning}"));
    }
    fields.insert("warnings".into(), json!(warnings));
    if let Some(cache_status) = job.cache_status {
        let status_tag = tag(&cache_status);
        fields.insert("cache_status".into(), json!(status_tag));
        lines.push(format!("cache: {status_tag}"));
    }
    if !job.optimization_hints.is_empty() {
        let hints: Vec<Value> = job
            .optimization_hints
            .iter()
            .take(MAX_WARNINGS)
            .map(render::optimization_hint_value)
            .collect();
        for hint in job.optimization_hints.iter().take(MAX_WARNINGS) {
            lines.push(format!("optimization: {}", message(&hint.line())));
        }
        fields.insert("optimization_hints".into(), Value::Array(hints));
    }

    fields.insert("idempotency_key".into(), json!(idempotency_key));
    lines.push(format!("idempotency_key: {idempotency_key}"));
    fields.insert("last_event".into(), json!(job.last_event));
    if let Some(link) = render::dashboard_link(call.config, id) {
        lines.push(format!("dashboard: {link}"));
        fields.insert("dashboard_url".into(), json!(link));
    }
    let note = if job.is_settled() {
        "Existing terminal job returned. Inspect its outcome with get_job and retrieve its artifacts with get_artifacts."
    } else {
        SUBMIT_NOTE
    };
    lines.push(note.into());
    fields.insert("note".into(), json!(note));
    Ok(Output::new(lines, fields))
}

/// A key that is unique per call: a time-ordered random identifier from
/// `bella-core`, re-labelled so it cannot be mistaken for an entity id.
fn new_idempotency_key() -> String {
    let id = CommandId::generate();
    let unique = id.as_str().rsplit('_').next().unwrap_or(id.as_str());
    format!("mcp-{unique}")
}

// ----------------------------------------------------------------- get_job

pub(super) fn get_input() -> Value {
    let properties = json!({
        "job_id": job_id_schema(),
        "verbose": {
            "type": "boolean",
            "description": "Also list the current attempt's steps and earlier attempts. Default false."
        }
    });
    object_schema(as_map(properties), &["job_id"])
}

fn job_output_schema(extra: Value, extra_required: &[&str]) -> Value {
    let mut properties = job_summary_properties();
    properties.extend(as_map(extra));
    let mut required: Vec<&str> = JOB_SUMMARY_REQUIRED.to_vec();
    required.extend_from_slice(extra_required);
    output_schema(properties, &required)
}

pub(super) fn get_output() -> Value {
    job_output_schema(
        json!({
            "steps": {
                "type": "array",
                "description": "With `verbose`: steps of the current attempt.",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "kind": {"type": "string"},
                        "state": {"type": "string"},
                        "exit_code": {"type": "integer"}
                    },
                    "required": ["name", "kind", "state"]
                }
            },
            "attempt_history": {
                "type": "array",
                "description": "With `verbose`: the most recent attempts, oldest first.",
                "items": {
                    "type": "object",
                    "properties": {
                        "generation": {"type": "integer"},
                        "machine": {"type": "string"},
                        "phase": {"type": "string"},
                        "outcome": {"type": "string"},
                        "cleanup": {"type": "string"},
                        "uncertain": {"type": "boolean"}
                    },
                    "required": ["generation", "machine", "phase", "cleanup", "uncertain"]
                }
            }
        }),
        &[],
    )
}

pub(super) fn get(call: &Call<'_>, arguments: &Map<String, Value>) -> ToolResult {
    let id = job_id_arg(arguments)?;
    let job = call.fleet.job(&id)?;
    let (mut fields, mut lines) = job_summary(&job, call.config);
    if flag_arg(arguments, "verbose") == Some(true) {
        add_detail(&job, &mut fields, &mut lines);
    }
    Ok(Output::new(lines, fields))
}

fn add_detail(job: &JobView, fields: &mut Map<String, Value>, lines: &mut Vec<String>) {
    if let Some(current) = job.current_attempt() {
        let mut steps = Vec::new();
        for step in current.steps.iter().take(MAX_STEPS) {
            let mut entry = Map::new();
            entry.insert("name".into(), json!(name(&step.name)));
            entry.insert("kind".into(), json!(tag(&step.kind)));
            entry.insert("state".into(), json!(tag(&step.state)));
            let mut line = format!(
                "step `{}` ({}): {}",
                name(&step.name),
                tag(&step.kind),
                tag(&step.state)
            );
            if let Some(code) = step.exit_code {
                entry.insert("exit_code".into(), json!(code));
                line.push_str(&format!(", exit code {code}"));
            }
            lines.push(line);
            steps.push(Value::Object(entry));
        }
        if current.steps.len() > MAX_STEPS {
            lines.push(format!(
                "({} more step(s) not shown)",
                current.steps.len() - MAX_STEPS
            ));
        }
        fields.insert("steps".into(), Value::Array(steps));
    }

    let mut attempts: Vec<_> = job.attempts.iter().collect();
    attempts.sort_by_key(|attempt| attempt.generation);
    let skipped = attempts.len().saturating_sub(MAX_ATTEMPTS_SHOWN);
    let mut history = Vec::new();
    for attempt in attempts.into_iter().skip(skipped) {
        let mut entry = Map::new();
        entry.insert("generation".into(), json!(attempt.generation));
        entry.insert("machine".into(), json!(name(&attempt.machine_name)));
        entry.insert("phase".into(), json!(tag(&attempt.phase)));
        let outcome = attempt.outcome.as_ref().map(outcome_type);
        if let Some(outcome) = &outcome {
            entry.insert("outcome".into(), json!(outcome));
        }
        entry.insert("cleanup".into(), json!(tag(&attempt.cleanup)));
        entry.insert("uncertain".into(), json!(attempt.uncertain));
        lines.push(format!(
            "attempt {} on {}: {}, outcome {}, cleanup {}{}",
            attempt.generation,
            name(&attempt.machine_name),
            tag(&attempt.phase),
            outcome.as_deref().unwrap_or("not known"),
            tag(&attempt.cleanup),
            if attempt.uncertain { ", uncertain" } else { "" }
        ));
        history.push(Value::Object(entry));
    }
    fields.insert("attempt_history".into(), Value::Array(history));
}

fn outcome_type(outcome: &bella_core::job::Outcome) -> String {
    serde_json::to_value(outcome)
        .ok()
        .and_then(|value| {
            value
                .get("type")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "unknown".into())
}

// ---------------------------------------------------------------- wait_job

pub(super) fn wait_input() -> Value {
    let properties = json!({
        "job_id": job_id_schema(),
        "timeout_seconds": {
            "type": "integer",
            "minimum": 0,
            "maximum": 86400,
            "description": "Longest time to block. Capped by the server (50 seconds by default); omit to wait up to that cap. 0 returns the current state at once."
        },
        "after_event": {
            "type": "integer",
            "minimum": 0,
            "description": "A `last_event` value from an earlier result: return as soon as the job has a newer event. Without it, return only when the outcome is known."
        }
    });
    object_schema(as_map(properties), &["job_id"])
}

pub(super) fn wait_output() -> Value {
    job_output_schema(
        json!({
            "timed_out": {
                "type": "boolean",
                "description": "true when the wait ended without what was waited for. The job was not cancelled."
            },
            "waited_seconds": {"type": "integer", "description": "The limit that applied to this wait."}
        }),
        &["timed_out", "waited_seconds"],
    )
}

pub(super) fn wait(call: &Call<'_>, arguments: &Map<String, Value>) -> ToolResult {
    let id = job_id_arg(arguments)?;
    let cap = call.config.max_wait;
    let limit = match count_arg(arguments, "timeout_seconds") {
        Some(seconds) => Duration::from_secs(seconds).min(cap),
        None => cap,
    };
    let after_event = count_arg(arguments, "after_event");
    let deadline = Instant::now() + limit;

    // Prefer a single abortable HTTP long-poll when supported; fall back to
    // sliced polls for implementations (e.g. test fakes) without cancellation.
    // Neither ever cancels the job.
    let abandoned = || call.abandoned();
    let response = loop {
        if call.abandoned() {
            return Err(Failure::Abandoned);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if let Some(result) = call.fleet.wait_cancellable(
            &id,
            WaitQuery {
                timeout_ms: Some(remaining.as_millis().min(u128::from(u64::MAX)) as u64),
                after_event,
            },
            &abandoned,
        ) {
            let Some(response) = result? else {
                return Err(Failure::Abandoned);
            };
            break response;
        }
        let slice = remaining.min(call.config.wait_slice);
        let started = Instant::now();
        let response = call.fleet.wait(
            &id,
            WaitQuery {
                timeout_ms: Some(slice.as_millis().min(u128::from(u64::MAX)) as u64),
                after_event,
            },
        )?;
        if !response.timed_out || remaining <= slice {
            break response;
        }
        // An implementation that answers early must not turn this into a
        // busy loop.
        let unused = slice.saturating_sub(started.elapsed());
        if unused > Duration::from_millis(5) {
            std::thread::sleep(unused.min(Duration::from_millis(50)));
        }
    };
    if call.abandoned() {
        return Err(Failure::Abandoned);
    }

    let (mut fields, mut lines) = job_summary(&response.job, call.config);
    fields.insert("timed_out".into(), json!(response.timed_out));
    fields.insert("waited_seconds".into(), json!(limit.as_secs()));
    if response.timed_out {
        lines.insert(
            1,
            format!("timed_out: yes (waited up to {} s)", limit.as_secs()),
        );
        add_note(
            &mut fields,
            &mut lines,
            &format!(
                "The wait timed out; the job was NOT cancelled and keeps running. Call wait_job again (with after_event {} to wake at the next state change).",
                response.job.last_event
            ),
        );
    } else {
        lines.insert(1, "timed_out: no".into());
        if response.job.outcome.is_some() && !response.job.is_settled() {
            add_note(
                &mut fields,
                &mut lines,
                "The outcome is known, but cleanup has not finished, so the job's resources are not released yet.",
            );
        }
    }
    Ok(Output::new(lines, fields))
}

// -------------------------------------------------------------- cancel_job

pub(super) fn cancel_input() -> Value {
    object_schema(
        as_map(
            json!({"job_id": job_id_schema(), "replacement_job_id":job_id_schema(),
        "build_key":{"type":"string","minLength":8,"maxLength":128,"description":"For shared execution, detach this subscription. Only the last subscriber requests cancellation."},
        "confirmed_no_consumers":{"type":"boolean","description":"Required true for replacement after checking downstream consumers of the old revision."}}),
        ),
        &["job_id"],
    )
}

pub(super) fn cancel_output() -> Value {
    job_output_schema(
        json!({
            "detached":{"type":"boolean","description":"This subscription ended while the shared execution continues."},
            "cancel_accepted": {
                "type": "boolean",
                "description": "The fleet accepted the request. It does not mean the job has stopped."
            }
        }),
        &["cancel_accepted"],
    )
}

pub(super) fn cancel(call: &Call<'_>, arguments: &Map<String, Value>) -> ToolResult {
    let id = job_id_arg(arguments)?;
    let replacement = text_arg(arguments, "replacement_job_id")
        .map(str::parse)
        .transpose()
        .map_err(|_| Failure::Invalid("invalid replacement job ID".into()))?;
    let confirmed = flag_arg(arguments, "confirmed_no_consumers").unwrap_or(false);
    if replacement.is_some() != confirmed {
        return Err(Failure::Invalid(
            "replacement_job_id and confirmed_no_consumers=true must be given together".into(),
        ));
    }
    let guard = bella_core::api::SessionCancellation {
        build_key: text_arg(arguments, "build_key").map(str::to_owned),
        session_id: call.config.session.id.clone(),
        replacement,
        confirmed_no_consumers: confirmed,
    };
    let job = call.fleet.cancel(&id, &guard)?;
    let (mut fields, mut lines) = job_summary(&job, call.config);
    fields.insert("cancel_accepted".into(), json!(true));
    fields.insert("detached".into(), json!(false));
    if guard.build_key.is_some() && !job.cancel_requested && !job.is_settled() {
        fields.insert("detached".into(), json!(true));
        lines.insert(
            1,
            "Subscription detached. Other consumers still need the job.".into(),
        );
        return Ok(Output::new(lines, fields));
    }
    lines.insert(1, "cancel request accepted".into());
    let note = if job.is_settled() {
        "The job is finished and its resources are released."
    } else {
        "Cancellation was requested, not completed: processes may still be running and the job's resources stay reserved until cleanup is confirmed. Do not assume the capacity is free. Follow it with wait_job or get_job until resources_released is true."
    };
    add_note(&mut fields, &mut lines, note);
    Ok(Output::new(lines, fields))
}

// ----------------------------------------------------------- explain_queue

pub(super) fn explain_input() -> Value {
    object_schema(as_map(json!({"job_id": job_id_schema()})), &["job_id"])
}

pub(super) fn explain_output() -> Value {
    let properties = json!({
        "job_id": {"type": "string"},
        "phase": {"type": "string"},
        "reason": {
            "type": "object",
            "properties": {"code": {"type": "string"}, "message": {"type": "string"}},
            "required": ["code", "message"]
        },
        "position": {"type": "integer", "description": "Position among queued jobs, starting at 1."},
        "hard_blockers": {
            "type": "array",
            "description": "Machines that can never run the job as specified.",
            "items": blocker_schema()
        },
        "temporary_blockers": {
            "type": "array",
            "description": "Machines that cannot take the job right now.",
            "items": blocker_schema()
        },
        "blockers_omitted": {"type": "integer"},
        "suggestions": {"type": "array", "items": {"type": "string"}},
        "note": {"type": "string"}
    });
    output_schema(
        as_map(properties),
        &[
            "job_id",
            "phase",
            "reason",
            "hard_blockers",
            "temporary_blockers",
            "blockers_omitted",
            "suggestions",
            "note",
        ],
    )
}

const EXPLAIN_NOTE: &str = "Suggestions are not applied automatically. Waiting needs no action; anything that changes policy or capacity is the user's decision.";

pub(super) fn explain(call: &Call<'_>, arguments: &Map<String, Value>) -> ToolResult {
    let id = job_id_arg(arguments)?;
    let response = call.fleet.explain(&id)?;
    let reason = &response.reason;

    let mut fields = Map::new();
    let mut lines = vec![format!(
        "job {}: phase {}",
        response.job_id,
        tag(&response.phase)
    )];
    fields.insert("job_id".into(), json!(response.job_id.as_str()));
    fields.insert("phase".into(), json!(tag(&response.phase)));
    fields.insert("reason".into(), render::queue_reason(reason));
    lines.push(format!(
        "reason: {}: {}",
        tag(&reason.code),
        message(&reason.message)
    ));
    if let Some(position) = response.position {
        fields.insert("position".into(), json!(position));
        lines.push(format!("position in queue: {position}"));
    }

    let mut hard = Vec::new();
    let mut temporary = Vec::new();
    let mut omitted = 0usize;
    for entry in &reason.blockers {
        let list = if entry.permanent {
            &mut hard
        } else {
            &mut temporary
        };
        if list.len() < MAX_BLOCKERS {
            list.push(entry);
        } else {
            omitted += 1;
        }
    }
    for (label, list) in [
        ("cannot run it as specified", &hard),
        ("blocked for now", &temporary),
    ] {
        for entry in list {
            lines.push(format!(
                "- {} {label} ({}): {}",
                name(&entry.machine),
                tag(&entry.code),
                message(&entry.message)
            ));
        }
    }
    if omitted > 0 {
        lines.push(format!("({omitted} more blocker(s) not shown)"));
    }
    fields.insert(
        "hard_blockers".into(),
        Value::Array(hard.iter().map(|entry| blocker(entry)).collect()),
    );
    fields.insert(
        "temporary_blockers".into(),
        Value::Array(temporary.iter().map(|entry| blocker(entry)).collect()),
    );
    fields.insert("blockers_omitted".into(), json!(omitted));

    let suggestions: Vec<String> = response
        .suggestions
        .iter()
        .take(MAX_SUGGESTIONS)
        .map(|suggestion| message(suggestion))
        .collect();
    for suggestion in &suggestions {
        lines.push(format!("suggestion: {suggestion}"));
    }
    fields.insert("suggestions".into(), json!(suggestions));
    lines.push(format!("note: {EXPLAIN_NOTE}"));
    fields.insert("note".into(), json!(EXPLAIN_NOTE));
    Ok(Output::new(lines, fields))
}

fn as_map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_keys_are_unique_and_header_safe() {
        let first = new_idempotency_key();
        let second = new_idempotency_key();
        assert_ne!(first, second);
        assert!(first.starts_with("mcp-") && first.len() == 36, "{first}");
        assert!(first.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    }
}
