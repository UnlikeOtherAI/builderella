//! Probing what a volume does with names.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static PROBE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Volume properties probed on the destination directory.
pub(crate) struct DirProbe {
    pub(crate) case_sensitive: bool,
    /// On Unix, whether the process umask strips any bits from `0o755` (and
    /// thus potentially from `0o644`), requiring explicit `chmod`/`fchmod`
    /// after creation. Always `false` on non-Unix platforms.
    pub(crate) needs_chmod: bool,
}

/// Probe both case sensitivity and whether the current umask masks `0o755`
/// in one temporary file creation inside `dir`.
pub(crate) fn probe_dir(dir: &Path) -> io::Result<DirProbe> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or(0);
    let unique = format!(
        "{}-{}-{}",
        std::process::id(),
        nanos,
        PROBE_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let lower = dir.join(format!(".bella-case-probe-{unique}"));
    let upper = dir.join(format!(".BELLA-CASE-PROBE-{unique}"));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o755);
    }
    let file = opts.open(&lower)?;
    #[cfg(unix)]
    let needs_chmod = {
        use std::os::unix::fs::PermissionsExt;
        file.metadata()
            .map(|meta| meta.permissions().mode() & 0o777 != 0o755)
            .unwrap_or(true)
    };
    #[cfg(not(unix))]
    let needs_chmod = false;
    drop(file);
    let folded = match fs::symlink_metadata(&upper) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    };
    let removed = fs::remove_file(&lower);
    let folded = folded?;
    removed?;
    Ok(DirProbe {
        case_sensitive: !folded,
        needs_chmod,
    })
}

/// Whether names that differ only in letter case are different files in
/// `dir`.
///
/// The answer comes from the volume itself: a uniquely named empty file is
/// created in `dir`, looked up under the other letter case and removed
/// again. `dir` must exist and be writable. Case sensitivity can be a
/// per-directory setting, so probe the directory the tree will live in.
pub fn is_case_sensitive(dir: &Path) -> io::Result<bool> {
    probe_dir(dir).map(|probe| probe.case_sensitive)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a28_probe_matches_the_volume_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let probed = is_case_sensitive(dir.path()).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);

        fs::write(dir.path().join("name"), b"x").unwrap();
        let other_case_exists = dir.path().join("NAME").exists();
        assert_eq!(probed, !other_case_exists);
        // Asking again gives the same answer.
        assert_eq!(is_case_sensitive(dir.path()).unwrap(), probed);
    }

    #[test]
    fn a_missing_directory_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(is_case_sensitive(&dir.path().join("absent")).is_err());
    }
}
