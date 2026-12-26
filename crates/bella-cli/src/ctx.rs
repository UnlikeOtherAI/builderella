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

/// A single-threaded runtime for short-lived or waiting CLI commands
/// (`wait`, `logs`, `submit --wait`, `worker enroll`, `advisor`). Spawns no
/// extra worker threads, keeping process memory and OS thread count minimal.
pub fn single_thread_runtime() -> CliResult<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| CliError::local(format!("could not start the async runtime: {error}")))
}

/// A bounded multi-threaded runtime for the worker daemon.
///
/// Build commands execute in external child processes, so the worker's async
/// runtime only handles one WebSocket control connection, periodic telemetry,
/// and object HTTP transfers. Capping worker threads at 2–4 avoids spawning
/// 32+ idle threads and glibc malloc arenas on high-core-count machines.
pub fn worker_runtime() -> CliResult<tokio::runtime::Runtime> {
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(2);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cpus.clamp(2, 4))
        .max_blocking_threads(16)
        .thread_keep_alive(std::time::Duration::from_secs(5))
        .enable_all()
        .thread_name("bella-worker")
        .build()
        .map_err(|error| CliError::local(format!("could not start the async runtime: {error}")))
}

/// A bounded multi-threaded runtime for the fleet controller daemon.
pub fn controller_runtime() -> CliResult<tokio::runtime::Runtime> {
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(2);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cpus.clamp(2, 4))
        .max_blocking_threads(24)
        .thread_keep_alive(std::time::Duration::from_secs(5))
        .enable_all()
        .thread_name("bella-ctrl")
        .build()
        .map_err(|error| CliError::local(format!("could not start the async runtime: {error}")))
}

/// Completes on Ctrl-C, and on Unix also on `SIGTERM`.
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
