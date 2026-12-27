//! Platform and toolchain model.
//!
//! Four separate decisions are never collapsed into one platform string:
//! the build host, the artifact target, the test runtime, and additional
//! execution requirements. Cross-compiling successfully does not prove the
//! output runs on its target.

use crate::version;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Os {
    Linux,
    Windows,
    Macos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arch {
    X86_64,
    Aarch64,
}

impl Os {
    pub fn as_str(self) -> &'static str {
        match self {
            Os::Linux => "linux",
            Os::Windows => "windows",
            Os::Macos => "macos",
        }
    }
}

impl Arch {
    pub fn as_str(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
        }
    }
}

impl FromStr for Os {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "linux" => Ok(Os::Linux),
            "windows" => Ok(Os::Windows),
            "macos" | "darwin" => Ok(Os::Macos),
            other => Err(format!("unknown operating system `{other}`")),
        }
    }
}

impl FromStr for Arch {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "x86_64" | "amd64" | "x64" => Ok(Arch::X86_64),
            "aarch64" | "arm64" => Ok(Arch::Aarch64),
            other => Err(format!("unknown architecture `{other}`")),
        }
    }
}

/// A concrete OS/architecture pair, written `linux-x86_64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Platform {
    pub os: Os,
    pub arch: Arch,
}

impl Platform {
    /// The platform this binary was compiled for, when it is a supported one.
    pub fn current() -> Option<Self> {
        let os = if cfg!(target_os = "linux") {
            Os::Linux
        } else if cfg!(target_os = "windows") {
            Os::Windows
        } else if cfg!(target_os = "macos") {
            Os::Macos
        } else {
            return None;
        };
        let arch = if cfg!(target_arch = "x86_64") {
            Arch::X86_64
        } else if cfg!(target_arch = "aarch64") {
            Arch::Aarch64
        } else {
            return None;
        };
        Some(Self { os, arch })
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.os.as_str(), self.arch.as_str())
    }
}

impl FromStr for Platform {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let (os, arch) = s
            .split_once('-')
            .ok_or_else(|| format!("expected `os-arch`, got `{s}`"))?;
        Ok(Self {
            os: os.parse()?,
            arch: arch.parse()?,
        })
    }
}

/// A set of acceptable platforms. Unset fields match anything.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PlatformSelector {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<Os>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<Arch>,
    /// Requirement on the OS version, e.g. `>=13` (see [`crate::version`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
}

impl PlatformSelector {
    pub fn os(os: Os) -> Self {
        Self {
            os: Some(os),
            ..Self::default()
        }
    }

    pub fn exact(platform: Platform) -> Self {
        Self {
            os: Some(platform.os),
            arch: Some(platform.arch),
            os_version: None,
        }
    }

    pub fn matches(&self, platform: Platform, os_version: &str) -> bool {
        self.os.is_none_or(|os| os == platform.os)
            && self.arch.is_none_or(|arch| arch == platform.arch)
            && self
                .os_version
                .as_deref()
                .is_none_or(|req| version::satisfies(os_version, req))
    }
}

impl fmt::Display for PlatformSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let os = self.os.map(Os::as_str).unwrap_or("any");
        let arch = self.arch.map(Arch::as_str).unwrap_or("any");
        write!(f, "{os}-{arch}")?;
        if let Some(v) = &self.os_version {
            write!(f, " ({v})")?;
        }
        Ok(())
    }
}

/// A capability is more than present or absent; the scheduler tells these
/// states apart when explaining why a machine was excluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityState {
    Installed,
    Missing,
    Unhealthy,
    Occupied,
    Unauthorized,
    Unverified,
}

/// A discovered toolchain, SDK, runtime or test capability with its exact
/// version. Names are lowercase and stable: `rust`, `cargo`, `node`, `pnpm`,
/// `jdk`, `gradle`, `xcode`, `swift`, `msvc`, `cmake`, `ninja`, `docker`,
/// `android-sdk`, `ios-simulator`, `gui-session`, `git`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capability {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub state: CapabilityState,
    /// Extra facts, e.g. `targets = "x86_64-pc-windows-msvc,wasm32-unknown-unknown"`,
    /// `path`, `sdk`, `runtime`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attributes: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CapabilityRequirement {
    pub name: String,
    /// Version requirement (see [`crate::version`]); `None` accepts any version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Each entry must appear in the capability's comma-separated attribute
    /// of the same name, e.g. `targets = "aarch64-apple-ios"`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attributes: BTreeMap<String, String>,
}

/// Why a capability requirement is not met.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CapabilityMismatch {
    Missing {
        name: String,
    },
    NotUsable {
        name: String,
        state: CapabilityState,
    },
    WrongVersion {
        name: String,
        have: String,
        need: String,
    },
    MissingAttribute {
        name: String,
        attribute: String,
        need: String,
    },
}

impl fmt::Display for CapabilityMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing { name } => write!(f, "`{name}` is not installed"),
            Self::NotUsable { name, state } => write!(f, "`{name}` is {state:?}"),
            Self::WrongVersion { name, have, need } => {
                write!(f, "`{name}` {have} does not satisfy `{need}`")
            }
            Self::MissingAttribute {
                name,
                attribute,
                need,
            } => {
                write!(f, "`{name}` lacks {attribute} `{need}`")
            }
        }
    }
}

impl CapabilityRequirement {
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: None,
            attributes: BTreeMap::new(),
        }
    }

    /// Check this requirement against a machine's capability inventory.
    pub fn check(&self, capabilities: &[Capability]) -> Result<(), CapabilityMismatch> {
        let mut last: Option<&Capability> = None;
        for cap in capabilities {
            if cap.name != self.name {
                continue;
            }
            if self.matches_one(cap) {
                return Ok(());
            }
            last = Some(cap);
        }
        match last {
            None => Err(CapabilityMismatch::Missing {
                name: self.name.clone(),
            }),
            Some(cap) => self.check_one(cap),
        }
    }

    /// Check this requirement against a pre-filtered slice of capabilities
    /// sharing `self.name`. Zero allocations on success.
    pub fn check_candidates(&self, candidates: &[&Capability]) -> Result<(), CapabilityMismatch> {
        let mut last: Option<&Capability> = None;
        for &cap in candidates {
            if self.matches_one(cap) {
                return Ok(());
            }
            last = Some(cap);
        }
        match last {
            None => Err(CapabilityMismatch::Missing {
                name: self.name.clone(),
            }),
            Some(cap) => self.check_one(cap),
        }
    }

    /// Returns whether `cap` satisfies this requirement without allocating.
    pub fn matches_one(&self, cap: &Capability) -> bool {
        if cap.state != CapabilityState::Installed {
            return false;
        }
        if let Some(need) = &self.version {
            let have = cap.version.as_deref().unwrap_or("");
            if !version::satisfies(have, need) {
                return false;
            }
        }
        for (attribute, need) in &self.attributes {
            let have = cap
                .attributes
                .get(attribute)
                .map(String::as_str)
                .unwrap_or("");
            if !have.split(',').any(|item| item.trim() == need) {
                return false;
            }
        }
        true
    }

    /// Returns whether any capability in `candidates` satisfies this requirement,
    /// and if not, whether the mismatch is permanent (missing, unauthorized,
    /// wrong version, or missing attribute) vs temporary (occupied, unhealthy,
    /// unverified). Zero heap allocations.
    pub fn evaluate_candidates(&self, candidates: &[&Capability]) -> Option<bool> {
        let mut last: Option<&Capability> = None;
        for &cap in candidates {
            if self.matches_one(cap) {
                return None;
            }
            last = Some(cap);
        }
        let Some(cap) = last else {
            return Some(true); // Missing => permanent
        };
        if cap.state != CapabilityState::Installed {
            let temporary = matches!(
                cap.state,
                CapabilityState::Occupied
                    | CapabilityState::Unhealthy
                    | CapabilityState::Unverified
            );
            return Some(!temporary);
        }
        // WrongVersion or MissingAttribute => permanent
        Some(true)
    }

    fn check_one(&self, cap: &Capability) -> Result<(), CapabilityMismatch> {
        if cap.state != CapabilityState::Installed {
            return Err(CapabilityMismatch::NotUsable {
                name: cap.name.clone(),
                state: cap.state,
            });
        }
        if let Some(need) = &self.version {
            let have = cap.version.as_deref().unwrap_or("");
            if !version::satisfies(have, need) {
                return Err(CapabilityMismatch::WrongVersion {
                    name: cap.name.clone(),
                    have: have.to_string(),
                    need: need.clone(),
                });
            }
        }
        for (attribute, need) in &self.attributes {
            let have = cap
                .attributes
                .get(attribute)
                .map(String::as_str)
                .unwrap_or("");
            if !have.split(',').any(|item| item.trim() == need) {
                return Err(CapabilityMismatch::MissingAttribute {
                    name: cap.name.clone(),
                    attribute: attribute.clone(),
                    need: need.clone(),
                });
            }
        }
        Ok(())
    }
}

/// Requirement names people write for a capability the probe reports under
/// another name. `python3` is the `python` capability whose `command` is
/// `python3`; the others are plain synonyms.
/// `(alias, probed name, attribute the alias implies)`.
type Alias = (
    &'static str,
    &'static str,
    Option<(&'static str, &'static str)>,
);

const CAPABILITY_ALIASES: &[Alias] = &[
    ("python3", "python", Some(("command", "python3"))),
    ("nodejs", "node", None),
    ("rustc", "rust", None),
    ("golang", "go", None),
    ("java", "jdk", None),
    ("nextest", "cargo-nextest", None),
];

/// Return the canonical probe name for `raw` without allocating in the common
/// case (already lowercase or matching a known alias).
pub fn canonical_capability_name(raw: &str) -> std::borrow::Cow<'_, str> {
    if let Some((_, canonical, _)) = CAPABILITY_ALIASES
        .iter()
        .find(|(alias, ..)| raw.eq_ignore_ascii_case(alias))
    {
        return std::borrow::Cow::Borrowed(canonical);
    }
    if raw.bytes().any(|b| b.is_ascii_uppercase()) {
        std::borrow::Cow::Owned(raw.to_ascii_lowercase())
    } else {
        std::borrow::Cow::Borrowed(raw)
    }
}

impl CapabilityRequirement {
    /// Whether this requirement already uses the name the probe reports.
    pub fn is_canonical(&self) -> bool {
        !self.name.bytes().any(|b| b.is_ascii_uppercase())
            && !CAPABILITY_ALIASES
                .iter()
                .any(|(alias, ..)| *alias == self.name)
    }

    /// The same requirement under the name the probe reports: lowercase,
    /// with a known alias such as `python3` or `nodejs` replaced. An alias
    /// that implies an attribute adds it unless the requirement sets that
    /// attribute itself.
    pub fn canonical(mut self) -> Self {
        if self.is_canonical() {
            return self;
        }
        self.name.make_ascii_lowercase();
        if let Some((_, name, attribute)) = CAPABILITY_ALIASES
            .iter()
            .find(|(alias, ..)| *alias == self.name)
        {
            self.name = (*name).to_string();
            if let Some((key, value)) = attribute {
                self.attributes
                    .entry((*key).to_string())
                    .or_insert_with(|| (*value).to_string());
            }
        }
        self
    }
}

/// Capabilities whose work runs in a separate daemon, outside the job's
/// process tree: `docker` builds and containers run inside `dockerd`.
const DAEMON_CAPABILITIES: &[&str] = &["docker"];

impl Compatibility {
    /// Whether the job hands its heavy work to a daemon outside its own
    /// process tree. The worker then measures only the client, so measured
    /// CPU and memory say nothing about what the job needs.
    pub fn delegates_work_to_daemon(&self) -> bool {
        self.requires.iter().any(|requirement| {
            DAEMON_CAPABILITIES
                .iter()
                .any(|name| requirement.name.eq_ignore_ascii_case(name))
        })
    }

    /// Rewrite every requirement to its canonical form. Returns whether
    /// anything changed.
    pub fn canonicalize(&mut self) -> bool {
        if self
            .requires
            .iter()
            .all(CapabilityRequirement::is_canonical)
        {
            return false;
        }
        self.requires = std::mem::take(&mut self.requires)
            .into_iter()
            .map(CapabilityRequirement::canonical)
            .collect();
        true
    }
}

/// The candidate closest to `wanted`, for "did you mean" hints: a
/// case-insensitive match first, then the smallest edit distance, at most
/// a third of the longer name. Ties go to the earlier candidate.
pub fn closest_name<'a>(
    wanted: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    let wanted_lower = wanted.to_ascii_lowercase();
    let mut best: Option<(usize, &'a str)> = None;
    for candidate in candidates {
        if candidate == wanted {
            continue;
        }
        let lower = candidate.to_ascii_lowercase();
        let distance = if lower == wanted_lower {
            0
        } else {
            let distance = edit_distance(&wanted_lower, &lower);
            let limit = wanted_lower.chars().count().max(lower.chars().count()) / 3;
            if distance == 0 || distance > limit.max(1) {
                continue;
            }
            distance
        };
        if best.is_none_or(|(d, _)| distance < d) {
            best = Some((distance, candidate));
        }
    }
    best.map(|(_, candidate)| candidate)
}

/// Edit distance over characters, counting a swap of two neighbours as one
/// edit (optimal string alignment), so `maxsi` is one edit from `maxis`.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in rows.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in rows[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (rows[i - 1][j] + 1)
                .min(rows[i][j - 1] + 1)
                .min(rows[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = best;
        }
    }
    rows[a.len()][b.len()]
}

/// Isolation an attempt requires from its executor.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum IsolationLevel {
    /// Native processes in a managed scope. For trusted code.
    #[default]
    Native,
    Container,
    Vm,
}

/// The four-field compatibility declaration of a recipe.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Compatibility {
    /// Where the compiler and build tools may run. Empty means the recipe
    /// declared no portability, so the job is pinned to the platform of the
    /// machine that submitted it.
    #[serde(default)]
    pub build_hosts: Vec<PlatformSelector>,
    /// What the output is built for, e.g. `aarch64-apple-ios`. Informational
    /// for scheduling; part of cache and artifact identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_target: Option<String>,
    /// Where validation must execute. When set, test steps run only on a
    /// matching machine, and a job is never split across hosts in v1, so the
    /// whole job needs a machine matching both this and `build_hosts`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_runtime: Option<PlatformSelector>,
    #[serde(default)]
    pub requires: Vec<CapabilityRequirement>,
    #[serde(default)]
    pub isolation: IsolationLevel,
}

/// The user-facing platform choice for one submission.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlacementChoice {
    /// Any combination the recipe declares valid.
    #[default]
    Any,
    /// Use it when feasible; otherwise fall back within the recipe's set.
    Prefer {
        platform: PlatformSelector,
    },
    /// Hard constraint; never silently substituted.
    Require {
        platform: PlatformSelector,
    },
    /// A machine id or its unique display name.
    Machine {
        machine: String,
    },
    Pool {
        pool: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(name: &str, version: &str) -> Capability {
        Capability {
            name: name.into(),
            version: Some(version.into()),
            state: CapabilityState::Installed,
            attributes: BTreeMap::new(),
        }
    }

    #[test]
    fn platform_text_round_trips() {
        let p: Platform = "macos-arm64".parse().unwrap();
        assert_eq!(
            p,
            Platform {
                os: Os::Macos,
                arch: Arch::Aarch64
            }
        );
        assert_eq!(p.to_string(), "macos-aarch64");
        assert!("plan9-x86_64".parse::<Platform>().is_err());
    }

    #[test]
    fn selector_checks_os_version() {
        let sel = PlatformSelector {
            os: Some(Os::Macos),
            arch: None,
            os_version: Some(">=14".into()),
        };
        let mac = Platform {
            os: Os::Macos,
            arch: Arch::X86_64,
        };
        assert!(!sel.matches(mac, "12.7.6"));
        assert!(sel.matches(mac, "15.1"));
    }

    #[test]
    fn requirement_explains_the_mismatch() {
        let caps = vec![cap("xcode", "14.2"), cap("rust", "1.89.0")];
        let need = CapabilityRequirement {
            name: "xcode".into(),
            version: Some(">=16".into()),
            attributes: BTreeMap::new(),
        };
        assert!(matches!(
            need.check(&caps),
            Err(CapabilityMismatch::WrongVersion { .. })
        ));
        assert!(matches!(
            CapabilityRequirement::named("jdk").check(&caps),
            Err(CapabilityMismatch::Missing { .. })
        ));
        assert!(CapabilityRequirement::named("rust").check(&caps).is_ok());
    }

    #[test]
    fn any_installed_version_can_satisfy() {
        let caps = vec![cap("jdk", "17.0.9"), cap("jdk", "21.0.4")];
        let need = CapabilityRequirement {
            name: "jdk".into(),
            version: Some("21".into()),
            attributes: BTreeMap::new(),
        };
        assert!(need.check(&caps).is_ok());
    }

    #[test]
    fn python3_means_the_python3_command() {
        let python3 = |command: &str| Capability {
            attributes: [("command".to_string(), command.to_string())].into(),
            ..cap("python", "3.14.4")
        };
        let need = CapabilityRequirement::named("python3");
        assert!(!need.is_canonical());
        let need = need.canonical();
        assert_eq!(need.name, "python");
        assert_eq!(need.attributes["command"], "python3");
        assert!(need.check(&[python3("python3")]).is_ok());
        assert!(need.check(&[python3("python")]).is_err());

        let versioned = CapabilityRequirement {
            version: Some(">=3.12".into()),
            ..CapabilityRequirement::named("Python3")
        }
        .canonical();
        assert_eq!(versioned.version.as_deref(), Some(">=3.12"));
        assert!(versioned.check(&[python3("python3")]).is_ok());

        let own_command = CapabilityRequirement {
            attributes: [("command".to_string(), "python".to_string())].into(),
            ..CapabilityRequirement::named("python3")
        }
        .canonical();
        assert_eq!(own_command.attributes["command"], "python");
    }

    #[test]
    fn synonyms_become_the_probed_name() {
        assert_eq!(
            CapabilityRequirement::named("nodejs").canonical().name,
            "node"
        );
        assert_eq!(
            CapabilityRequirement::named("Node").canonical().name,
            "node"
        );
        let rust = CapabilityRequirement::named("rust");
        assert!(rust.is_canonical());
        assert_eq!(rust.clone().canonical(), rust);

        let mut compatibility = Compatibility {
            requires: vec![CapabilityRequirement::named("git")],
            ..Compatibility::default()
        };
        assert!(!compatibility.canonicalize());
        compatibility
            .requires
            .push(CapabilityRequirement::named("python3"));
        assert!(compatibility.canonicalize());
        assert_eq!(compatibility.requires[1].name, "python");
        assert!(!compatibility.canonicalize());
    }

    #[test]
    fn closest_name_prefers_case_then_small_edits() {
        let names = ["maxis", "maxis-linux", "minis", "server1"];
        assert_eq!(closest_name("Maxis", names), Some("maxis"));
        assert_eq!(closest_name("maxsi", names), Some("maxis"));
        assert_eq!(closest_name("server", names), Some("server1"));
        assert_eq!(closest_name("liberator", names), None);
        assert_eq!(closest_name("maxis", names), None);
        assert_eq!(closest_name("pyhton", ["python", "node"]), Some("python"));
    }
}
