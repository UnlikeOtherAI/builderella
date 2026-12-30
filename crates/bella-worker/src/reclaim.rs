//! Taking back a workspace that a job's containers filled with files the
//! worker's user does not own.
//!
//! On Linux, Docker usually runs as root. A step that bind-mounts its
//! workspace into a container leaves root-owned files behind, which the
//! worker (an ordinary user) cannot delete, so the attempt would stay
//! quarantined for ever. A user who may run Docker can already act as root,
//! so the worker uses Docker itself to give the workspace back to its own
//! user, and then removes it the normal way. Only the workspace is mounted,
//! the container has no network, and ownership is changed without following
//! symlinks.

use std::path::Path;
#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};

/// The image used for the `chown`. Small, and pinned so the command means
/// the same thing on every machine.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const RECLAIM_IMAGE: &str = "busybox:1.36";

/// The `docker` arguments that hand `workspace` back to `uid:gid`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn reclaim_args(workspace: &Path, uid: u32, gid: u32) -> Vec<String> {
    vec![
        "run".into(),
        "--rm".into(),
        "--network".into(),
        "none".into(),
        "--volume".into(),
        format!("{}:/w", workspace.display()),
        RECLAIM_IMAGE.into(),
        "chown".into(),
        "-Rh".into(),
        format!("{uid}:{gid}"),
        "/w".into(),
    ]
}

/// Give `workspace` back to the user that owns the workspace directory
/// itself (the worker's user, which created it). `Err` says why it could
/// not be done; the caller then keeps the attempt quarantined.
#[cfg(target_os = "linux")]
pub(crate) fn reclaim_workspace(workspace: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(workspace)
        .map_err(|error| format!("cannot read the workspace's owner: {error}"))?;
    let docker_ok = Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if !docker_ok {
        return Err("Docker is not available to this user, so files owned by another user cannot be taken back".into());
    }
    let output = Command::new("docker")
        .args(reclaim_args(workspace, meta.uid(), meta.gid()))
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("could not run docker: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "docker could not take the workspace back: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
pub(crate) fn reclaim_workspace(_workspace: &Path) -> Result<(), String> {
    Err("files owned by another user can only be taken back on Linux".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reclaim_mounts_only_the_workspace_without_network_and_never_follows_links() {
        let args = reclaim_args(Path::new("/work/abc"), 1000, 1001);
        assert_eq!(
            args,
            [
                "run",
                "--rm",
                "--network",
                "none",
                "--volume",
                "/work/abc:/w",
                RECLAIM_IMAGE,
                "chown",
                "-Rh",
                "1000:1001",
                "/w"
            ]
        );
    }
}
