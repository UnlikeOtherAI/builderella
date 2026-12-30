//! Machines: profile, protection policy, inventory and live telemetry.
//!
//! One physical host has one resource budget. A VM, WSL environment or
//! container on that host divides the budget; it never adds to it.

use crate::defaults::GIB;
use crate::ids::ProjectId;
use crate::job::JobSpec;
use crate::platform::{
    Arch, Capability, CapabilityRequirement, IsolationLevel, Os, PlacementChoice, Platform,
    PlatformSelector,
};
use crate::resources::{EnforcementReport, ResourceVector};
use crate::time::UnixMillis;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MachineProfile {
    /// Someone works on this machine. Foreground reserve, low-priority
    /// builds, conservative concurrency.
    ProtectedWorkstation,
    /// High sustained utilisation within thermal and disk limits.
    DedicatedBuilder,
    /// Builder rules plus power, battery and sleep restrictions.
    PortableBuilder,
    /// Controller and services only; build admission disabled.
    InfrastructureOnly,
    /// Fleet-created cloud worker with a fixed expiry.
    EphemeralCloud,
}

/// A rule restricting which jobs a dedicated machine accepts.
///
/// When [`MachinePolicy::dedicated_to`] is non-empty, a machine accepts a job
/// only when the job matches at least one rule here, or explicitly pins this
/// machine with [`PlacementChoice::Machine`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DedicationRule {
    /// Only jobs that explicitly require this platform: every declared
    /// `build_hosts` selector is narrowed to it, `test_runtime` is narrowed to
    /// it, or `PlacementChoice::Require` is narrowed to it. Portable recipes
    /// (`hosts = ["any"]`), multi-OS recipes (`["linux", "macos"]`), and
    /// unflagged ad-hoc commands do not match.
    Platform { platform: PlatformSelector },
    /// Only jobs whose `artifact_target` matches this target name or keyword
    /// (for example `ios`, `macos`, `android`, `aarch64-apple-ios`).
    Target { target: String },
    /// Only jobs whose `requires` declares this capability (canonicalized,
    /// for example `xcode`, `ios-simulator`, `swift`, `android-sdk`).
    Capability { capability: String },
    /// Only jobs that explicitly request this pool (`PlacementChoice::Pool`).
    Pool { pool: String },
    /// Only jobs explicitly pinned to this machine (`PlacementChoice::Machine`).
    PinnedOnly,
}

impl DedicationRule {
    /// Normalize names so saved rules compare and match consistently.
    pub fn canonical(self) -> Self {
        match self {
            Self::Platform { platform } => Self::Platform { platform },
            Self::Target { target } => Self::Target {
                target: target.trim().to_ascii_lowercase(),
            },
            Self::Capability { capability } => Self::Capability {
                capability: CapabilityRequirement::named(capability.trim())
                    .canonical()
                    .name,
            },
            Self::Pool { pool } => Self::Pool {
                pool: pool.trim().to_string(),
            },
            Self::PinnedOnly => Self::PinnedOnly,
        }
    }

    /// Whether this rule carries a meaningful, non-empty constraint.
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Platform { platform } => {
                platform.os.is_some() || platform.arch.is_some() || platform.os_version.is_some()
            }
            Self::Target { target } => {
                let t = target.trim();
                !t.is_empty() && t.chars().count() <= 128 && !t.chars().any(char::is_control)
            }
            Self::Capability { capability } => {
                let c = capability.trim();
                !c.is_empty() && c.chars().count() <= 128 && !c.chars().any(char::is_control)
            }
            Self::Pool { pool } => {
                let p = pool.trim();
                !p.is_empty() && p.chars().count() <= 128 && !p.chars().any(char::is_control)
            }
            Self::PinnedOnly => true,
        }
    }

    /// Whether this rule is valid inside [`MachinePolicy::prefer_workloads`].
    ///
    /// [`Self::PinnedOnly`] is rejected because soft preferences match
    /// workloads by their declared properties rather than inheriting
    /// hard-dedication pin exemptions.
    pub fn is_valid_preference(&self) -> bool {
        !matches!(self, Self::PinnedOnly) && self.is_valid()
    }

    /// Validate that this rule is allowed in [`MachinePolicy::prefer_workloads`].
    pub fn validate_preference(&self) -> Result<(), String> {
        if matches!(self, Self::PinnedOnly) {
            return Err(
                "`pinned` is not allowed in `prefer_workloads`; soft workload preferences match \
                 jobs by platform, target, capability, or pool"
                    .to_string(),
            );
        }
        if !self.is_valid() {
            return Err(format!("invalid workload preference rule `{self}`"));
        }
        Ok(())
    }

    /// Whether `spec` satisfies this dedication rule on its own.
    pub fn matches_spec(&self, spec: &JobSpec) -> bool {
        match self {
            Self::Platform { platform } => spec_requires_platform(spec, platform),
            Self::Target { target } => spec
                .compatibility
                .artifact_target
                .as_deref()
                .is_some_and(|actual| target_matches(actual, target)),
            Self::Capability { capability } => {
                let wanted = crate::platform::canonical_capability_name(capability.trim());
                spec.compatibility
                    .requires
                    .iter()
                    .any(|req| crate::platform::canonical_capability_name(&req.name) == wanted)
            }
            Self::Pool { pool } => {
                matches!(&spec.placement, PlacementChoice::Pool { pool: p } if p == pool)
            }
            Self::PinnedOnly => false,
        }
    }

    /// Short human-readable phrase for explanations and summaries.
    pub fn describe(&self) -> String {
        match self {
            Self::Platform { platform } => format!("{} builds", format_platform_short(platform)),
            Self::Target { target } => format!("{target} targets"),
            Self::Capability { capability } => format!("`{capability}` jobs"),
            Self::Pool { pool } => format!("pool `{pool}`"),
            Self::PinnedOnly => "explicitly pinned jobs".to_string(),
        }
    }
}

fn format_platform_short(platform: &PlatformSelector) -> String {
    match (platform.os, platform.arch, platform.os_version.as_deref()) {
        (Some(os), None, None) => os.as_str().to_string(),
        (Some(os), Some(arch), None) => format!("{}-{}", os.as_str(), arch.as_str()),
        _ => platform.to_string(),
    }
}

impl fmt::Display for DedicationRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Platform { platform } => {
                write!(f, "platform:{}", format_platform_short(platform))
            }
            Self::Target { target } => write!(f, "target:{target}"),
            Self::Capability { capability } => write!(f, "capability:{capability}"),
            Self::Pool { pool } => write!(f, "pool:{pool}"),
            Self::PinnedOnly => f.write_str("pinned"),
        }
    }
}

impl FromStr for DedicationRule {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        if trimmed.eq_ignore_ascii_case("pinned")
            || trimmed.eq_ignore_ascii_case("pinned-only")
            || trimmed.eq_ignore_ascii_case("pinned_only")
        {
            return Ok(Self::PinnedOnly);
        }
        let Some((kind, raw_value)) = trimmed.split_once(':') else {
            return Err(format!(
                "invalid dedication rule `{text}`; use `platform:<os[-arch]>`, `target:<name>`, \
                 `capability:<name>`, `pool:<name>`, or `pinned`"
            ));
        };
        let value = raw_value.trim();
        if value.is_empty() {
            return Err(format!("dedication rule `{text}` is missing a value"));
        }
        match kind.trim().to_ascii_lowercase().as_str() {
            "platform" | "os" => {
                let lower = value.to_ascii_lowercase();
                if lower == "any" || lower == "any-any" {
                    return Err(
                        "a platform dedication must name a specific OS or architecture, not `any`"
                            .into(),
                    );
                }
                let selector = if let Ok(os) = lower.parse::<Os>() {
                    PlatformSelector::os(os)
                } else if let Ok(arch) = lower.parse::<Arch>() {
                    PlatformSelector {
                        os: None,
                        arch: Some(arch),
                        os_version: None,
                    }
                } else if let Some((os_part, arch_part)) = lower.split_once('-') {
                    let os = if os_part == "any" {
                        None
                    } else {
                        Some(os_part.parse::<Os>()?)
                    };
                    let arch = if arch_part == "any" {
                        None
                    } else {
                        Some(arch_part.parse::<Arch>()?)
                    };
                    if os.is_none() && arch.is_none() {
                        return Err(
                            "a platform dedication must name a specific OS or architecture, not `any`"
                                .into(),
                        );
                    }
                    PlatformSelector {
                        os,
                        arch,
                        os_version: None,
                    }
                } else {
                    return Err(format!(
                        "unknown platform `{value}`; expected e.g. `macos`, `macos-aarch64`, \
                         `linux`, or `windows`"
                    ));
                };
                Ok(Self::Platform { platform: selector })
            }
            "target" => {
                let rule = Self::Target {
                    target: value.to_ascii_lowercase(),
                };
                if !rule.is_valid() {
                    return Err(format!("invalid target `{value}`"));
                }
                Ok(rule)
            }
            "capability" | "cap" => {
                let rule = Self::Capability {
                    capability: value.to_string(),
                }
                .canonical();
                if !rule.is_valid() {
                    return Err(format!("invalid capability `{value}`"));
                }
                Ok(rule)
            }
            "pool" => {
                let rule = Self::Pool {
                    pool: value.to_string(),
                };
                if !rule.is_valid() {
                    return Err(format!("invalid pool `{value}`"));
                }
                Ok(rule)
            }
            other => Err(format!(
                "unknown dedication kind `{other}`; expected `platform`, `target`, `capability`, \
                 `pool`, or `pinned`"
            )),
        }
    }
}

fn selector_narrowed_to(actual: &PlatformSelector, required: &PlatformSelector) -> bool {
    required.os.is_none_or(|os| actual.os == Some(os))
        && required.arch.is_none_or(|arch| actual.arch == Some(arch))
        && required
            .os_version
            .as_deref()
            .is_none_or(|ver| actual.os_version.as_deref() == Some(ver))
}

fn spec_requires_platform(spec: &JobSpec, required: &PlatformSelector) -> bool {
    if !spec.compatibility.build_hosts.is_empty()
        && spec
            .compatibility
            .build_hosts
            .iter()
            .all(|host| selector_narrowed_to(host, required))
    {
        return true;
    }
    if spec
        .compatibility
        .test_runtime
        .as_ref()
        .is_some_and(|runtime| selector_narrowed_to(runtime, required))
    {
        return true;
    }
    matches!(
        &spec.placement,
        PlacementChoice::Require { platform } if selector_narrowed_to(platform, required)
    )
}

fn target_matches(actual: &str, rule: &str) -> bool {
    let actual = actual.trim();
    let rule = rule.trim();
    if rule.is_empty() || actual.is_empty() {
        return false;
    }
    if rule.contains(['-', '_', '/', ' ', '.']) {
        return actual.eq_ignore_ascii_case(rule);
    }
    actual
        .split(['-', '_', '/', ' ', '.'])
        .any(|token| target_token_matches(token, rule))
}

fn target_token_matches(token: &str, rule: &str) -> bool {
    if token.eq_ignore_ascii_case(rule) {
        return true;
    }
    if rule.eq_ignore_ascii_case("ios") {
        token.eq_ignore_ascii_case("iphoneos") || token.eq_ignore_ascii_case("iphonesimulator")
    } else if rule.eq_ignore_ascii_case("macos") {
        token.eq_ignore_ascii_case("darwin") || token.eq_ignore_ascii_case("macosx")
    } else if rule.eq_ignore_ascii_case("tvos") {
        token.eq_ignore_ascii_case("appletvos") || token.eq_ignore_ascii_case("appletvsimulator")
    } else if rule.eq_ignore_ascii_case("watchos") {
        token.eq_ignore_ascii_case("watchsimulator")
    } else if rule.eq_ignore_ascii_case("visionos") {
        token.eq_ignore_ascii_case("xros") || token.eq_ignore_ascii_case("xrsimulator")
    } else if rule.eq_ignore_ascii_case("android") {
        token.eq_ignore_ascii_case("androideabi")
    } else {
        false
    }
}

/// How an external reservation specifies capacity withheld from Builderella
/// for workloads running outside the fleet (local dev, containers, fuzzing, etc.).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReservationShare {
    /// Reserve the entire machine exclusively; no new Builderella jobs are
    /// admitted while this reservation is active.
    Whole,
    /// Reserve a percentage of the machine's hardware CPU and/or memory
    /// (`0..=100`), optionally plus explicit scratch disk bytes.
    Percent {
        #[serde(default)]
        cpu_percent: u8,
        #[serde(default)]
        memory_percent: u8,
        #[serde(default)]
        disk_bytes: u64,
    },
    /// Reserve explicit CPU (milli-CPUs), memory (bytes), and/or scratch disk
    /// (bytes).
    Resources {
        #[serde(default)]
        cpu_milli: u64,
        #[serde(default)]
        memory_bytes: u64,
        #[serde(default)]
        disk_bytes: u64,
    },
}

impl ReservationShare {
    /// Validate that the share specifies a legal, non-empty reservation.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Whole => Ok(()),
            Self::Percent {
                cpu_percent,
                memory_percent,
                disk_bytes,
            } => {
                if *cpu_percent > 100 {
                    return Err("cpu_percent must be between 0 and 100".into());
                }
                if *memory_percent > 100 {
                    return Err("memory_percent must be between 0 and 100".into());
                }
                if *cpu_percent == 0 && *memory_percent == 0 && *disk_bytes == 0 {
                    return Err(
                        "a percentage reservation must reserve at least one of CPU, memory or disk"
                            .into(),
                    );
                }
                Ok(())
            }
            Self::Resources {
                cpu_milli,
                memory_bytes,
                disk_bytes,
            } => {
                if *cpu_milli == 0 && *memory_bytes == 0 && *disk_bytes == 0 {
                    return Err(
                        "a resource reservation must reserve at least one of CPU, memory or disk"
                            .into(),
                    );
                }
                Ok(())
            }
        }
    }

    /// Whether this reservation excludes all new Builderella jobs on the machine.
    pub fn is_exclusive(&self) -> bool {
        match self {
            Self::Whole => true,
            Self::Percent {
                cpu_percent,
                memory_percent,
                ..
            } => *cpu_percent >= 100 && *memory_percent >= 100,
            Self::Resources { .. } => false,
        }
    }

    /// Resolve this share against the machine's physical hardware into
    /// `(exclusive, withheld_resources)`.
    pub fn resolve(&self, hardware: &Hardware) -> (bool, ResourceVector) {
        match self {
            Self::Whole => (
                true,
                ResourceVector::new(
                    u64::from(hardware.logical_cpus) * 1000,
                    hardware.memory_bytes,
                    0,
                ),
            ),
            Self::Percent {
                cpu_percent,
                memory_percent,
                disk_bytes,
            } => {
                let cpu =
                    u64::from(hardware.logical_cpus) * 1000 * u64::from((*cpu_percent).min(100))
                        / 100;
                let memory = (hardware.memory_bytes / 100) * u64::from((*memory_percent).min(100));
                (
                    self.is_exclusive(),
                    ResourceVector::new(cpu, memory, *disk_bytes),
                )
            }
            Self::Resources {
                cpu_milli,
                memory_bytes,
                disk_bytes,
            } => (
                false,
                ResourceVector::new(*cpu_milli, *memory_bytes, *disk_bytes),
            ),
        }
    }

    /// Compact human-readable description of the share.
    pub fn summary(&self) -> String {
        match self {
            Self::Whole => "whole machine".into(),
            Self::Percent {
                cpu_percent,
                memory_percent,
                disk_bytes,
            } => {
                let mut parts = Vec::new();
                if *cpu_percent == *memory_percent && *cpu_percent > 0 {
                    parts.push(format!("{cpu_percent}% CPU & memory"));
                } else {
                    if *cpu_percent > 0 {
                        parts.push(format!("{cpu_percent}% CPU"));
                    }
                    if *memory_percent > 0 {
                        parts.push(format!("{memory_percent}% memory"));
                    }
                }
                if *disk_bytes > 0 {
                    let gib = *disk_bytes / GIB;
                    if gib > 0 && *disk_bytes % GIB == 0 {
                        parts.push(format!("{gib} GiB disk"));
                    } else {
                        parts.push(format!("{} MiB disk", (*disk_bytes).div_ceil(1024 * 1024)));
                    }
                }
                if parts.is_empty() {
                    "empty".into()
                } else {
                    parts.join(", ")
                }
            }
            Self::Resources {
                cpu_milli,
                memory_bytes,
                disk_bytes,
            } => {
                let mut parts = Vec::new();
                if *cpu_milli > 0 {
                    if *cpu_milli % 1000 == 0 {
                        parts.push(format!("{} CPUs", *cpu_milli / 1000));
                    } else {
                        parts.push(format!("{:.1} CPUs", *cpu_milli as f64 / 1000.0));
                    }
                }
                if *memory_bytes > 0 {
                    let gib = *memory_bytes / GIB;
                    if gib > 0 && *memory_bytes % GIB == 0 {
                        parts.push(format!("{gib} GiB memory"));
                    } else {
                        parts.push(format!(
                            "{} MiB memory",
                            (*memory_bytes).div_ceil(1024 * 1024)
                        ));
                    }
                }
                if *disk_bytes > 0 {
                    let gib = *disk_bytes / GIB;
                    if gib > 0 && *disk_bytes % GIB == 0 {
                        parts.push(format!("{gib} GiB disk"));
                    } else {
                        parts.push(format!("{} MiB disk", (*disk_bytes).div_ceil(1024 * 1024)));
                    }
                }
                if parts.is_empty() {
                    "empty".into()
                } else {
                    parts.join(", ")
                }
            }
        }
    }
}

/// Machine-owner policy. A project recipe can never lower these floors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachinePolicy {
    /// A guest shares this enrolled host's physical budget. Never inferred from names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_host: Option<crate::MachineId>,
    /// Bumped on every change; workers and offers carry it.
    pub revision: u64,
    pub profile: MachineProfile,
    pub accept_builds: bool,
    /// Share of logical CPU capacity withheld for the foreground and OS.
    pub foreground_cpu_percent: u8,
    /// Share of RAM withheld for the foreground and OS...
    pub foreground_memory_percent: u8,
    /// ...but never less than this many bytes.
    pub foreground_memory_min_bytes: u64,
    /// Instantaneous safety floor on available memory. Checked separately
    /// from the entitlement above; the two are not added together.
    pub available_memory_floor_bytes: u64,
    /// Free space always kept on the work volume, as a share of the volume.
    /// `0` turns the share off. The larger of this and
    /// `disk_free_floor_min_bytes` applies.
    pub disk_free_floor_percent: u8,
    /// Free space always kept on the work volume, in bytes. The defaults
    /// keep 50 GiB free: a share of the volume grows with the disk and on a
    /// large drive would hold back far more than any build needs.
    pub disk_free_floor_min_bytes: u64,
    /// Explicit cap on managed resources, applied on top of the floors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_managed: Option<ResourceVector>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_attempts: Option<u32>,
    /// Run managed work at background priority where the OS supports it.
    pub low_priority: bool,
    /// Accept new work only on external power.
    pub require_ac_power: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_battery_percent: Option<u8>,
    /// `None` allows every project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_projects: Option<Vec<ProjectId>>,
    /// Declared countable capacity: simulators, GUI sessions, service quotas.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tokens: BTreeMap<String, u64>,
    #[serde(default)]
    pub pools: Vec<String>,
    /// When non-empty, this machine is dedicated: it accepts a job only when
    /// the job matches at least one rule here (or explicitly pins this
    /// machine). Empty means general-purpose.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dedicated_to: Vec<DedicationRule>,
    /// Soft workload priority: matching workloads have admission priority on
    /// this machine whenever any eligible preferred job is waiting, while
    /// non-matching compatible workloads may still overflow here when no
    /// eligible preferred job needs it. Does not allow [`DedicationRule::PinnedOnly`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prefer_workloads: Vec<DedicationRule>,
    /// Longest an attempt may keep running without controller contact,
    /// regardless of what its recipe asks for.
    pub max_disconnected_secs: u64,
    pub cleanup_grace_secs: u64,
    /// Machine is intentionally powered off or on standby (for example to save
    /// energy). Suppresses `machine_offline` warnings while keeping full
    /// builder policy whenever the machine connects.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub standby: bool,
}

impl MachinePolicy {
    /// Starting policy for a profile. These are defaults to validate on the
    /// actual machine, not evidence of measured capacity.
    pub fn defaults_for(profile: MachineProfile) -> Self {
        let base = Self {
            physical_host: None,
            revision: 1,
            profile,
            accept_builds: true,
            foreground_cpu_percent: 10,
            foreground_memory_percent: 10,
            foreground_memory_min_bytes: 2 * GIB,
            available_memory_floor_bytes: GIB,
            disk_free_floor_percent: 0,
            disk_free_floor_min_bytes: 50 * GIB,
            max_managed: None,
            max_concurrent_attempts: None,
            low_priority: false,
            require_ac_power: false,
            min_battery_percent: None,
            allowed_projects: None,
            tokens: BTreeMap::new(),
            pools: Vec::new(),
            dedicated_to: Vec::new(),
            prefer_workloads: Vec::new(),
            max_disconnected_secs: 15 * 60,
            cleanup_grace_secs: 10,
            standby: false,
        };
        match profile {
            MachineProfile::ProtectedWorkstation => Self {
                foreground_cpu_percent: 20,
                foreground_memory_percent: 20,
                foreground_memory_min_bytes: 4 * GIB,
                available_memory_floor_bytes: 2 * GIB,
                max_concurrent_attempts: Some(1),
                low_priority: true,
                ..base
            },
            MachineProfile::DedicatedBuilder => base,
            MachineProfile::PortableBuilder => Self {
                foreground_cpu_percent: 20,
                foreground_memory_percent: 20,
                foreground_memory_min_bytes: 4 * GIB,
                available_memory_floor_bytes: 2 * GIB,
                max_concurrent_attempts: Some(2),
                low_priority: true,
                require_ac_power: true,
                min_battery_percent: Some(50),
                max_disconnected_secs: 5 * 60,
                ..base
            },
            MachineProfile::InfrastructureOnly => Self {
                accept_builds: false,
                ..base
            },
            MachineProfile::EphemeralCloud => Self {
                foreground_cpu_percent: 5,
                foreground_memory_percent: 5,
                foreground_memory_min_bytes: GIB,
                available_memory_floor_bytes: GIB / 2,
                disk_free_floor_min_bytes: 20 * GIB,
                max_disconnected_secs: 2 * 60,
                ..base
            },
        }
    }

    /// The static upper bound on managed work: hardware minus the foreground
    /// entitlement, then capped by `max_managed`. Live pressure, foreground
    /// use and disk floors reduce it further at admission time.
    pub fn managed_ceiling(&self, hardware: &Hardware) -> ResourceVector {
        let total_cpu = u64::from(hardware.logical_cpus) * 1000;
        let cpu = total_cpu * (100 - u64::from(self.foreground_cpu_percent.min(100))) / 100;
        let reserve = (hardware.memory_bytes / 100
            * u64::from(self.foreground_memory_percent.min(100)))
        .max(self.foreground_memory_min_bytes);
        let memory = hardware.memory_bytes.saturating_sub(reserve);
        let mut ceiling = ResourceVector {
            cpu_milli: cpu,
            memory_bytes: memory,
            disk_bytes: u64::MAX,
            tokens: self.tokens.clone(),
        };
        if let Some(cap) = &self.max_managed {
            ceiling.cpu_milli = ceiling.cpu_milli.min(cap.cpu_milli);
            ceiling.memory_bytes = ceiling.memory_bytes.min(cap.memory_bytes);
            if cap.disk_bytes > 0 {
                ceiling.disk_bytes = cap.disk_bytes;
            }
        }
        ceiling
    }

    /// Bytes that must stay free on a volume of the given size.
    pub fn disk_floor_bytes(&self, volume_total_bytes: u64) -> u64 {
        (volume_total_bytes / 100 * u64::from(self.disk_free_floor_percent.min(100)))
            .max(self.disk_free_floor_min_bytes)
    }

    /// Whether this machine belongs to `pool`, either via `pools` or via a
    /// `pool:<name>` rule in `dedicated_to` or `prefer_workloads`.
    pub fn in_pool(&self, pool: &str) -> bool {
        self.pools.iter().any(|p| p == pool)
            || self
                .dedicated_to
                .iter()
                .chain(&self.prefer_workloads)
                .any(|rule| matches!(rule, DedicationRule::Pool { pool: p } if p == pool))
    }

    /// Whether this machine's dedication rules accept `spec`.
    ///
    /// A general-purpose machine (`dedicated_to` empty) accepts every workload.
    /// An explicitly pinned job (`PlacementChoice::Machine`) is accepted here
    /// once the caller has verified the pin names this machine.
    pub fn accepts_workload(&self, spec: &JobSpec) -> bool {
        if self.dedicated_to.is_empty() {
            return true;
        }
        if matches!(spec.placement, PlacementChoice::Machine { .. }) {
            return true;
        }
        self.dedicated_to.iter().any(|rule| rule.matches_spec(spec))
    }

    /// Whether `spec` matches this machine's soft workload preference rules.
    ///
    /// Unlike [`Self::accepts_workload`], an empty `prefer_workloads` returns
    /// `false`, explicit machine pins do not receive a silent exemption, and
    /// [`DedicationRule::PinnedOnly`] never matches.
    pub fn prefers_workload(&self, spec: &JobSpec) -> bool {
        self.prefer_workloads
            .iter()
            .any(|rule| !matches!(rule, DedicationRule::PinnedOnly) && rule.matches_spec(spec))
    }

    /// Human-readable summary of `dedicated_to`, e.g.
    /// `"macos builds, ios targets, `xcode` jobs"`.
    pub fn dedication_summary(&self) -> String {
        self.dedicated_to
            .iter()
            .map(DedicationRule::describe)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Human-readable summary of `prefer_workloads`, e.g.
    /// `"macos builds, ios targets, `xcode` jobs"`.
    pub fn preference_summary(&self) -> String {
        self.prefer_workloads
            .iter()
            .map(DedicationRule::describe)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskInfo {
    pub mount: String,
    pub total_bytes: u64,
    #[serde(default)]
    pub filesystem: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hardware {
    pub logical_cpus: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_cpus: Option<u32>,
    #[serde(default)]
    pub cpu_model: String,
    pub memory_bytes: u64,
    #[serde(default)]
    pub disks: Vec<DiskInfo>,
    #[serde(default)]
    pub gpus: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsInfo {
    pub platform: Platform,
    /// e.g. `12.7.6`, `10.0.26100`, `24.04`.
    pub os_version: String,
    #[serde(default)]
    pub kernel: String,
    /// Display label only. Never an identity.
    #[serde(default)]
    pub hostname: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutorInfo {
    pub isolation: IsolationLevel,
    /// `cgroup-v2`, `job-object`, `process-group`, `docker`, ...
    pub mechanism: String,
    pub enforcement: EnforcementReport,
}

/// Relatively static facts about a machine. Refreshed on enrollment, boot
/// and change; `revision` increases whenever the content changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    pub revision: u64,
    pub hardware: Hardware,
    pub os: OsInfo,
    #[serde(default)]
    pub capabilities: Vec<Capability>,
    #[serde(default)]
    pub executors: Vec<ExecutorInfo>,
    pub worker_version: String,
}

impl Inventory {
    /// Enforcement of the native executor, or "none" if there is none.
    pub fn native_enforcement(&self) -> EnforcementReport {
        self.executors
            .iter()
            .find(|e| e.isolation == IsolationLevel::Native)
            .map(|e| e.enforcement.clone())
            .unwrap_or_else(EnforcementReport::none)
    }
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PressureLevel {
    #[default]
    Unknown,
    Normal,
    Warning,
    Critical,
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ThermalState {
    #[default]
    Unknown,
    Nominal,
    Fair,
    Serious,
    Critical,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeasurementQuality {
    Good,
    /// Some counters are estimated or unavailable on this OS.
    Degraded,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerState {
    /// `None` when the machine has no battery or the state is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_ac: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery_percent: Option<u8>,
}

/// One observation of a physical host. Measured usage and reserved capacity
/// are different things; this is only the former.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Telemetry {
    pub sampled_at: UnixMillis,
    /// Whole-host CPU use in milli-CPUs, averaged over the sample interval.
    pub cpu_used_milli: u64,
    /// The part of `cpu_used_milli` attributable to managed scopes.
    pub cpu_managed_milli: u64,
    pub memory_total_bytes: u64,
    /// Memory the OS could hand out without swapping, by its own accounting.
    pub memory_available_bytes: u64,
    /// Memory charged to managed scopes.
    pub memory_managed_bytes: u64,
    pub swap_used_bytes: u64,
    pub memory_pressure: PressureLevel,
    /// Work volume.
    pub disk_total_bytes: u64,
    pub disk_free_bytes: u64,
    pub power: PowerState,
    pub thermal: ThermalState,
    pub quality: MeasurementQuality,
}

impl Telemetry {
    /// Host activity that is not managed work: the browser, the IDE,
    /// unrelated commands.
    pub fn cpu_external_milli(&self) -> u64 {
        self.cpu_used_milli.saturating_sub(self.cpu_managed_milli)
    }

    pub fn memory_external_bytes(&self) -> u64 {
        self.memory_total_bytes
            .saturating_sub(self.memory_available_bytes)
            .saturating_sub(self.memory_managed_bytes)
    }
}

/// Independent conditions that limit a machine. A machine can be reachable
/// yet unavailable for a particular job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AvailabilityFlag {
    Draining,
    UserPaused,
    PressureLimited,
    OnBattery,
    Overheated,
    DiskLow,
    Sleeping,
    /// No heartbeat within the freshness window: no new offers.
    Stale,
    /// No contact for longer still. Existing reservations stay held.
    Unreachable,
    /// Cleanup could not be verified.
    Quarantined,
    Upgrading,
    BuildsDisabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MachineLifecycle {
    Enrolling,
    Probing,
    Ready,
    Retired,
    Revoked,
}

/// Controls the machine owner sets locally. They work while the controller
/// is offline and are reported when it reconnects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalControl {
    /// Accept no new work; running work continues.
    pub paused: bool,
    /// Accept no new work and report when idle.
    pub draining: bool,
    /// Temporary use of spare capacity up to the protected ceiling. Never
    /// lowers the foreground floor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boost_until: Option<UnixMillis>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hw(cpus: u32, gib: u64) -> Hardware {
        Hardware {
            logical_cpus: cpus,
            physical_cpus: None,
            cpu_model: String::new(),
            memory_bytes: gib * GIB,
            disks: vec![],
            gpus: vec![],
        }
    }

    #[test]
    fn workstation_keeps_a_fifth() {
        let policy = MachinePolicy::defaults_for(MachineProfile::ProtectedWorkstation);
        let ceiling = policy.managed_ceiling(&hw(10, 32));
        assert_eq!(ceiling.cpu_milli, 8000);
        // 20% of 32 GiB is 6.4 GiB, above the 4 GiB minimum.
        assert_eq!(ceiling.memory_bytes, 32 * GIB - 32 * GIB / 100 * 20);
    }

    #[test]
    fn small_machine_uses_the_absolute_memory_minimum() {
        let policy = MachinePolicy::defaults_for(MachineProfile::ProtectedWorkstation);
        let ceiling = policy.managed_ceiling(&hw(4, 8));
        assert_eq!(ceiling.memory_bytes, 4 * GIB);
    }

    #[test]
    fn infrastructure_machines_refuse_builds() {
        assert!(!MachinePolicy::defaults_for(MachineProfile::InfrastructureOnly).accept_builds);
    }

    #[test]
    fn disk_floor_is_the_larger_rule() {
        // Defaults: a fixed 50 GiB, whatever the size of the volume.
        let mut policy = MachinePolicy::defaults_for(MachineProfile::ProtectedWorkstation);
        assert_eq!(policy.disk_floor_bytes(100 * GIB), 50 * GIB);
        assert_eq!(policy.disk_floor_bytes(2000 * GIB), 50 * GIB);
        // With a share turned on, the larger of the two applies.
        policy.disk_free_floor_percent = 15;
        assert_eq!(policy.disk_floor_bytes(100 * GIB), 50 * GIB);
        assert_eq!(policy.disk_floor_bytes(1000 * GIB), 150 * GIB);
    }

    fn base_spec() -> JobSpec {
        use crate::ids::Digest;
        use crate::job::{CloudMode, OutputSpec, Priority, RetryClass};
        use crate::platform::Compatibility;
        use crate::resources::ResourceEnvelope;
        JobSpec {
            recipe: "build".into(),
            recipe_digest: Digest::of_bytes(b"build"),
            steps: Vec::new(),
            envelope: ResourceEnvelope::fixed(ResourceVector::ZERO),
            compatibility: Compatibility::default(),
            placement: PlacementChoice::Any,
            priority: Priority::Normal,
            retry_class: RetryClass::Pure,
            max_attempts: 1,
            timeout_secs: 60,
            no_output_timeout_secs: None,
            cleanup_timeout_secs: 10,
            cloud: CloudMode::ExistingOnly,
            source_lan_only: false,
            outputs: OutputSpec::default(),
            environment: None,
            env: BTreeMap::new(),
            caches: Vec::new(),
            auto_size: true,
            disconnected_continuation_secs: 0,
            parallelism: None,
        }
    }

    #[test]
    fn dedication_rules_parse_display_and_match() {
        let mut policy = MachinePolicy::defaults_for(MachineProfile::ProtectedWorkstation);
        policy.dedicated_to = vec![
            "platform:macos".parse().unwrap(),
            "target:ios".parse().unwrap(),
            "capability:xcode".parse().unwrap(),
            "pool:apple".parse().unwrap(),
        ];
        assert_eq!(policy.dedicated_to[0].to_string(), "platform:macos");
        assert_eq!(policy.dedicated_to[1].to_string(), "target:ios");
        assert_eq!(policy.dedicated_to[2].to_string(), "capability:xcode");
        assert_eq!(policy.dedicated_to[3].to_string(), "pool:apple");
        assert!(policy.in_pool("apple"));

        // Portable recipe (`hosts = ["any"]`) is rejected.
        let mut portable = base_spec();
        portable.compatibility.build_hosts = vec![PlatformSelector::default()];
        assert!(!policy.accepts_workload(&portable));

        // Multi-OS recipe (`hosts = ["linux", "macos"]`) is rejected.
        let mut multi = base_spec();
        multi.compatibility.build_hosts = vec![
            PlatformSelector::os(Os::Linux),
            PlatformSelector::os(Os::Macos),
        ];
        assert!(!policy.accepts_workload(&multi));

        // Unflagged bare command (`build_hosts = []`, `placement = Any`) is rejected.
        assert!(!policy.accepts_workload(&base_spec()));

        // Preferring macOS without requiring it is rejected.
        let mut prefer = base_spec();
        prefer.compatibility.build_hosts = vec![PlatformSelector::default()];
        prefer.placement = PlacementChoice::Prefer {
            platform: PlatformSelector::os(Os::Macos),
        };
        assert!(!policy.accepts_workload(&prefer));

        // Requiring macOS in `hosts` matches.
        let mut mac_recipe = base_spec();
        mac_recipe.compatibility.build_hosts = vec![PlatformSelector::os(Os::Macos)];
        assert!(policy.accepts_workload(&mac_recipe));

        // Requiring macos-aarch64 via `--platform macos-aarch64 --require` matches.
        let mut mac_req = base_spec();
        mac_req.placement = PlacementChoice::Require {
            platform: PlatformSelector::exact(Platform {
                os: Os::Macos,
                arch: Arch::Aarch64,
            }),
        };
        assert!(policy.accepts_workload(&mac_req));

        // iOS artifact target matches, while unrelated substrings like "curious" do not.
        let mut ios = base_spec();
        ios.compatibility.artifact_target = Some("aarch64-apple-ios-sim".into());
        assert!(policy.accepts_workload(&ios));
        ios.compatibility.artifact_target = Some("my-curious-app".into());
        assert!(!policy.accepts_workload(&ios));

        // Required capability matches.
        let mut xcode = base_spec();
        xcode.compatibility.requires = vec![CapabilityRequirement::named("Xcode")];
        assert!(policy.accepts_workload(&xcode));

        // Pool placement matches.
        let mut pooled = base_spec();
        pooled.placement = PlacementChoice::Pool {
            pool: "apple".into(),
        };
        assert!(policy.accepts_workload(&pooled));

        // Explicit machine pin matches.
        let mut pinned = base_spec();
        pinned.placement = PlacementChoice::Machine {
            machine: "dictator".into(),
        };
        assert!(policy.accepts_workload(&pinned));

        // `platform:any` is rejected by parser.
        assert!("platform:any".parse::<DedicationRule>().is_err());
        assert_eq!(
            "pinned".parse::<DedicationRule>().unwrap(),
            DedicationRule::PinnedOnly
        );
    }

    #[test]
    fn reservation_share_validates_and_resolves() {
        let hw = Hardware {
            logical_cpus: 32,
            physical_cpus: Some(16),
            cpu_model: String::new(),
            memory_bytes: 128 * GIB,
            disks: Vec::new(),
            gpus: Vec::new(),
        };

        let whole = ReservationShare::Whole;
        assert!(whole.validate().is_ok());
        let (excl, res) = whole.resolve(&hw);
        assert!(excl);
        assert_eq!(res.cpu_milli, 32_000);
        assert_eq!(res.memory_bytes, 128 * GIB);
        assert_eq!(whole.summary(), "whole machine");

        let half = ReservationShare::Percent {
            cpu_percent: 50,
            memory_percent: 50,
            disk_bytes: 0,
        };
        assert!(half.validate().is_ok());
        let (excl, res) = half.resolve(&hw);
        assert!(!excl);
        assert_eq!(res.cpu_milli, 16_000);
        assert_eq!(res.memory_bytes, (128 * GIB / 100) * 50);
        assert_eq!(half.summary(), "50% CPU & memory");

        let full_pct = ReservationShare::Percent {
            cpu_percent: 100,
            memory_percent: 100,
            disk_bytes: 0,
        };
        assert!(full_pct.is_exclusive());

        let explicit = ReservationShare::Resources {
            cpu_milli: 8_000,
            memory_bytes: 32 * GIB,
            disk_bytes: 20 * GIB,
        };
        assert!(explicit.validate().is_ok());
        let (excl, res) = explicit.resolve(&hw);
        assert!(!excl);
        assert_eq!(res, ResourceVector::new(8_000, 32 * GIB, 20 * GIB));

        assert!(
            ReservationShare::Percent {
                cpu_percent: 101,
                memory_percent: 0,
                disk_bytes: 0,
            }
            .validate()
            .is_err()
        );
        assert!(
            ReservationShare::Percent {
                cpu_percent: 0,
                memory_percent: 0,
                disk_bytes: 0,
            }
            .validate()
            .is_err()
        );
        assert!(
            ReservationShare::Resources {
                cpu_milli: 0,
                memory_bytes: 0,
                disk_bytes: 0,
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn prefer_workloads_rejects_pinned_only_and_has_no_pin_exemption() {
        assert!(!DedicationRule::PinnedOnly.is_valid_preference());
        assert!(DedicationRule::PinnedOnly.validate_preference().is_err());

        let mac_rule: DedicationRule = "platform:macos".parse().unwrap();
        let xcode_rule: DedicationRule = "capability:xcode".parse().unwrap();
        let pool_rule: DedicationRule = "pool:apple".parse().unwrap();
        assert!(mac_rule.is_valid_preference());
        assert!(xcode_rule.validate_preference().is_ok());

        let mut policy = MachinePolicy::defaults_for(MachineProfile::DedicatedBuilder);
        // Empty `prefer_workloads` never matches anything.
        assert!(!policy.prefers_workload(&base_spec()));
        // Empty `prefer_workloads` is omitted from serialized JSON for backwards compatibility.
        let json = serde_json::to_string(&policy).unwrap();
        assert!(!json.contains("prefer_workloads"), "{json}");
        let round_tripped: MachinePolicy = serde_json::from_str(&json).unwrap();
        assert!(round_tripped.prefer_workloads.is_empty());

        policy.prefer_workloads = vec![
            mac_rule,
            xcode_rule,
            pool_rule,
            // Even if constructed directly, `PinnedOnly` never matches.
            DedicationRule::PinnedOnly,
        ];
        assert!(policy.in_pool("apple"));

        // Explicit machine pin on a portable job does NOT silently inherit
        // hard-dedication exemption.
        let mut pinned_portable = base_spec();
        pinned_portable.compatibility.build_hosts = vec![PlatformSelector::default()];
        pinned_portable.placement = PlacementChoice::Machine {
            machine: "dictator".into(),
        };
        assert!(!policy.prefers_workload(&pinned_portable));

        // Soft `PlacementChoice::Prefer` does not match `platform:macos`.
        let mut soft_pref = base_spec();
        soft_pref.compatibility.build_hosts = vec![PlatformSelector::default()];
        soft_pref.placement = PlacementChoice::Prefer {
            platform: PlatformSelector::os(Os::Macos),
        };
        assert!(!policy.prefers_workload(&soft_pref));

        // Matching macOS / Xcode / pool workloads are preferred.
        let mut mac_spec = base_spec();
        mac_spec.compatibility.build_hosts = vec![PlatformSelector::os(Os::Macos)];
        assert!(policy.prefers_workload(&mac_spec));

        let mut xcode_spec = base_spec();
        xcode_spec.compatibility.requires = vec![CapabilityRequirement::named("Xcode")];
        assert!(policy.prefers_workload(&xcode_spec));

        let mut pooled_spec = base_spec();
        pooled_spec.placement = PlacementChoice::Pool {
            pool: "apple".into(),
        };
        assert!(policy.prefers_workload(&pooled_spec));
    }
}
