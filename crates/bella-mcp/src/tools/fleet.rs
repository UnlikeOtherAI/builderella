//! `list_fleet`: a compact view of every machine.

use super::render::{
    bytes, cpus, message, name, optimization_hint_value, optimization_hints_schema, tag, yes_no,
};
use super::{Call, Output, ToolResult};
use bella_core::api::MachineView;
use serde_json::{Map, Value, json};

/// Most machines listed in one result.
const MAX_MACHINES: usize = 40;
const MAX_FLAGS: usize = 12;
const MAX_TOKENS: usize = 8;

pub(super) fn input() -> Value {
    json!({"type": "object", "additionalProperties": false, "properties": {}})
}

pub(super) fn output() -> Value {
    let amounts = |unit: &str| {
        json!({
            "type": "object",
            "description": format!("{unit}. `free` is what managed work could still be given right now."),
            "required": ["ceiling", "reserved", "free"],
            "properties": {
                "ceiling": {"type": "number", "description": "Upper bound for managed work on this machine."},
                "reserved": {"type": "number", "description": "Held by reservations, including uncertain and quarantined ones."},
                "free": {"type": "number"}
            }
        })
    };
    let machine = json!({
        "type": "object",
        "required": ["name", "id", "platform", "os_version", "profile", "lifecycle", "connected", "accepts_builds", "flags", "cpus", "memory_bytes", "enforcement", "active_attempts"],
        "properties": {
            "name": {"type": "string"},
            "id": {"type": "string"},
            "platform": {"type": "string", "description": "For example `macos-aarch64`."},
            "os_version": {"type": "string"},
            "profile": {"type": "string"},
            "lifecycle": {"type": "string"},
            "connected": {"type": "boolean"},
            "accepts_builds": {"type": "boolean"},
            "dedicated_to": {"type": "array", "items": {"type": "string"}, "description": "When present, this machine only accepts matching workloads (or jobs explicitly pinned to it)."},
            "prefer_workloads": {"type": "array", "items": {"type": "string"}, "description": "When present, matching workloads have admission priority on this machine while other compatible jobs may still overflow when idle."},
            "flags": {"type": "array", "items": {"type": "string"}, "description": "Conditions that currently limit the machine, such as draining, on_battery or stale."},
            "cpus": amounts("CPUs"),
            "memory_bytes": amounts("Bytes of memory"),
            "tokens_free": {"type": "object", "description": "Free countable resources such as simulators, by name."},
            "disk_bytes": {
                "type": "object",
                "description": "The work volume as last reported by the worker, and the free space it always keeps (the floor); below the floor the machine takes no new work.",
                "properties": {
                    "free": {"type": "integer"},
                    "total": {"type": "integer"},
                    "floor": {"type": "integer"}
                }
            },
            "enforcement": {
                "type": "object",
                "description": "How strongly limits are enforced here: none, advisory, bounded_guest or hard.",
                "required": ["cpu", "memory", "process_tree", "verified"],
                "properties": {
                    "cpu": {"type": "string"},
                    "memory": {"type": "string"},
                    "process_tree": {"type": "string"},
                    "verified": {"type": "boolean", "description": "The controls were exercised by a self-test, not just detected."}
                }
            },
            "active_attempts": {"type": "integer"},
            "external_exclusive": {"type": "boolean", "description": "True when the whole machine is currently reserved for external workloads outside Builderella."},
            "external_reserved": {
                "type": "object",
                "description": "Capacity currently withheld by active external reservations on this machine.",
                "properties": {
                    "cpus": {"type": "number"},
                    "memory_bytes": {"type": "integer"},
                    "disk_bytes": {"type": "integer"},
                    "count": {"type": "integer"}
                }
            },
            "adaptive": {
                "type": "object",
                "description": "Learned load state: rolling average live CPU %, the CPU cap % (lowered after unresponsiveness) and the memory cap % (lowered after the machine ran short of memory and had to pause a job that was within its reservation). Clean runs raise both.",
                "properties": {
                    "cpu_scale_percent": {"type": "integer"},
                    "memory_scale_percent": {"type": "integer"},
                    "evictions": {"type": "integer"},
                    "avg_cpu_percent": {"type": "integer"},
                    "clean_runs": {"type": "integer"},
                    "distress_events": {"type": "integer"},
                    "last_distress_reason": {"type": "string"}
                }
            }
        }
    });
    json!({
        "type": "object",
        "required": ["controller_version", "reconciling", "queued", "running", "environments", "machine_count", "machines", "machines_omitted", "warnings"],
        "properties": {
            "controller_version": {"type": "string"},
            "reconciling": {"type": "boolean", "description": "The controller is reconciling after a start and is not dispatching yet."},
            "queued": {"type": "integer"},
            "running": {"type": "integer"},
            "environments": {"type": "integer"},
            "machine_count": {"type": "integer"},
            "machines": {
                "type": "array",
                "items": machine
            },
            "machines_omitted": {"type": "integer"},
            "warnings": {"type": "array", "items": {"type": "string"}, "description": "Queued jobs that cannot make progress and machines out of contact, each with its fix."},
            "optimization_hints": optimization_hints_schema()
        }
    })
}

fn machine(view: &MachineView) -> (Value, String) {
    let label = name(&view.name);
    let platform = view.inventory.os.platform.to_string();
    let capacity = if view.external_exclusive {
        bella_core::resources::ResourceVector::ZERO
    } else {
        let capped = bella_core::resources::ResourceVector {
            cpu_milli: view
                .managed_ceiling
                .cpu_milli
                .saturating_sub(view.external_reserved.cpu_milli),
            memory_bytes: view
                .managed_ceiling
                .memory_bytes
                .saturating_sub(view.external_reserved.memory_bytes),
            disk_bytes: view
                .managed_ceiling
                .disk_bytes
                .saturating_sub(view.external_reserved.disk_bytes),
            tokens: view.managed_ceiling.tokens.clone(),
        };
        let mut cap = match &view.effective_budget {
            Some(budget) => capped.min(budget),
            None => capped,
        };
        if view.external_reserved.disk_bytes > 0 && view.managed_ceiling.disk_bytes == u64::MAX {
            cap.disk_bytes = cap
                .disk_bytes
                .saturating_sub(view.external_reserved.disk_bytes);
        }
        cap
    };
    let free = capacity.saturating_sub(&view.reserved);
    let flags: Vec<String> = view.flags.iter().take(MAX_FLAGS).map(tag).collect();
    let enforcement = &view.enforcement;

    let accepts_builds =
        view.lifecycle == bella_core::machine::MachineLifecycle::Ready && view.policy.accept_builds;

    let mut entry = Map::new();
    entry.insert("name".into(), json!(label));
    entry.insert("id".into(), json!(view.id.as_str()));
    entry.insert("platform".into(), json!(platform));
    entry.insert(
        "os_version".into(),
        json!(name(&view.inventory.os.os_version)),
    );
    entry.insert("profile".into(), json!(tag(&view.policy.profile)));
    entry.insert("lifecycle".into(), json!(tag(&view.lifecycle)));
    entry.insert("connected".into(), json!(view.connected));
    entry.insert("accepts_builds".into(), json!(accepts_builds));
    if !view.policy.dedicated_to.is_empty() {
        let rules: Vec<String> = view
            .policy
            .dedicated_to
            .iter()
            .map(ToString::to_string)
            .collect();
        entry.insert("dedicated_to".into(), json!(rules));
    }
    if !view.policy.prefer_workloads.is_empty() {
        let rules: Vec<String> = view
            .policy
            .prefer_workloads
            .iter()
            .map(ToString::to_string)
            .collect();
        entry.insert("prefer_workloads".into(), json!(rules));
    }
    entry.insert("flags".into(), json!(flags));
    entry.insert(
        "cpus".into(),
        json!({
            "ceiling": cpus(view.managed_ceiling.cpu_milli),
            "reserved": cpus(view.reserved.cpu_milli),
            "free": cpus(free.cpu_milli),
        }),
    );
    entry.insert(
        "memory_bytes".into(),
        json!({
            "ceiling": view.managed_ceiling.memory_bytes,
            "reserved": view.reserved.memory_bytes,
            "free": free.memory_bytes,
        }),
    );
    if let Some(telemetry) = &view.telemetry {
        entry.insert(
            "disk_bytes".into(),
            json!({
                "free": telemetry.disk_free_bytes,
                "total": telemetry.disk_total_bytes,
                "floor": view.policy.disk_floor_bytes(telemetry.disk_total_bytes),
            }),
        );
    }
    if !free.tokens.is_empty() {
        let tokens: Map<String, Value> = free
            .tokens
            .iter()
            .take(MAX_TOKENS)
            .map(|(token, count)| (name(token), json!(count)))
            .collect();
        entry.insert("tokens_free".into(), Value::Object(tokens));
    }
    entry.insert(
        "enforcement".into(),
        json!({
            "cpu": tag(&enforcement.cpu),
            "memory": tag(&enforcement.memory),
            "process_tree": tag(&enforcement.process_tree),
            "verified": enforcement.verified,
        }),
    );
    entry.insert("active_attempts".into(), json!(view.attempts.len()));
    if view.external_exclusive {
        entry.insert("external_exclusive".into(), json!(true));
    }
    if !view.external_reservations.is_empty() || !view.external_reserved.is_zero() {
        entry.insert(
            "external_reserved".into(),
            json!({
                "cpus": cpus(view.external_reserved.cpu_milli),
                "memory_bytes": view.external_reserved.memory_bytes,
                "disk_bytes": view.external_reserved.disk_bytes,
                "count": view.external_reservations.len(),
            }),
        );
    }
    let adaptive_note = if let Some(adaptive) = &view.adaptive {
        let mut obj = Map::new();
        obj.insert(
            "cpu_scale_percent".into(),
            json!(adaptive.cpu_scale_bps / 100),
        );
        obj.insert(
            "memory_scale_percent".into(),
            json!(adaptive.memory_scale_bps / 100),
        );
        obj.insert("evictions".into(), json!(adaptive.evictions));
        obj.insert("avg_cpu_percent".into(), json!(adaptive.avg_cpu_percent));
        obj.insert("clean_runs".into(), json!(adaptive.clean_runs));
        obj.insert("distress_events".into(), json!(adaptive.distress_events));
        if let Some(reason) = &adaptive.last_distress_reason {
            obj.insert("last_distress_reason".into(), json!(reason));
        }
        entry.insert("adaptive".into(), Value::Object(obj));
        let memory = if adaptive.memory_scale_bps < 10_000 {
            format!(
                ", memory cap {}% after it ran short",
                adaptive.memory_scale_bps / 100
            )
        } else {
            String::new()
        };
        if adaptive.cpu_scale_bps < 10_000 {
            format!(
                "; live cpu {}%, adaptive cap {}%{memory}",
                adaptive.avg_cpu_percent,
                adaptive.cpu_scale_bps / 100
            )
        } else if view.telemetry.is_some() || !memory.is_empty() {
            format!("; live cpu {}%{memory}", adaptive.avg_cpu_percent)
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    let policy_note = match (
        view.policy.dedicated_to.is_empty(),
        view.policy.prefer_workloads.is_empty(),
    ) {
        (true, true) => String::new(),
        (false, true) => format!(" (dedicated to {})", view.policy.dedication_summary()),
        (true, false) => format!(" (prefers {})", view.policy.preference_summary()),
        (false, false) => format!(
            " (dedicated to {}; prefers {})",
            view.policy.dedication_summary(),
            view.policy.preference_summary()
        ),
    };
    let external_note = if view.external_exclusive {
        " [reserved externally: whole machine]".to_string()
    } else if !view.external_reserved.is_zero() {
        format!(
            " [reserved externally: {:.1} CPUs, {}]",
            cpus(view.external_reserved.cpu_milli),
            bytes(view.external_reserved.memory_bytes)
        )
    } else {
        String::new()
    };
    let line = format!(
        "- {label} [{platform} {}] {}{}, {}{policy_note}{external_note}; cpu free {:.1} of {:.1} ({:.1} reserved){adaptive_note}; memory free {} of {} ({} reserved); enforcement cpu={} memory={} tree={}{}; flags: {}; active attempts: {}",
        name(&view.inventory.os.os_version),
        tag(&view.lifecycle),
        if view.connected {
            ", connected"
        } else {
            ", NOT connected"
        },
        if accepts_builds {
            "accepts builds"
        } else {
            "does not accept builds"
        },
        cpus(free.cpu_milli),
        cpus(view.managed_ceiling.cpu_milli),
        cpus(view.reserved.cpu_milli),
        bytes(free.memory_bytes),
        bytes(view.managed_ceiling.memory_bytes),
        bytes(view.reserved.memory_bytes),
        tag(&enforcement.cpu),
        tag(&enforcement.memory),
        tag(&enforcement.process_tree),
        if enforcement.verified {
            " (verified)"
        } else {
            " (not verified)"
        },
        if flags.is_empty() {
            "none".to_string()
        } else {
            flags.join(", ")
        },
        view.attempts.len(),
    );
    (Value::Object(entry), line)
}

pub(super) fn list(call: &Call<'_>, _arguments: &Map<String, Value>) -> ToolResult {
    let overview = call.fleet.fleet()?;
    let count = overview.machines.len();
    let mut lines = vec![format!(
        "fleet: {count} machine(s); queued {}, running {}, environments {}; controller {}; reconciling: {}",
        overview.queued,
        overview.running,
        overview.environments,
        name(&overview.controller_version),
        yes_no(overview.reconciling)
    )];
    let mut machines = Vec::new();
    for view in overview.machines.iter().take(MAX_MACHINES) {
        let (entry, line) = machine(view);
        machines.push(entry);
        lines.push(line);
    }
    let omitted = count.saturating_sub(MAX_MACHINES);
    if omitted > 0 {
        lines.push(format!("({omitted} more machine(s) not shown)"));
    }
    if overview.reconciling {
        lines.push(
            "The controller is reconciling after a restart and is not starting new work yet."
                .into(),
        );
    }
    let warnings: Vec<String> = overview
        .warnings
        .iter()
        .take(super::jobs::MAX_WARNINGS)
        .map(|warning| message(&warning.line()))
        .collect();
    lines.extend(warnings.iter().map(|warning| format!("warning: {warning}")));
    let optimization_hints: Vec<Value> = overview
        .optimization_hints
        .iter()
        .take(super::jobs::MAX_WARNINGS)
        .map(optimization_hint_value)
        .collect();
    for hint in overview
        .optimization_hints
        .iter()
        .take(super::jobs::MAX_WARNINGS)
    {
        lines.push(format!("optimization: {}", message(&hint.line())));
    }

    let mut fields = Map::new();
    fields.insert(
        "controller_version".into(),
        json!(name(&overview.controller_version)),
    );
    fields.insert("reconciling".into(), json!(overview.reconciling));
    fields.insert("queued".into(), json!(overview.queued));
    fields.insert("running".into(), json!(overview.running));
    fields.insert("environments".into(), json!(overview.environments));
    fields.insert("machine_count".into(), json!(count));
    fields.insert("machines".into(), Value::Array(machines));
    fields.insert("machines_omitted".into(), json!(omitted));
    fields.insert("warnings".into(), json!(warnings));
    if !optimization_hints.is_empty() {
        fields.insert(
            "optimization_hints".into(),
            Value::Array(optimization_hints),
        );
    }
    Ok(Output::new(lines, fields))
}

const REPORT_PAGE: usize = 20;

pub(super) fn reports_input() -> Value {
    json!({"type":"object","additionalProperties":false,"properties":{
        "offset":{"type":"integer","minimum":0,"description":"Pass next_offset from the previous page of current findings."}
    }})
}

pub(super) fn reports_output() -> Value {
    json!({"type":"object","properties":{
        "findings":{"type":"array","items":{"type":"object","required":["job_id","project","recipe","machine","kind","message"],
            "properties":{"job_id":{"type":"string"},"project":{"type":"string"},"recipe":{"type":"string"},"machine":{"type":"string"},
                "attempt_id":{"type":["string","null"]},"kind":{"type":"string"},"message":{"type":"string"}}}},
        "total":{"type":"integer"},"next_offset":{"type":"integer"}
    },"required":["findings","total"]})
}

fn report_page(report: bella_core::api::FleetReports, offset: usize) -> Output {
    let total = report.findings.len();
    let mut lines = Vec::new();
    let mut findings = Vec::new();
    for finding in report.findings.into_iter().skip(offset).take(REPORT_PAGE) {
        let machine = name(&finding.machine);
        let message = super::render::message(&finding.message);
        lines.push(format!("{} on {machine}: {message}", finding.job_id));
        findings.push(
            json!({"job_id":finding.job_id,"attempt_id":finding.attempt_id,
            "project":name(&finding.project),"recipe":name(&finding.recipe),"machine":machine,
            "kind":finding.kind,"message":message}),
        );
    }
    if lines.is_empty() {
        lines.push(
            if total == 0 {
                "No active job findings."
            } else {
                "No findings on this page."
            }
            .into(),
        );
    }
    let mut fields = Map::new();
    let next = offset.saturating_add(findings.len());
    if next < total {
        fields.insert("next_offset".into(), json!(next));
        lines.push(format!("More findings are available from offset {next}."));
    }
    fields.insert("total".into(), json!(total));
    fields.insert("findings".into(), Value::Array(findings));
    Output::new(lines, fields)
}

pub(super) fn reports(call: &Call<'_>, arguments: &Map<String, Value>) -> ToolResult {
    let offset = super::count_arg(arguments, "offset").unwrap_or_default();
    Ok(report_page(
        call.fleet.reports()?,
        usize::try_from(offset).unwrap_or(usize::MAX),
    ))
}

#[cfg(test)]
mod report_tests {
    use super::*;
    use bella_core::JobId;
    use bella_core::api::{FindingKind, FleetReports, JobFinding};

    #[test]
    fn reports_bound_both_representations_and_page_to_the_last_finding() {
        let report = FleetReports {
            findings: (0..=REPORT_PAGE)
                .map(|i| JobFinding {
                    job_id: JobId::derive(&i.to_le_bytes()),
                    project: "web".into(),
                    recipe: "test".into(),
                    machine: format!("worker-{i}"),
                    attempt_id: None,
                    kind: FindingKind::MissingDependency,
                    message: "x".repeat(2000),
                })
                .collect(),
        };
        let first = report_page(report.clone(), 0);
        let rows = first.structured["findings"].as_array().unwrap();
        assert_eq!(rows.len(), REPORT_PAGE);
        assert!(
            rows[0]["message"].as_str().unwrap().chars().count()
                <= super::super::render::MAX_MESSAGE_CHARS + 1
        );
        assert!(!first.text.contains(&"x".repeat(500)));
        assert_eq!(first.structured["next_offset"], REPORT_PAGE);
        let last = report_page(report, REPORT_PAGE);
        assert_eq!(
            last.structured["findings"][0]["machine"],
            format!("worker-{REPORT_PAGE}")
        );
        assert!(last.structured.get("next_offset").is_none());
    }

    #[test]
    fn retired_machines_never_report_accepts_builds() {
        use bella_core::MachineId;
        use bella_core::machine::{
            Hardware, Inventory, LocalControl, MachineLifecycle, MachinePolicy, MachineProfile,
            OsInfo,
        };
        use bella_core::platform::Platform;
        use bella_core::resources::{Enforcement, EnforcementReport, ResourceVector};

        let mut policy = MachinePolicy::defaults_for(MachineProfile::DedicatedBuilder);
        policy.accept_builds = true;
        let view = MachineView {
            id: MachineId::derive(b"retired-machine"),
            name: "old-linux".into(),
            lifecycle: MachineLifecycle::Retired,
            connected: false,
            flags: Vec::new(),
            policy,
            inventory: Inventory {
                revision: 1,
                hardware: Hardware {
                    logical_cpus: 8,
                    physical_cpus: Some(4),
                    cpu_model: "test".into(),
                    memory_bytes: 16 << 30,
                    disks: Vec::new(),
                    gpus: Vec::new(),
                },
                os: OsInfo {
                    platform: "linux-x86_64".parse::<Platform>().unwrap(),
                    os_version: "Ubuntu".into(),
                    kernel: String::new(),
                    hostname: "old-linux".into(),
                },
                capabilities: Vec::new(),
                executors: Vec::new(),
                worker_version: "0.1.0".into(),
            },
            enforcement: EnforcementReport {
                cpu: Enforcement::Hard,
                memory: Enforcement::Hard,
                process_tree: Enforcement::Hard,
                process_count: Enforcement::None,
                disk: Enforcement::None,
                verified: true,
                notes: Vec::new(),
            },
            managed_ceiling: ResourceVector::new(8000, 16 << 30, 0),
            effective_budget: None,
            reserved: ResourceVector::ZERO,
            telemetry: None,
            local_control: LocalControl::default(),
            last_seen_at: None,
            attempts: Vec::new(),
            adaptive: None,
            external_reservations: Vec::new(),
            external_reserved: ResourceVector::ZERO,
            external_exclusive: false,
        };

        let (entry, line) = machine(&view);
        assert_eq!(entry["accepts_builds"], json!(false));
        assert!(line.contains("does not accept builds"), "{line}");
        assert!(!line.contains("accepts builds"), "{line}");
    }
}
