//! Deleting a workspace tree.

use std::fs::{self, FileType};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Delete `path` and everything below it.
///
/// * Symlinks and Windows junctions are removed as links; nothing they point
///   at is touched or even listed.
/// * Read-only files and directories are deleted too: the read-only
///   attribute is cleared on Windows, and on Unix a directory the owner
///   cannot search or write is made accessible before it is emptied.
/// * A path that does not exist, or that disappears while the tree is being
///   removed, is not an error.
///
/// Any other failure is returned, and the tree may then be partly removed.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    let file_type = match retry_interrupted(|| fs::symlink_metadata(path)) {
        Ok(metadata) => metadata.file_type(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    // `is_dir` is false for every kind of link, so only real directories
    // are ever descended into.
    if !file_type.is_dir() {
        return remove_leaf(path, &file_type);
    }

    let work = Work::default();
    work.lock().open.push(path.to_path_buf());
    std::thread::scope(|scope| {
        for _ in 1..threads() {
            // This thread works too, so fewer helpers only take longer.
            let _ = std::thread::Builder::new().spawn_scoped(scope, || work.run());
        }
        work.run();
    });
    let done = work.0.into_inner().unwrap_or_else(PoisonError::into_inner);
    if let Some(error) = done.error {
        return Err(error);
    }
    // Every directory comes after the one it is in.
    for dir in done.emptied.iter().rev() {
        remove_dir(dir)?;
    }
    Ok(())
}

/// Threads that empty directories side by side. Windows opens every file to
/// delete it and virus scanners look at each one, and Unix trees with
/// thousands of files also benefit from parallel directory traversal/unlink.
fn threads() -> usize {
    if cfg!(windows) {
        std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(8)
            .clamp(8, 16)
    } else {
        4
    }
}

/// The directories of a tree that is being removed.
#[derive(Default)]
struct Work(Mutex<Progress>, Condvar);

#[derive(Default)]
struct Progress {
    /// Still to be emptied.
    open: Vec<PathBuf>,
    /// Directories that a thread is emptying now.
    busy: usize,
    emptied: Vec<PathBuf>,
    /// The first failure. It ends the work.
    error: Option<io::Error>,
}

impl Work {
    fn lock(&self) -> MutexGuard<'_, Progress> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Empty directories until none is left.
    fn run(&self) {
        let mut progress = self.lock();
        while progress.error.is_none() {
            let Some(dir) = progress.open.pop() else {
                if progress.busy == 0 {
                    break;
                }
                progress = self
                    .1
                    .wait(progress)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            progress.busy += 1;
            drop(progress);
            let result = empty(&dir);
            progress = self.lock();
            progress.busy -= 1;
            let should_notify = match result {
                Ok(inside) => {
                    let added = !inside.is_empty();
                    progress.open.extend(inside);
                    progress.emptied.push(dir);
                    added || progress.busy == 0
                }
                Err(error) => {
                    progress.error.get_or_insert(error);
                    true
                }
            };
            if should_notify {
                self.1.notify_all();
            }
        }
    }
}

/// Remove everything in `dir` but the directories, and return those.
fn empty(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut inside = Vec::new();
    let entries = match read_dir_retrying(dir) {
        Ok(entries) => entries,
        Err(error) if gone(&error, dir) => return Ok(inside),
        Err(error) => return Err(error),
    };
    let mut dir_unlocked = false;
    let mut interrupted = 0u32;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => {
                interrupted = 0;
                entry
            }
            Err(error)
                if error.kind() == io::ErrorKind::Interrupted
                    && interrupted < MAX_INTERRUPTED_RETRIES =>
            {
                interrupted += 1;
                if interrupted > 1 {
                    std::thread::sleep(Duration::from_millis(u64::from(interrupted) * 10));
                }
                continue;
            }
            // The directory itself went away mid-listing; there is nothing
            // left to list.
            Err(error) if gone(&error, dir) => break,
            Err(error) => return Err(error),
        };
        let file_type = match retry_interrupted(|| entry.file_type()) {
            Ok(file_type) => file_type,
            Err(error) if gone(&error, &entry.path()) => continue,
            Err(error) => return Err(error),
        };
        if file_type.is_dir() {
            inside.push(entry.path());
        } else if let Err(error) = remove_leaf(&entry.path(), &file_type) {
            if error.kind() == io::ErrorKind::PermissionDenied && !dir_unlocked {
                make_accessible(dir);
                dir_unlocked = true;
                remove_leaf(&entry.path(), &file_type)?;
            } else {
                return Err(error);
            }
        }
    }
    Ok(inside)
}

/// Whether `error` only says that `path` is no longer there. Not every
/// system reports that as "not found": listing a directory that another
/// process removed in the meantime fails with "invalid argument" on some
/// macOS versions. So when the kind is something else, look again.
fn gone(error: &io::Error, path: &Path) -> bool {
    error.kind() == io::ErrorKind::NotFound
        || matches!(
            retry_interrupted(|| fs::symlink_metadata(path)),
            Err(error) if error.kind() == io::ErrorKind::NotFound
        )
}

fn tolerate_missing(result: io::Result<()>, path: &Path) -> io::Result<()> {
    match result {
        Err(error) if gone(&error, path) => Ok(()),
        other => other,
    }
}

#[cfg(windows)]
fn read_dir_retrying(dir: &Path) -> io::Result<fs::ReadDir> {
    let mut out = None;
    retry_windows_busy(
        || {
            out = Some(fs::read_dir(dir)?);
            Ok(())
        },
        || {
            make_accessible(dir);
            clear_read_only(dir);
        },
    )?;
    out.ok_or_else(|| io::Error::other("read_dir succeeded without iterator"))
}

#[cfg(not(windows))]
fn read_dir_retrying(dir: &Path) -> io::Result<fs::ReadDir> {
    match retry_interrupted(|| fs::read_dir(dir)) {
        Ok(entries) => Ok(entries),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            make_accessible(dir);
            retry_interrupted(|| fs::read_dir(dir))
        }
        Err(error) => Err(error),
    }
}

const MAX_INTERRUPTED_RETRIES: u32 = 8;

/// Retry a filesystem call briefly on `ErrorKind::Interrupted` (`EINTR`).
/// Bounded so a permanently wedged or disconnected mount still surfaces
/// `Interrupted` cleanly instead of spinning forever.
fn retry_interrupted<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut attempt = 0u32;
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(error)
                if error.kind() == io::ErrorKind::Interrupted
                    && attempt < MAX_INTERRUPTED_RETRIES =>
            {
                attempt += 1;
                if attempt > 1 {
                    std::thread::sleep(Duration::from_millis(u64::from(attempt) * 10));
                }
            }
            Err(error) => return Err(error),
        }
    }
}

/// Retry a remove operation briefly on Windows when a virus scanner or
/// recently-exited child handle transiently holds the file or directory open
/// (`ERROR_ACCESS_DENIED` = 5 for `STATUS_DELETE_PENDING` / image-section
/// teardown right after process termination, `ERROR_SHARING_VIOLATION` = 32,
/// `ERROR_LOCK_VIOLATION` = 33, `ERROR_DIR_NOT_EMPTY` = 145). Bounded to ~4.25 s
/// total so long-held locks and real ACL denials still fail cleanly and the
/// worker quarantines the attempt rather than claiming cleanup succeeded.
#[cfg(windows)]
fn retry_windows_busy(
    mut op: impl FnMut() -> io::Result<()>,
    mut on_permission_denied: impl FnMut(),
) -> io::Result<()> {
    let mut attempt = 0u32;
    let mut cleared = false;
    loop {
        match op() {
            Ok(()) => return Ok(()),
            Err(error)
                if matches!(error.raw_os_error(), Some(5 | 32 | 33 | 145)) && attempt < 12 =>
            {
                if error.raw_os_error() == Some(5) && !cleared {
                    on_permission_denied();
                    cleared = true;
                    match op() {
                        Ok(()) => return Ok(()),
                        Err(retry_err)
                            if !matches!(retry_err.raw_os_error(), Some(5 | 32 | 33 | 145)) =>
                        {
                            return Err(retry_err);
                        }
                        Err(_) => {}
                    }
                }
                attempt += 1;
                let delay_ms = (50 * u64::from(attempt)).min(500);
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(not(windows))]
fn retry_windows_busy(
    mut op: impl FnMut() -> io::Result<()>,
    _on_permission_denied: impl FnMut(),
) -> io::Result<()> {
    retry_interrupted(&mut op)
}

/// Remove an empty directory.
fn remove_dir(dir: &Path) -> io::Result<()> {
    let unlock = || {
        if let Some(parent) = dir.parent() {
            make_accessible(parent);
        }
        clear_read_only(dir);
    };
    match retry_windows_busy(|| fs::remove_dir(dir), unlock) {
        #[cfg(not(windows))]
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            unlock();
            tolerate_missing(retry_interrupted(|| fs::remove_dir(dir)), dir)
        }
        other => tolerate_missing(other, dir),
    }
}

/// Remove anything that is not a real directory: a file, a link of any kind
/// or a special file.
fn remove_leaf(path: &Path, file_type: &FileType) -> io::Result<()> {
    if is_directory_link(file_type) {
        return remove_dir(path);
    }
    let unlock = || {
        if !file_type.is_symlink() {
            clear_read_only(path);
        }
    };
    match retry_windows_busy(|| fs::remove_file(path), unlock) {
        #[cfg(not(windows))]
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            unlock();
            tolerate_missing(retry_interrupted(|| fs::remove_file(path)), path)
        }
        other => tolerate_missing(other, path),
    }
}

/// Directory symlinks and junctions on Windows are removed like directories.
#[cfg(windows)]
fn is_directory_link(file_type: &FileType) -> bool {
    use std::os::windows::fs::FileTypeExt;
    file_type.is_symlink_dir()
}

#[cfg(not(windows))]
fn is_directory_link(_file_type: &FileType) -> bool {
    false
}

/// Let the owner list and change a directory before it is emptied. Failure
/// is left for the operation that follows to report.
#[cfg(unix)]
fn make_accessible(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(metadata) = fs::symlink_metadata(dir) {
        let mode = metadata.permissions().mode();
        if metadata.is_dir() && mode & 0o700 != 0o700 {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode | 0o700));
        }
    }
}

#[cfg(not(unix))]
fn make_accessible(_dir: &Path) {}

/// Clear the Windows read-only attribute of a file or directory that is not
/// a link. Failure is left for the retry that follows to report.
#[cfg(windows)]
fn clear_read_only(path: &Path) {
    if let Ok(metadata) = fs::symlink_metadata(path)
        && !metadata.file_type().is_symlink()
    {
        let mut permissions = metadata.permissions();
        if permissions.readonly() {
            // On Windows this clears one attribute bit; it grants nothing.
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            let _ = fs::set_permissions(path, permissions);
        }
    }
}

/// On Unix, deleting an entry needs write access to its directory, which
/// [`make_accessible`] has already arranged; the entry's own mode is
/// irrelevant.
#[cfg(not(windows))]
fn clear_read_only(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_interrupted_recovers_from_transient_eintr() {
        let mut calls = 0u32;
        let value = retry_interrupted(|| {
            calls += 1;
            if calls <= 3 {
                Err(io::Error::new(io::ErrorKind::Interrupted, "transient"))
            } else {
                Ok(42)
            }
        })
        .unwrap();
        assert_eq!(value, 42);
        assert_eq!(calls, 4);
    }

    #[test]
    fn retry_interrupted_bounds_persistent_eintr_and_skips_other_errors() {
        let mut calls = 0u32;
        let err = retry_interrupted::<()>(|| {
            calls += 1;
            Err(io::Error::new(io::ErrorKind::Interrupted, "persistent"))
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert_eq!(calls, MAX_INTERRUPTED_RETRIES + 1);

        let mut other_calls = 0u32;
        let err = retry_interrupted::<()>(|| {
            other_calls += 1;
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(other_calls, 1);
    }
}
