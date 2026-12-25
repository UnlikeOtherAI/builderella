use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=BELLA_BUILD_SHA");
    println!("cargo:rerun-if-env-changed=PROFILE");
    println!("cargo:rerun-if-changed=../../.git/HEAD");

    let pkg = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    let explicit_sha = std::env::var("BELLA_BUILD_SHA")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let profile = std::env::var("PROFILE").unwrap_or_default();

    let sha = explicit_sha.or_else(|| {
        if profile != "release" {
            return None;
        }
        let output = Command::new("git")
            .args(["rev-parse", "--short=7", "HEAD"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8(output.stdout).ok()?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    });

    let version = match sha {
        Some(sha) => format!("{pkg}+{sha}"),
        None => pkg,
    };
    println!("cargo:rustc-env=BELLA_BUILD_VERSION={version}");
}
