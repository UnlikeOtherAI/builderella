//! Identity and administration: login, tokens, the fleet and queue views,
//! machines, projects and versions.

use crate::cli::{
    CloudArg, LoginArgs, MachineCmd, MachinePolicyArgs, Profile, ProjectCmd, ProjectSetArgs,
    ReserveCmd, RoleArg, TokenCmd,
};
use crate::ctx::Ctx;
use crate::error::{CliError, CliResult, Exit, wire_name};
use crate::output::{ago, job_line};
use bella_client::BlockingClient;
use bella_core::api::{
    CreateReservationRequest, CreateTokenRequest, ExternalReservationView, ListReservationsQuery,
    MachineView, ProjectPolicy, ProjectView, RenewReservationRequest, Role, UpdateMachineRequest,
};
use bella_core::job::CloudMode;
use bella_core::machine::{MachineProfile, ReservationShare};
use bella_core::protocol::PROTOCOL_VERSION;
use bella_core::{MachineId, ReservationId};
use bella_net::{ClientCredentials, ControllerUrl, Fingerprint, ServerIdentity};
use bella_recipe::units::{format_cpus, parse_duration_secs};
use serde_json::json;
use std::io::Read;
use std::path::Path;

#[cfg(feature = "controller")]
use bella_controller::ADMIN_TOKEN_FILE;
#[cfg(not(feature = "controller"))]
const ADMIN_TOKEN_FILE: &str = "admin-token";

pub fn profile(profile: Profile) -> MachineProfile {
    match profile {
        Profile::ProtectedWorkstation => MachineProfile::ProtectedWorkstation,
        Profile::DedicatedBuilder => MachineProfile::DedicatedBuilder,
        Profile::PortableBuilder => MachineProfile::PortableBuilder,
        Profile::InfrastructureOnly => MachineProfile::InfrastructureOnly,
    }
}

fn read_token(args: &LoginArgs) -> CliResult<String> {
    let text = if args.token_stdin {
        let mut text = String::new();
        std::io::stdin()
            .take(64 * 1024)
            .read_to_string(&mut text)
            .map_err(|error| {
                CliError::local(format!(
                    "cannot read the token from standard input: {error}"
                ))
            })?;
        text
    } else if let Some(path) = &args.token_file {
        read_token_file(path)?
    } else {
        return Err(CliError::local(
            "give the token with --token-stdin or --token-file; tokens are never taken as \
             arguments, which would leave them in shell history",
        ));
    };
    let token = text.trim().to_string();
    if token.is_empty() {
        return Err(CliError::local("the token is empty"));
    }
    Ok(token)
}

fn read_token_file(path: &Path) -> CliResult<String> {
    let file = bella_net::read_private(path)
        .map_err(|error| CliError::local(format!("cannot read {}: {error}", path.display())))?;
    String::from_utf8(file.bytes)
        .map_err(|_| CliError::local(format!("{} does not hold a token", path.display())))
}

pub fn login(ctx: &Ctx, args: &LoginArgs) -> CliResult<Exit> {
    let credentials = if args.local {
        let Some(data_dir) = &args.data_dir else {
            return Err(CliError::local("--local needs --data-dir"));
        };
        let token = read_token_file(&data_dir.join(ADMIN_TOKEN_FILE))?
            .trim()
            .to_string();
        let identity = ServerIdentity::load(&data_dir.join("tls")).map_err(|error| {
            CliError::local(format!("cannot read the controller's certificate: {error}"))
        })?;
        let fingerprint = identity.map(|identity| identity.fingerprint());
        let url_text = match &args.controller_url {
            Some(url) => url.clone(),
            None => format!(
                "{}://127.0.0.1:{}",
                if fingerprint.is_some() {
                    "https"
                } else {
                    "http"
                },
                bella_core::defaults::CONTROLLER_PORT
            ),
        };
        let url = ControllerUrl::parse(&url_text, args.allow_insecure)
            .map_err(|error| CliError::local(format!("controller URL: {error}")))?;
        let fingerprint = if url.is_tls() { fingerprint } else { None };
        ClientCredentials::new(url, fingerprint, token)
            .map_err(|error| CliError::local(error.to_string()))?
    } else {
        let Some(url_text) = &args.url else {
            return Err(CliError::local("give the controller URL"));
        };
        let url = ControllerUrl::parse(url_text, args.allow_insecure)
            .map_err(|error| CliError::local(format!("controller URL: {error}")))?;
        let fingerprint = match (&args.fingerprint, url.is_tls()) {
            (Some(text), true) => Some(
                Fingerprint::parse(text)
                    .map_err(|error| CliError::local(format!("--fingerprint: {error}")))?,
            ),
            (None, true) => {
                return Err(CliError::local(
                    "an https controller needs --fingerprint: the value `bella controller run` \
                     prints when it starts",
                ));
            }
            (Some(_), false) => {
                return Err(CliError::local(
                    "a plain http controller has no certificate; leave out --fingerprint",
                ));
            }
            (None, false) => None,
        };
        let token = read_token(args)?;
        ClientCredentials::new(url, fingerprint, token)
            .map_err(|error| CliError::local(error.to_string()))?
    };

    let client = BlockingClient::from_credentials(&credentials)?;
    let who = client.whoami()?;
    let path = ctx.credentials_path()?;
    credentials
        .save(&path)
        .map_err(|error| CliError::local(format!("cannot save the credentials: {error}")))?;
    let document = json!({
        "url": credentials.url.to_string(),
        "fingerprint": credentials.fingerprint.map(|fp| fp.to_string()),
        "name": who.name,
        "role": who.role,
        "fleet_id": who.fleet_id,
        "credentials": path,
    });
    ctx.out.emit(&document, || {
        format!(
            "logged in to {} as {} ({}); credentials saved to {}",
            credentials.url,
            who.name,
            wire_name(&who.role),
            path.display()
        )
    });
    Ok(Exit::Success)
}

pub fn token(ctx: &Ctx, command: &TokenCmd) -> CliResult<Exit> {
    let TokenCmd::Create(args) = command;
    let role = match args.role {
        RoleArg::Viewer => Role::Viewer,
        RoleArg::Developer => Role::Developer,
        RoleArg::Admin => Role::Admin,
    };
    let client = ctx.blocking()?;
    let created = client.create_token(&CreateTokenRequest {
        name: args.name.clone(),
        role,
    })?;
    ctx.out.note(format!(
        "token for {} ({}): shown once, store it now",
        args.name,
        wire_name(&role)
    ));
    ctx.out.emit(
        &json!({ "principal_id": created.principal_id, "token": created.token }),
        || created.token.clone(),
    );
    Ok(Exit::Success)
}

fn machine_line(machine: &MachineView) -> String {
    let flags: Vec<String> = machine.flags.iter().map(wire_name).collect();
    let state = if machine.connected {
        "connected"
    } else {
        "disconnected"
    };
    let disk = match &machine.telemetry {
        Some(telemetry) => format!(
            "disk {} free  ",
            crate::output::human_bytes(telemetry.disk_free_bytes)
        ),
        None => String::new(),
    };
    let live_suffix = match &machine.adaptive {
        Some(adaptive) if adaptive.cpu_scale_bps < 10_000 => format!(
            " (live {}%, adaptive {}%)",
            adaptive.avg_cpu_percent,
            adaptive.cpu_scale_bps / 100
        ),
        Some(adaptive) if machine.telemetry.is_some() => {
            format!(" (live {}%)", adaptive.avg_cpu_percent)
        }
        _ => String::new(),
    };
    let memory_cap = match &machine.adaptive {
        Some(adaptive) if adaptive.memory_scale_bps < 10_000 => format!(
            " (capped at {}% after it ran short)",
            adaptive.memory_scale_bps / 100
        ),
        _ => String::new(),
    };
    let ext_suffix = if machine.external_exclusive {
        "  ext whole".to_string()
    } else if !machine.external_reserved.is_zero() {
        format!(
            "  ext {}/{}",
            format_cpus(machine.external_reserved.cpu_milli),
            crate::output::human_bytes(machine.external_reserved.memory_bytes)
        )
    } else {
        String::new()
    };
    let policy_note = match (
        machine.policy.dedicated_to.is_empty(),
        machine.policy.prefer_workloads.is_empty(),
    ) {
        (true, true) => String::new(),
        (false, true) => format!("  dedicated: {}", machine.policy.dedication_summary()),
        (true, false) => format!("  prefers: {}", machine.policy.preference_summary()),
        (false, false) => format!(
            "  dedicated: {}  prefers: {}",
            machine.policy.dedication_summary(),
            machine.policy.preference_summary()
        ),
    };
    format!(
        "{:<20} {}  {:<12} {:<10} cpu {}/{}{}  mem {}/{}{memory_cap}{ext_suffix}  {}{}{}{policy_note}",
        machine.name,
        machine.id,
        state,
        wire_name(&machine.lifecycle),
        format_cpus(machine.reserved.cpu_milli),
        format_cpus(machine.managed_ceiling.cpu_milli),
        live_suffix,
        crate::output::human_bytes(machine.reserved.memory_bytes),
        crate::output::human_bytes(machine.managed_ceiling.memory_bytes),
        disk,
        if machine.enforcement.verified {
            format!("enforcement {}", wire_name(&machine.enforcement.memory))
        } else {
            "enforcement unverified".into()
        },
        if flags.is_empty() {
            String::new()
        } else {
            format!("  [{}]", flags.join(", "))
        }
    )
}

pub fn reports(ctx: &Ctx) -> CliResult<Exit> {
    let report = ctx.blocking()?.reports()?;
    ctx.out.emit(&report, || {
        if report.findings.is_empty() {
            return "No active job findings.".into();
        }
        report
            .findings
            .iter()
            .map(|f| format!("{}  {}  {}  {}", f.job_id, f.recipe, f.machine, f.message))
            .collect::<Vec<_>>()
            .join("\n")
    });
    Ok(Exit::Success)
}

pub fn messages(ctx: &Ctx, args: &crate::cli::MessagesArgs) -> CliResult<Exit> {
    use bella_core::api::{Audience, ListMessagesQuery};
    let notices = ctx.blocking()?.notices(&ListMessagesQuery {
        limit: Some(args.limit),
    })?;
    ctx.out.emit(&notices, || {
        if notices.is_empty() {
            return "No messages.".into();
        }
        let one = |notice: &bella_core::api::Notice| {
            let to = match &notice.audience {
                Audience::Owner => "you".to_string(),
                Audience::Thread {
                    thread_ref,
                    origin_machine,
                } => format!(
                    "thread {thread_ref} on {}",
                    origin_machine.as_deref().unwrap_or("an unnamed machine")
                ),
            };
            let mut state = wire_name(&notice.state);
            if let Some(sent) = notice.sent_at {
                state.push_str(&format!(" {}", crate::output::utc(sent)));
            }
            if let Some(detail) = &notice.detail {
                state.push_str(&format!(" ({detail})"));
            }
            format!(
                "{}  {}  {}  to {to}  {state}\n  {}",
                crate::output::utc(notice.at),
                notice.project_name,
                wire_name(&notice.rule),
                notice.text
            )
        };
        notices.iter().map(one).collect::<Vec<_>>().join("\n\n")
    });
    Ok(Exit::Success)
}

pub fn fleet(ctx: &Ctx) -> CliResult<Exit> {
    let client = ctx.blocking()?;
    let fleet = client.fleet()?;
    ctx.out.emit(&fleet, || {
        let mut lines = vec![format!(
            "fleet {} (controller {}, epoch {}){}: {} queued, {} running, {} environments",
            fleet.fleet_id,
            fleet.controller_version,
            fleet.controller_epoch,
            if fleet.reconciling {
                ", reconciling"
            } else {
                ""
            },
            fleet.queued,
            fleet.running,
            fleet.environments
        )];
        if fleet.machines.is_empty() {
            lines.push("no machines enrolled".into());
        }
        lines.extend(fleet.machines.iter().map(machine_line));
        lines.extend(
            fleet
                .warnings
                .iter()
                .map(|warning| format!("warning: {}", warning.line())),
        );
        lines.join("\n")
    });
    Ok(Exit::Success)
}

pub fn queue(ctx: &Ctx) -> CliResult<Exit> {
    let client = ctx.blocking()?;
    let queue = client.queue()?;
    ctx.out.emit(&queue, || {
        let mut lines = Vec::new();
        if queue.entries.is_empty() {
            lines.push("the queue is empty".to_string());
        }
        for entry in &queue.entries {
            let reason = entry
                .job
                .queue_reason
                .as_ref()
                .map(|reason| format!(" - {}", reason.message))
                .unwrap_or_default();
            lines.push(format!(
                "{:>3}. {}{reason}",
                entry.position,
                job_line(&entry.job)
            ));
        }
        if !queue.shares.is_empty() {
            lines.push("projects:".into());
            for share in &queue.shares {
                lines.push(format!(
                    "  {:<20} weight {:<4} queued {:<3} running {:<3} reserved {}, {}",
                    share.name,
                    share.weight,
                    share.queued,
                    share.running,
                    format_cpus(share.reserved.cpu_milli),
                    crate::output::human_bytes(share.reserved.memory_bytes)
                ));
            }
        }
        lines.join("\n")
    });
    Ok(Exit::Success)
}

/// A machine named by id or by its unique display name.
fn resolve_machine(client: &BlockingClient, text: &str) -> CliResult<MachineId> {
    if let Ok(id) = text.parse::<MachineId>() {
        return Ok(id);
    }
    let fleet = client.fleet()?;
    let matches: Vec<&MachineView> = fleet
        .machines
        .iter()
        .filter(|machine| machine.name == text)
        .collect();
    match matches.as_slice() {
        [one] => Ok(one.id.clone()),
        [] => Err(CliError::local(format!("no machine is named `{text}`"))),
        _ => Err(CliError::local(format!(
            "several machines are named `{text}`; use the machine id"
        ))),
    }
}

fn machine_detail(machine: &MachineView) -> String {
    let mut lines = vec![machine_line(machine)];
    let os = &machine.inventory.os;
    lines.push(format!(
        "  {} {} ({}), {} logical CPUs, {} memory, worker {}",
        os.platform,
        os.os_version,
        os.hostname,
        machine.inventory.hardware.logical_cpus,
        crate::output::human_bytes(machine.inventory.hardware.memory_bytes),
        machine.inventory.worker_version
    ));
    let policy = &machine.policy;
    if let Some(parent) = &policy.physical_host {
        lines.push(format!("  shares physical budget with {parent}"));
    }
    lines.push(format!(
        "  policy revision {}: {}, builds {}, standby {}, foreground {}% CPU / {}% memory, low priority {}",
        policy.revision,
        wire_name(&policy.profile),
        if policy.accept_builds {
            "accepted"
        } else {
            "refused"
        },
        policy.standby,
        policy.foreground_cpu_percent,
        policy.foreground_memory_percent,
        policy.low_priority
    ));
    lines.push(format!(
        "  disk floor: keeps {} free on the work volume{}",
        crate::output::human_bytes(policy.disk_free_floor_min_bytes),
        if policy.disk_free_floor_percent > 0 {
            format!(
                " or {}% of it, whichever is more",
                policy.disk_free_floor_percent
            )
        } else {
            String::new()
        }
    ));
    if !policy.dedicated_to.is_empty() {
        let rules: Vec<String> = policy
            .dedicated_to
            .iter()
            .map(ToString::to_string)
            .collect();
        lines.push(format!(
            "  dedicated to: {} ({})",
            policy.dedication_summary(),
            rules.join(", ")
        ));
    }
    if !policy.prefer_workloads.is_empty() {
        let rules: Vec<String> = policy
            .prefer_workloads
            .iter()
            .map(ToString::to_string)
            .collect();
        lines.push(format!(
            "  prefers: {} ({})",
            policy.preference_summary(),
            rules.join(", ")
        ));
    }
    if !policy.pools.is_empty() {
        lines.push(format!("  pools: {}", policy.pools.join(", ")));
    }
    if !policy.tokens.is_empty() {
        let tokens: Vec<String> = policy
            .tokens
            .iter()
            .map(|(name, count)| format!("{name}={count}"))
            .collect();
        lines.push(format!("  tokens: {}", tokens.join(", ")));
    }
    if let Some(allowed) = &policy.allowed_projects {
        let ids: Vec<&str> = allowed.iter().map(|id| id.as_str()).collect();
        lines.push(format!("  allowed projects: {}", ids.join(", ")));
    }
    let control = &machine.local_control;
    if control.paused || control.draining || control.boost_until.is_some() {
        lines.push(format!(
            "  local control: paused {}, draining {}, boost {}",
            control.paused,
            control.draining,
            control
                .boost_until
                .map(crate::output::utc)
                .unwrap_or_else(|| "off".into())
        ));
    }
    if let Some(seen) = machine.last_seen_at {
        lines.push(format!("  last seen {}", ago(seen)));
    }
    if !machine.external_reservations.is_empty() {
        lines.push(format!(
            "  external reservations ({}): {}",
            machine.external_reservations.len(),
            if machine.external_exclusive {
                "whole machine reserved exclusively".to_string()
            } else {
                format!(
                    "{} CPU / {} memory withheld",
                    format_cpus(machine.external_reserved.cpu_milli),
                    crate::output::human_bytes(machine.external_reserved.memory_bytes)
                )
            }
        ));
        for r in &machine.external_reservations {
            lines.push(format!("    {}", reservation_line(r)));
        }
    }
    for attempt in &machine.attempts {
        lines.push(format!(
            "  running {} {} / {} ({}){}",
            attempt.job_id,
            attempt.project_name,
            attempt.recipe,
            wire_name(&attempt.phase),
            if attempt.uncertain { ", uncertain" } else { "" }
        ));
    }
    lines.extend(
        machine
            .enforcement
            .notes
            .iter()
            .map(|note| format!("  note: {note}")),
    );
    lines.join("\n")
}

pub fn machine(ctx: &Ctx, command: &MachineCmd) -> CliResult<Exit> {
    let client = ctx.blocking()?;
    let (id, request) = match command {
        MachineCmd::Show(arg) => {
            let id = resolve_machine(&client, &arg.machine)?;
            let view = client.machine(&id)?;
            ctx.out.emit(&view, || machine_detail(&view));
            return Ok(Exit::Success);
        }
        MachineCmd::Rename(args) => (
            resolve_machine(&client, &args.machine)?,
            UpdateMachineRequest {
                name: Some(args.name.clone()),
                ..UpdateMachineRequest::default()
            },
        ),
        MachineCmd::Drain(arg) => (
            resolve_machine(&client, &arg.machine)?,
            UpdateMachineRequest {
                drain: Some(true),
                ..UpdateMachineRequest::default()
            },
        ),
        MachineCmd::Undrain(arg) => (
            resolve_machine(&client, &arg.machine)?,
            UpdateMachineRequest {
                drain: Some(false),
                ..UpdateMachineRequest::default()
            },
        ),
        MachineCmd::Retire(arg) => (
            resolve_machine(&client, &arg.machine)?,
            UpdateMachineRequest {
                retire: Some(true),
                ..UpdateMachineRequest::default()
            },
        ),
        MachineCmd::Policy(args) => {
            let id = resolve_machine(&client, &args.machine)?;
            let current = client.machine(&id)?;
            if args.physical_host.is_some() && client.version()?["distributed_builds_v1"] != true {
                return Err(CliError::local(
                    "upgrade the controller before binding guest workers",
                ));
            }
            let allowed_projects = if args.allow_all_projects {
                Some(None)
            } else if !args.allow_projects.is_empty() {
                let projects = client.projects()?;
                let mut resolved = Vec::with_capacity(args.allow_projects.len());
                for item in &args.allow_projects {
                    let project_id = if let Ok(id) = item.parse::<bella_core::ProjectId>() {
                        id
                    } else if let Some(found) = crate::work::find_project(&projects, item) {
                        found.id.clone()
                    } else {
                        return Err(CliError::local(format!("no project is named `{item}`")));
                    };
                    if !resolved.contains(&project_id) {
                        resolved.push(project_id);
                    }
                }
                Some(Some(resolved))
            } else {
                None
            };
            let change_dedicated = args.clear_dedication || !args.dedicate.is_empty();
            let change_prefer = args.clear_preferences || !args.prefer.is_empty();
            let policy = patched_policy(current.policy, args, allowed_projects)?;
            (
                id,
                UpdateMachineRequest {
                    policy: Some(policy),
                    change_physical_host: args.physical_host.as_ref().map(|_| true),
                    change_dedicated_to: change_dedicated.then_some(true),
                    change_prefer_workloads: change_prefer.then_some(true),
                    ..UpdateMachineRequest::default()
                },
            )
        }
    };
    let view = client.update_machine(&id, &request)?;
    ctx.out.emit(&view, || machine_detail(&view));
    Ok(Exit::Success)
}

fn patched_policy(
    mut policy: bella_core::machine::MachinePolicy,
    args: &MachinePolicyArgs,
    allowed_projects: Option<Option<Vec<bella_core::ProjectId>>>,
) -> CliResult<bella_core::machine::MachinePolicy> {
    if let Some(value) = &args.physical_host {
        policy.physical_host =
            if value == "standalone" {
                None
            } else {
                Some(value.parse().map_err(|_| {
                    CliError::local("physical host must be the enrolled machine ID")
                })?)
            };
    }
    if let Some(value) = args.profile {
        policy.profile = profile(value);
    }
    if let Some(value) = args.accept_builds {
        policy.accept_builds = value;
    }
    if let Some(value) = args.standby {
        policy.standby = value;
    }
    for (flag, value) in [
        ("reserve-percent", args.reserve_percent),
        ("foreground-cpu", args.foreground_cpu),
        ("foreground-memory", args.foreground_memory),
        ("disk-floor-percent", args.disk_floor_percent),
    ] {
        if value.is_some_and(|percent| percent > 100) {
            return Err(CliError::local(format!(
                "--{flag} is a percentage up to 100"
            )));
        }
    }
    if let Some(value) = args.reserve_percent {
        policy.foreground_cpu_percent = value;
        policy.foreground_memory_percent = value;
    }
    if let Some(value) = args.foreground_cpu {
        policy.foreground_cpu_percent = value;
    }
    if let Some(value) = args.foreground_memory {
        policy.foreground_memory_percent = value;
    }
    if let Some(value) = args.max_concurrent {
        policy.max_concurrent_attempts = (value > 0).then_some(value);
    }
    if let Some(value) = args.low_priority {
        policy.low_priority = value;
    }
    if let Some(text) = &args.max_disconnected {
        policy.max_disconnected_secs = parse_duration_secs(text)
            .map_err(|error| CliError::local(format!("--max-disconnected: {error}")))?;
    }
    if let Some(text) = &args.disk_floor {
        policy.disk_free_floor_min_bytes = bella_recipe::units::parse_bytes(text)
            .map_err(|error| CliError::local(format!("--disk-floor: {error}")))?;
    }
    if let Some(value) = args.disk_floor_percent {
        policy.disk_free_floor_percent = value;
    }
    if args.clear_dedication {
        policy.dedicated_to.clear();
    } else if !args.dedicate.is_empty() {
        let mut rules = Vec::with_capacity(args.dedicate.len());
        for raw in &args.dedicate {
            let rule: bella_core::machine::DedicationRule = raw
                .parse()
                .map_err(|error| CliError::local(format!("--dedicate `{raw}`: {error}")))?;
            if !rules.contains(&rule) {
                rules.push(rule);
            }
        }
        policy.dedicated_to = rules;
    }
    if args.clear_preferences {
        policy.prefer_workloads.clear();
    } else if !args.prefer.is_empty() {
        let mut rules = Vec::with_capacity(args.prefer.len());
        for raw in &args.prefer {
            let rule: bella_core::machine::DedicationRule = raw
                .parse()
                .map_err(|error| CliError::local(format!("--prefer `{raw}`: {error}")))?;
            rule.validate_preference()
                .map_err(|error| CliError::local(format!("--prefer `{raw}`: {error}")))?;
            if !rules.contains(&rule) {
                rules.push(rule);
            }
        }
        policy.prefer_workloads = rules;
    }
    if args.clear_pools {
        policy.pools.clear();
    } else if !args.pools.is_empty() {
        let mut pools = Vec::with_capacity(args.pools.len());
        for raw in &args.pools {
            let pool = raw.trim();
            if pool.is_empty() {
                return Err(CliError::local("--pool must not be empty"));
            }
            let pool = pool.to_string();
            if !pools.contains(&pool) {
                pools.push(pool);
            }
        }
        policy.pools = pools;
    }
    if let Some(allowed) = allowed_projects {
        policy.allowed_projects = allowed;
    }
    if args.clear_tokens {
        policy.tokens.clear();
    } else if !args.tokens.is_empty() {
        let mut tokens = std::collections::BTreeMap::new();
        for raw in &args.tokens {
            let (name, count) = parse_machine_token(raw)?;
            if tokens.insert(name.clone(), count).is_some() {
                return Err(CliError::local(format!(
                    "--token `{name}` was given more than once"
                )));
            }
        }
        policy.tokens = tokens;
    }
    Ok(policy)
}

fn parse_machine_token(raw: &str) -> CliResult<(String, u64)> {
    let Some((name, count_str)) = raw.split_once('=') else {
        return Err(CliError::local(format!(
            "--token `{raw}`: expected NAME=COUNT (for example `gpu=1`)"
        )));
    };
    let name = name.trim();
    if !bella_core::resources::is_valid_token_name(name) {
        return Err(CliError::local(format!(
            "--token `{raw}`: `{name}` is not a token name: use lowercase letters, digits, `-`, `_`, `.` and `:`"
        )));
    }
    let count: u64 = count_str.trim().parse().map_err(|_| {
        CliError::local(format!("--token `{raw}`: count must be a positive integer"))
    })?;
    if count == 0 {
        return Err(CliError::local(format!(
            "--token `{raw}`: count must be at least 1 (omit the token or pass --clear-tokens to remove it)"
        )));
    }
    Ok((name.to_string(), count))
}

fn reservation_line(r: &ExternalReservationView) -> String {
    let expiry = match (r.released_at, r.expires_at) {
        (Some(at), _) => format!(
            "released {} ({})",
            crate::output::utc(at),
            r.release_reason.as_deref().unwrap_or("released")
        ),
        (None, Some(until)) => format!("expires {}", crate::output::utc(until)),
        (None, None) => "indefinite".into(),
    };
    let res = if r.exclusive {
        "whole machine".to_string()
    } else {
        let mut parts = Vec::new();
        if r.resources.cpu_milli > 0 {
            parts.push(format_cpus(r.resources.cpu_milli));
        }
        if r.resources.memory_bytes > 0 {
            parts.push(crate::output::human_bytes(r.resources.memory_bytes));
        }
        if r.resources.disk_bytes > 0 {
            parts.push(format!(
                "{} disk",
                crate::output::human_bytes(r.resources.disk_bytes)
            ));
        }
        format!("{} ({})", r.share.summary(), parts.join(", "))
    };
    let reason = if r.reason.trim().is_empty() {
        String::new()
    } else {
        format!("  \"{}\"", r.reason.trim())
    };
    format!(
        "{}  {:<16}  {:<28}  by {:<12}  {}{}",
        r.id, r.machine_name, res, r.owner_name, expiry, reason
    )
}

pub fn reserve(ctx: &Ctx, command: &ReserveCmd) -> CliResult<Exit> {
    let client = ctx.blocking()?;
    match command {
        ReserveCmd::Create(args) => {
            let machine_id = resolve_machine(&client, &args.machine)?;
            let disk_bytes = match &args.disk {
                Some(text) => bella_recipe::units::parse_bytes(text)
                    .map_err(|error| CliError::local(format!("--disk: {error}")))?,
                None => 0,
            };
            let share = if args.whole {
                ReservationShare::Whole
            } else if let Some(percent) = args.percent {
                if percent == 0 || percent > 100 {
                    return Err(CliError::local("--percent must be between 1 and 100"));
                }
                ReservationShare::Percent {
                    cpu_percent: percent,
                    memory_percent: percent,
                    disk_bytes,
                }
            } else if args.cpu_percent.is_some() || args.memory_percent.is_some() {
                let cpu_percent = args.cpu_percent.unwrap_or(0);
                let memory_percent = args.memory_percent.unwrap_or(0);
                if cpu_percent > 100 || memory_percent > 100 {
                    return Err(CliError::local(
                        "--cpu-percent and --memory-percent must be between 0 and 100",
                    ));
                }
                ReservationShare::Percent {
                    cpu_percent,
                    memory_percent,
                    disk_bytes,
                }
            } else if args.cpu.is_some() || args.memory.is_some() || disk_bytes > 0 {
                let cpu_milli = match args.cpu {
                    Some(cpus) => {
                        if !cpus.is_finite() || cpus < 0.0 {
                            return Err(CliError::local("--cpu must be zero or positive"));
                        }
                        (cpus * 1000.0).round() as u64
                    }
                    None => 0,
                };
                let memory_bytes = match &args.memory {
                    Some(text) => bella_recipe::units::parse_bytes(text)
                        .map_err(|error| CliError::local(format!("--memory: {error}")))?,
                    None => 0,
                };
                ReservationShare::Resources {
                    cpu_milli,
                    memory_bytes,
                    disk_bytes,
                }
            } else {
                return Err(CliError::local(
                    "specify one of --whole, --percent <N>, --cpu-percent/--memory-percent, or \
                     --cpu/--memory/--disk",
                ));
            };
            share.validate().map_err(CliError::local)?;
            let duration_secs = match &args.duration {
                Some(text) => Some(
                    parse_duration_secs(text)
                        .map_err(|error| CliError::local(format!("--for: {error}")))?,
                ),
                None => None,
            };
            let request = CreateReservationRequest {
                share,
                duration_secs,
                indefinite: args.indefinite,
                reason: args.reason.clone(),
            };
            let view = client.create_reservation(&machine_id, &request)?;
            ctx.out.emit(&view, || reservation_line(&view));
            Ok(Exit::Success)
        }
        ReserveCmd::List(args) => {
            let machine = match &args.machine {
                Some(name) => Some(resolve_machine(&client, name)?),
                None => None,
            };
            let list = client.reservations(&ListReservationsQuery { machine })?;
            ctx.out.emit(&list, || {
                if list.is_empty() {
                    "No active external reservations.".into()
                } else {
                    list.iter()
                        .map(reservation_line)
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            });
            Ok(Exit::Success)
        }
        ReserveCmd::Show(args) => {
            let id: ReservationId = args
                .id
                .parse()
                .map_err(|error| CliError::local(format!("reservation id: {error}")))?;
            let view = client.reservation(&id)?;
            ctx.out.emit(&view, || reservation_line(&view));
            Ok(Exit::Success)
        }
        ReserveCmd::Renew(args) => {
            let id: ReservationId = args
                .id
                .parse()
                .map_err(|error| CliError::local(format!("reservation id: {error}")))?;
            let duration_secs = match &args.duration {
                Some(text) => Some(
                    parse_duration_secs(text)
                        .map_err(|error| CliError::local(format!("--for: {error}")))?,
                ),
                None => None,
            };
            let view = client.renew_reservation(
                &id,
                &RenewReservationRequest {
                    duration_secs,
                    indefinite: args.indefinite,
                },
            )?;
            ctx.out.emit(&view, || reservation_line(&view));
            Ok(Exit::Success)
        }
        ReserveCmd::Release(args) => {
            if let Some(raw_id) = &args.id {
                let id: ReservationId = raw_id
                    .parse()
                    .map_err(|error| CliError::local(format!("reservation id: {error}")))?;
                let view = client.release_reservation(&id)?;
                ctx.out.emit(&view, || reservation_line(&view));
                Ok(Exit::Success)
            } else if let Some(machine_name) = &args.machine {
                let machine_id = resolve_machine(&client, machine_name)?;
                let active = client.reservations(&ListReservationsQuery {
                    machine: Some(machine_id),
                })?;
                let mut released = Vec::with_capacity(active.len());
                for item in active {
                    released.push(client.release_reservation(&item.id)?);
                }
                ctx.out.emit(&released, || {
                    if released.is_empty() {
                        format!("No active external reservations on {machine_name}.")
                    } else {
                        released
                            .iter()
                            .map(reservation_line)
                            .collect::<Vec<_>>()
                            .join("\n")
                    }
                });
                Ok(Exit::Success)
            } else {
                Err(CliError::local(
                    "give a reservation id or --machine <MACHINE>",
                ))
            }
        }
    }
}

fn project_text(project: &ProjectView) -> String {
    let policy = &project.policy;
    format!(
        "{:<24} {}  weight {}, concurrent {}, environments {}, cloud {}, lan-only {}, urgent {}",
        project.name,
        project.id,
        policy.weight,
        policy
            .max_concurrent_attempts
            .map_or("unlimited".into(), |n| n.to_string()),
        policy
            .max_environments
            .map_or("unlimited".into(), |n| n.to_string()),
        wire_name(&policy.cloud),
        policy.source_lan_only,
        if policy.allow_urgent {
            "allowed"
        } else {
            "refused"
        }
    )
}

pub fn project(ctx: &Ctx, command: &ProjectCmd) -> CliResult<Exit> {
    let client = ctx.blocking()?;
    match command {
        ProjectCmd::List => {
            let projects = client.projects()?;
            ctx.out.emit(&projects, || {
                if projects.is_empty() {
                    return "no projects".into();
                }
                projects
                    .iter()
                    .map(project_text)
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        }
        ProjectCmd::Show(arg) => {
            let projects = client.projects()?;
            let project = crate::work::find_project(&projects, &arg.name)
                .cloned()
                .ok_or_else(|| CliError::local(format!("no project is named `{}`", arg.name)))?;
            ctx.out.emit(&project, || project_text(&project));
        }
        ProjectCmd::Set(args) => {
            let projects = client.projects()?;
            let existing = crate::work::find_project(&projects, &args.name);
            let current = existing
                .map(|project| project.policy.clone())
                .unwrap_or_default();
            let canonical_name = existing.map_or(args.name.as_str(), |p| p.name.as_str());
            let policy = patched_project(current, args);
            let project = client.put_project(canonical_name, &policy)?;
            ctx.out.emit(&project, || project_text(&project));
        }
    }
    Ok(Exit::Success)
}

fn patched_project(mut policy: ProjectPolicy, args: &ProjectSetArgs) -> ProjectPolicy {
    if let Some(weight) = args.weight {
        policy.weight = weight;
    }
    if let Some(value) = args.max_concurrent {
        policy.max_concurrent_attempts = (value > 0).then_some(value);
    }
    if let Some(value) = args.max_environments {
        policy.max_environments = (value > 0).then_some(value);
    }
    if let Some(cloud) = args.cloud {
        policy.cloud = match cloud {
            CloudArg::ExistingOnly => CloudMode::ExistingOnly,
            CloudArg::Manual => CloudMode::Manual,
            CloudArg::AutoOverflow => CloudMode::AutoOverflow,
            CloudArg::Hybrid => CloudMode::Hybrid,
        };
    }
    if let Some(value) = args.lan_only {
        policy.source_lan_only = value;
    }
    if let Some(value) = args.allow_urgent {
        policy.allow_urgent = value;
    }
    policy
}

pub fn version(ctx: &Ctx) -> CliResult<Exit> {
    let binary = bella_core::BUILD_VERSION;
    let controller = match ctx.try_credentials() {
        Ok(Some(credentials)) => match BlockingClient::from_credentials(&credentials)
            .and_then(|client| client.version())
        {
            Ok(version) => Some(version),
            Err(error) => {
                let error = CliError::client(error);
                ctx.out
                    .note(format!("could not ask the controller: {}", error.message));
                Some(json!({ "error": error.message }))
            }
        },
        Ok(None) => None,
        Err(error) => {
            ctx.out.note(format!("credentials: {}", error.message));
            None
        }
    };
    let document = json!({
        "version": binary,
        "protocol_version": PROTOCOL_VERSION,
        "controller": controller,
    });
    ctx.out.emit(&document, || {
        let mut lines = vec![format!("bella {binary} (protocol {PROTOCOL_VERSION})")];
        if let Some(controller) = &controller
            && let Some(version) = controller.get("version").and_then(|v| v.as_str())
        {
            lines.push(format!(
                "controller {version} (protocol {})",
                controller
                    .get("protocol_version")
                    .map(|v| v.to_string())
                    .unwrap_or_default()
            ));
        }
        lines.join("\n")
    });
    Ok(Exit::Success)
}
