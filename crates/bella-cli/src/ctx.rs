//! What every command shares: output mode, credentials, clients, the async
//! runtime and the shutdown signal.

use crate::error::{CliError, CliResult};
use crate::output::Out;
use bella_client::{BlockingClient, Client};
use bella_net::{ClientCredentials, CredentialsError, PrivateFileMode};
use std::path::PathBuf;

pub struct Ctx {
    pub out: Out,
    /// `--credentials` or `BELLA_CREDENTIALS`.
    pub credentials: Option<PathBuf>,
    pub verbose: u8,
}

impl Ctx {
    /// Where credentials are read from and saved to.
    pub fn credentials_path(&self) -> CliResult<PathBuf> {
        match &self.credentials {
            Some(path) => Ok(path.clone()),
            None => ClientCredentials::default_path().ok_or_else(|| {
                CliError::local(
                    "cannot tell where to keep credentials: no configuration directory is set \
                     in the environment; pass --credentials <file>",
                )
            }),
        }
    }

    /// The stored credentials, or `None` when there are none.
    pub fn try_credentials(&self) -> CliResult<Option<ClientCredentials>> {
        let path = self.credentials_path()?;
        match ClientCredentials::load(&path) {
            Ok((credentials, mode)) => {
                if let PrivateFileMode::TooOpen { mode } = mode {
                    self.out.note(format!(
                        "warning: {} is readable by other users (mode {mode:o}); treat its token \
                         as exposed, mint a new one and restrict the file to its owner",
                        path.display()
                    ));
                }
                Ok(Some(credentials))
            }
            Err(CredentialsError::File(error)) if error.is_not_found() => Ok(None),
            Err(error) => Err(CliError::local(error.to_string())),
        }
    }

    pub fn credentials(&self) -> CliResult<ClientCredentials> {
        self.try_credentials()?.ok_or_else(|| {
            CliError::local(format!(
                "not logged in: no credentials at {}; run `bella login <url> --fingerprint <fp> \
                 --token-stdin` first",
                self.credentials_path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default()
            ))
        })
    }

    pub fn client(&self) -> CliResult<Client> {
        let client = Client::from_credentials(&self.credentials()?)?;
        Ok(match crate::session::of_thread("cli") {
            Some(session) => client.for_session(&session.id),
            None => client,
        })
    }

    pub fn blocking(&self) -> CliResult<BlockingClient> {
        Ok(BlockingClient::from_client(self.client()?)?)
    }
}

/// A single-threaded runtime for short-lived client commands (`wait`, `logs`,
/// `worker enroll`, `advisor`). Spawns zero background Tokio worker threads so
/// commands like `bella wait` stay at minimal RSS and thread count.
pub fn runtime() -> CliResult<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| CliError::local(format!("could not start the async runtime: {error}")))
}

/// Compact runtime for the worker daemon: one dedicated async I/O thread for
/// the WebSocket and HTTP/2 object transfers plus a bounded blocking pool that
/// reclaims idle threads promptly.
#[cfg(feature = "worker")]
pub fn worker_runtime() -> CliResult<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(8)
        .thread_keep_alive(std::time::Duration::from_secs(10))
        .thread_stack_size(512 * 1024)
        .enable_all()
        .thread_name("bella-worker")
        .build()
        .map_err(|error| CliError::local(format!("could not start the worker runtime: {error}")))
}

/// Bounded multi-threaded runtime for the central controller.
#[cfg(feature = "controller")]
pub fn controller_runtime() -> CliResult<tokio::runtime::Runtime> {
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 8));
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(32)
        .thread_keep_alive(std::time::Duration::from_secs(15))
        .enable_all()
        .thread_name("bella-ctrl")
        .build()
        .map_err(|error| {
            CliError::local(format!("could not start the controller runtime: {error}"))
        })
}

/// Local host name without requiring `bella-probe` in slim client-only builds.
pub fn hostname() -> String {
    #[cfg(feature = "worker")]
    {
        bella_probe::hostname()
    }
    #[cfg(not(feature = "worker"))]
    {
        for var in ["HOSTNAME", "COMPUTERNAME"] {
            if let Ok(name) = std::env::var(var) {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
        #[cfg(target_os = "linux")]
        if let Ok(name) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        if let Ok(output) = std::process::Command::new("hostname").output()
            && output.status.success()
        {
            let name = String::from_utf8_lossy(&output.stdout);
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        "unknown".to_string()
    }
}

/// Completes on Ctrl-C, and on Unix also on `SIGTERM`.
#[cfg(any(feature = "controller", feature = "worker"))]
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
                return;
            }
            Err(error) => tracing::warn!(%error, "cannot listen for SIGTERM; only Ctrl-C stops"),
        }
    }
    if let Err(error) = tokio::signal::ctrl_c().await {
        tracing::warn!(%error, "cannot listen for Ctrl-C");
        std::future::pending::<()>().await;
    }
}

/// Completes on Ctrl-C only: the "stop waiting" gesture of `wait` and
/// `submit --wait`.
pub async fn interrupted() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}
