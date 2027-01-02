//! Checks a submission gets before it is queued: what the fleet can tell
//! the submitter at once instead of leaving the job to wait forever.

use crate::error::{ApiResult, Failure};
use bella_core::job::JobSpec;
use bella_core::platform::{PlacementChoice, closest_name};
use bella_scheduler::MachineState;
use serde_json::json;

/// Resolve a `Machine` placement against the enrolled machines. An id or an
/// exact, unique name stands. A name that differs only by ASCII case from
/// exactly one machine's is rewritten to that name. Anything else names no
/// machine the job could ever run on, so the submission is refused with the
/// closest enrolled name.
pub(crate) fn resolve_machine_pin(spec: &mut JobSpec, machines: &[MachineState]) -> ApiResult<()> {
    let PlacementChoice::Machine { machine: wanted } = &spec.placement else {
        return Ok(());
    };
    if machines.iter().any(|machine| machine.id.as_str() == wanted) {
        return Ok(());
    }
    let exact: Vec<&MachineState> = machines
        .iter()
        .filter(|machine| machine.name == *wanted)
        .collect();
    let matching = if exact.is_empty() {
        machines
            .iter()
            .filter(|machine| machine.name.eq_ignore_ascii_case(wanted))
            .collect()
    } else {
        exact
    };
    match matching.as_slice() {
        [] => {
            let mut names: Vec<&str> = machines.iter().map(|m| m.name.as_str()).collect();
            names.sort_unstable();
            names.dedup();
            let suggestion = closest_name(wanted, names.iter().copied());
            let message = match suggestion {
                Some(close) => format!(
                    "no machine is enrolled as `{wanted}`, so the job could never run; did you \
                     mean `{close}`?"
                ),
                None if names.is_empty() => format!(
                    "no machine is enrolled as `{wanted}`, so the job could never run; this \
                     fleet has no machines yet"
                ),
                None => format!(
                    "no machine is enrolled as `{wanted}`, so the job could never run; enrolled \
                     machines: {}",
                    names.join(", ")
                ),
            };
            Err(Failure::bad_request(message).with_details(json!({
                "machine": wanted,
                "suggestion": suggestion,
                "machines": names,
            })))
        }
        [only] => {
            if only.name != *wanted {
                spec.placement = PlacementChoice::Machine {
                    machine: only.name.clone(),
                };
            }
            Ok(())
        }
        several => {
            let mut ids: Vec<&str> = several.iter().map(|m| m.id.as_str()).collect();
            ids.sort_unstable();
            Err(Failure::bad_request(format!(
                "{} machines answer to the name `{wanted}`; request one by id: {}",
                several.len(),
                ids.join(", ")
            ))
            .with_details(json!({ "machine": wanted, "ids": ids })))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bella_core::ErrorCode;
    use bella_core::MachineId;
    use bella_core::machine::{MachinePolicy, MachineProfile};
    use bella_core::platform::{Arch, Os, Platform};
    use bella_core::resources::{EnforcementReport, ResourceVector};

    fn machine(id: &str, name: &str) -> MachineState {
        MachineState {
            id: MachineId::derive(id.as_bytes()),
            name: name.to_string(),
            platform: Platform {
                os: Os::Linux,
                arch: Arch::X86_64,
            },
            os_version: "24.04".to_string(),
            capabilities: Vec::new(),
            policy: MachinePolicy::defaults_for(MachineProfile::DedicatedBuilder),
            managed_ceiling: ResourceVector::ZERO,
            effective_budget: None,
            allow_idle_entry: false,
            reserved: ResourceVector::ZERO,
            staying: ResourceVector::ZERO,
            held_attempts: 0,
            connected: true,
            admitting: true,
            flags: Vec::new(),
            telemetry_age_ms: None,
            reconciled: true,
            on_lan: true,
            enforcement: EnforcementReport::none(),
            case_sensitive_fs: true,
            supports_symlinks: true,
            logical_cpus: 0,
            live_cpu_used_milli: 0,
            adaptive_cpu_scale_bps: 10_000,
            adaptive_memory_scale_bps: 10_000,
            external_reserved: ResourceVector::ZERO,
            external_exclusive: false,
            external_reservation_summary: None,
        }
    }

    fn pinned(name: &str) -> JobSpec {
        let mut spec: JobSpec = serde_json::from_value(json!({
            "recipe": "build",
            "recipe_digest": bella_core::Digest::of_bytes(b"recipe"),
            "steps": [],
            "envelope": bella_core::resources::ResourceEnvelope::fixed(ResourceVector::ZERO),
            "max_attempts": 1,
            "timeout_secs": 60,
            "cleanup_timeout_secs": 60,
        }))
        .expect("a minimal spec");
        spec.placement = PlacementChoice::Machine {
            machine: name.to_string(),
        };
        spec
    }

    fn placement(spec: &JobSpec) -> &str {
        match &spec.placement {
            PlacementChoice::Machine { machine } => machine,
            other => panic!("unexpected placement {other:?}"),
        }
    }

    #[test]
    fn a_name_in_another_case_is_rewritten_to_the_enrolled_name() {
        let fleet = [machine("a", "maxis"), machine("b", "minis")];
        let mut spec = pinned("Maxis");
        resolve_machine_pin(&mut spec, &fleet).unwrap();
        assert_eq!(placement(&spec), "maxis");

        let mut exact = pinned("minis");
        resolve_machine_pin(&mut exact, &fleet).unwrap();
        assert_eq!(placement(&exact), "minis");

        let id = fleet[1].id.to_string();
        let mut by_id = pinned(&id);
        resolve_machine_pin(&mut by_id, &fleet).unwrap();
        assert_eq!(placement(&by_id), id);
    }

    #[test]
    fn an_unknown_name_is_refused_with_the_closest_match() {
        let fleet = [machine("a", "maxis"), machine("b", "maxis-linux")];
        let refused = resolve_machine_pin(&mut pinned("maxsi"), &fleet).unwrap_err();
        assert_eq!(refused.code(), ErrorCode::BadRequest);
        assert!(
            refused.message().contains("did you mean `maxis`?"),
            "{}",
            refused.message()
        );
        assert_eq!(refused.details()["suggestion"], "maxis");

        let refused = resolve_machine_pin(&mut pinned("liberator"), &fleet).unwrap_err();
        assert!(
            refused
                .message()
                .ends_with("enrolled machines: maxis, maxis-linux"),
            "{}",
            refused.message()
        );

        let refused = resolve_machine_pin(&mut pinned("maxis"), &[]).unwrap_err();
        assert!(refused.message().contains("no machines yet"));
    }

    #[test]
    fn a_name_several_machines_answer_to_is_refused() {
        let fleet = [machine("a", "maxis"), machine("b", "Maxis")];
        let mut exact = pinned("Maxis");
        resolve_machine_pin(&mut exact, &fleet).unwrap();
        assert_eq!(placement(&exact), "Maxis");

        let refused = resolve_machine_pin(&mut pinned("MAXIS"), &fleet).unwrap_err();
        assert!(
            refused
                .message()
                .starts_with("2 machines answer to the name `MAXIS`"),
            "{}",
            refused.message()
        );
    }

    #[test]
    fn other_placements_are_left_alone() {
        let mut spec = pinned("x");
        spec.placement = PlacementChoice::Any;
        resolve_machine_pin(&mut spec, &[]).unwrap();
        assert_eq!(spec.placement, PlacementChoice::Any);
    }
}
