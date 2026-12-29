//! Diagnostics: `tracing` to standard error, or to daily rotating log files
//! whenever `BELLA_SERVICE_LOG_DIR` is configured (or when running as a
//! Windows service, which has no standard error).

use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

fn resolved_log_dir() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("BELLA_SERVICE_LOG_DIR")
        && !raw.is_empty()
    {
        return Some(PathBuf::from(raw));
    }
    #[cfg(all(windows, any(feature = "controller", feature = "worker")))]
    if bella_service::running_as_service() {
        return bella_service::service_log_dir();
    }
    None
}

/// Install the subscriber. `RUST_LOG` wins; otherwise `default` (a level
/// such as `warn`) is raised one step per `-v`.
///
/// When `BELLA_SERVICE_LOG_DIR` is set for a daemon (controller, worker, or
/// advisor), diagnostics write to daily rotating files
/// (`<prefix>-YYYY-MM-DD.log`) with a 64 MiB per-file cap and 14-day automatic
/// pruning on all platforms.
pub fn init(verbose: u8, default: &str, service_prefix: Option<&str>) {
    let levels = ["error", "warn", "info", "debug", "trace"];
    let base = levels
        .iter()
        .position(|level| *level == default)
        .unwrap_or(1);
    let level = levels[(base + verbose as usize).min(levels.len() - 1)];
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));

    if let Some(prefix) = service_prefix
        && let Some(dir) = resolved_log_dir()
    {
        let files = daily::DailyFiles::new(dir, prefix);
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(move || files.writer())
            .try_init();
        return;
    }

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .try_init();
}

mod daily {
    //! One log file per UTC day: `<prefix>-YYYY-MM-DD.log` in the service's
    //! log directory, capped at 64 MiB per file (rotating to `.1.log`) and
    //! automatically pruning files older than 14 days.

    use std::fs::{File, OpenOptions};
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, PoisonError};

    const MAX_DAILY_LOG_BYTES: u64 = 64 * 1024 * 1024;
    const RETENTION_DAYS: i64 = 14;

    #[derive(Clone)]
    pub struct DailyFiles {
        inner: Arc<Mutex<State>>,
    }

    struct State {
        dir: PathBuf,
        prefix: String,
        max_bytes: u64,
        retention_days: i64,
        day: i64,
        written_bytes: u64,
        file: Option<File>,
    }

    pub struct Writer(Arc<Mutex<State>>);

    impl DailyFiles {
        pub fn new(dir: PathBuf, prefix: &str) -> Self {
            Self::with_limits(dir, prefix, MAX_DAILY_LOG_BYTES, RETENTION_DAYS)
        }

        fn with_limits(dir: PathBuf, prefix: &str, max_bytes: u64, retention_days: i64) -> Self {
            let _ = std::fs::create_dir_all(&dir);
            let clean_prefix = if prefix.is_empty() { "bella" } else { prefix };
            prune_old_logs(&dir, clean_prefix, today(), retention_days);
            Self {
                inner: Arc::new(Mutex::new(State {
                    dir,
                    prefix: clean_prefix.to_string(),
                    max_bytes,
                    retention_days,
                    day: -1,
                    written_bytes: 0,
                    file: None,
                })),
            }
        }

        pub fn writer(&self) -> Writer {
            Writer(self.inner.clone())
        }
    }

    fn today() -> i64 {
        (bella_core::UnixMillis::now().0 / 86_400_000) as i64
    }

    fn log_filename(prefix: &str, day: i64, rotated: bool) -> String {
        let (year, month, date) = crate::output::civil_from_days(day);
        if rotated {
            format!("{prefix}-{year:04}-{month:02}-{date:02}.1.log")
        } else {
            format!("{prefix}-{year:04}-{month:02}-{date:02}.log")
        }
    }

    /// Days since 1970-01-01 for a proleptic Gregorian `(year, month, day)`.
    fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
        if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
            return None;
        }
        let y = year - i64::from(month <= 2);
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = (y - era * 400) as u64;
        let m = u64::from(month);
        let d = u64::from(day);
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        Some(era * 146_097 + doe as i64 - 719_468)
    }

    fn parse_log_day(file_name: &str, prefix: &str) -> Option<i64> {
        let rest = file_name.strip_prefix(prefix)?.strip_prefix('-')?;
        let date_part = rest
            .strip_suffix(".1.log")
            .or_else(|| rest.strip_suffix(".log"))?;
        if date_part.len() != 10 {
            return None;
        }
        let bytes = date_part.as_bytes();
        if bytes[4] != b'-' || bytes[7] != b'-' {
            return None;
        }
        let year: i64 = date_part[0..4].parse().ok()?;
        let month: u32 = date_part[5..7].parse().ok()?;
        let day: u32 = date_part[8..10].parse().ok()?;
        days_from_civil(year, month, day)
    }

    fn prune_old_logs(dir: &Path, prefix: &str, current_day: i64, retention_days: i64) {
        let cutoff = current_day - retention_days;
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if let Some(day) = parse_log_day(&name, prefix)
                && day < cutoff
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    impl State {
        fn open_for_day(&mut self, day: i64) -> io::Result<()> {
            let path = self.dir.join(log_filename(&self.prefix, day, false));
            let file = OpenOptions::new().create(true).append(true).open(&path)?;
            self.written_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
            self.file = Some(file);
            self.day = day;
            Ok(())
        }

        fn rotate_current(&mut self, day: i64) -> io::Result<()> {
            self.file = None;
            let active = self.dir.join(log_filename(&self.prefix, day, false));
            let backup = self.dir.join(log_filename(&self.prefix, day, true));
            let _ = std::fs::remove_file(&backup);
            if std::fs::rename(&active, &backup).is_err() {
                // On Windows if another handle is open briefly, truncate in place.
                let _ = OpenOptions::new().write(true).truncate(true).open(&active);
            }
            self.open_for_day(day)
        }

        fn write_for_day(&mut self, day: i64, buf: &[u8]) -> io::Result<usize> {
            if self.day != day || self.file.is_none() {
                if self.day != -1 && self.day != day {
                    prune_old_logs(&self.dir, &self.prefix, day, self.retention_days);
                }
                self.open_for_day(day)?;
            }
            if self.max_bytes > 0
                && self.written_bytes > 0
                && self.written_bytes.saturating_add(buf.len() as u64) > self.max_bytes
            {
                self.rotate_current(day)?;
            }
            match self.file.as_mut() {
                Some(file) => {
                    let n = file.write(buf)?;
                    self.written_bytes = self.written_bytes.saturating_add(n as u64);
                    Ok(n)
                }
                None => Ok(buf.len()),
            }
        }
    }

    impl Write for Writer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            state.write_for_day(today(), buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            match state.file.as_mut() {
                Some(file) => file.flush(),
                None => Ok(()),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn daily_files_rotate_at_size_cap_and_prune_old_logs() {
            let dir = tempfile::tempdir().unwrap();
            let day = days_from_civil(2026, 12, 29).unwrap();
            let old_file = dir.path().join("bella-worker-2026-12-01.log");
            let recent_file = dir.path().join("bella-worker-2026-12-20.log");
            let unrelated = dir.path().join("other-2020-01-01.log");
            std::fs::write(&old_file, b"old").unwrap();
            std::fs::write(&recent_file, b"recent").unwrap();
            std::fs::write(&unrelated, b"keep").unwrap();

            prune_old_logs(dir.path(), "bella-worker", day, 14);
            assert!(!old_file.exists(), "logs older than 14 days must be pruned");
            assert!(recent_file.exists(), "recent logs must be kept");
            assert!(unrelated.exists(), "unrelated files must never be touched");

            let files = DailyFiles::with_limits(dir.path().to_path_buf(), "bella-worker", 32, 14);
            {
                let mut state = files.inner.lock().unwrap();
                state.write_for_day(day, b"01234567890123456789\n").unwrap();
                state
                    .write_for_day(day, b"second-line-causes-roll\n")
                    .unwrap();
            }
            let active = dir.path().join("bella-worker-2026-12-29.log");
            let rotated = dir.path().join("bella-worker-2026-12-29.1.log");
            assert_eq!(
                std::fs::read_to_string(&rotated).unwrap(),
                "01234567890123456789\n"
            );
            assert_eq!(
                std::fs::read_to_string(&active).unwrap(),
                "second-line-causes-roll\n"
            );
        }
    }
}
