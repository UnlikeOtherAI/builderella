//! `bella controller run` and `bella controller pair`.

use crate::cli::{ControllerCompactArgs, ControllerRunArgs, PairArgs};
use crate::ctx::Ctx;
#[cfg(feature = "controller")]
use crate::ctx::{controller_runtime, shutdown_signal};
use crate::error::{CliError, CliResult, Exit};
use crate::output::utc;
#[cfg(feature = "controller")]
use bella_controller::{
    ADMIN_TOKEN_FILE, AlertConfig, Controller, ControllerConfig, ControllerHandle, Tls,
};
use bella_core::api::CreatePairingCodeRequest;
#[cfg(feature = "controller")]
use bella_recipe::units::parse_bytes;
use bella_recipe::units::parse_duration_secs;
use serde_json::json;
#[cfg(feature = "controller")]
use std::path::Path;

#[cfg(feature = "controller")]
fn config(args: &ControllerRunArgs) -> CliResult<ControllerConfig> {
    let data_dir = std::path::absolute(&args.data_dir).map_err(|error| {
        CliError::local(format!("--data-dir {}: {error}", args.data_dir.display()))
    })?;
    let mut config = ControllerConfig::new(data_dir, args.listen);
    config.public_url = args.public_url.clone();
    config.allow_insecure = args.allow_insecure;
    config.tls = if args.insecure_http {
        Tls::Disabled
    } else {
        Tls::SelfSigned {
            subject_alt_names: args.subject_alt_names.clone(),
        }
    };
    let duration = |flag: &str, text: &str| {
        parse_duration_secs(text)
            .map(std::time::Duration::from_secs)
            .map_err(|error| CliError::local(format!("--{flag}: {error}")))
    };
    config.tuning.warnings.queued = duration("warn-queued-after", &args.warn_queued_after)?;
    config.tuning.warnings.offline = duration("warn-offline-after", &args.warn_offline_after)?;
    config.tuning.thread_messages = !args.no_thread_messages;
    if let Some(text) = &args.artifact_retention {
        config.tuning.retention.artifacts = duration("artifact-retention", text)?;
    }
    if let Some(text) = &args.max_artifact_bytes {
        let trimmed = text.trim();
        config.tuning.retention.max_artifact_bytes =
            if trimmed.eq_ignore_ascii_case("unlimited") || trimmed.eq_ignore_ascii_case("none") {
                None
            } else {
                let bytes = parse_bytes(trimmed)
                    .map_err(|error| CliError::local(format!("--max-artifact-bytes: {error}")))?;
                (bytes > 0).then_some(bytes)
            };
    }
    if let Some(url) = &args.alert_webhook {
        let secret = match &args.alert_secret_file {
            Some(path) => Some(alert_secret(path)?),
            None => None,
        };
        config.alerts = Some(AlertConfig {
            url: url.clone(),
            secret,
            interval: duration("alert-interval", &args.alert_interval)?,
        });
    }
    Ok(config)
}

/// The signing key, read from a file so that it stays out of the process
/// list and shell history. Surrounding whitespace is not part of it.
#[cfg(feature = "controller")]
fn alert_secret(path: &Path) -> CliResult<Vec<u8>> {
    let text = std::fs::read(path).map_err(|error| {
        CliError::local(format!("--alert-secret-file {}: {error}", path.display()))
    })?;
    let secret = text.trim_ascii();
    if secret.is_empty() {
        return Err(CliError::local(format!(
            "--alert-secret-file {} is empty",
            path.display()
        )));
    }
    Ok(secret.to_vec())
}

/// Tell the operator what is running, and hand out the bootstrap token on
/// the first start only.
#[cfg(feature = "controller")]
fn announce(ctx: &Ctx, handle: &ControllerHandle, args: &ControllerRunArgs) -> CliResult<()> {
    let url = handle.public_url();
    let fingerprint = handle.fingerprint.map(|fp| fp.to_string());
    tracing::info!(addr = %handle.local_addr, %url, "controller listening");
    eprintln!("controller listening on {} ({url})", handle.local_addr);
    match &fingerprint {
        Some(fingerprint) => eprintln!("certificate fingerprint {fingerprint}"),
        None => eprintln!(
            "warning: plain HTTP, no TLS: tokens and source cross the network unencrypted"
        ),
    }
    if bella_controller::dashboard_embedded() {
        eprintln!("dashboard at {url}/");
    } else {
        eprintln!(
            "dashboard: not built into this binary; {url}/ serves a placeholder page \
             (the API and the command line work without it)"
        );
    }
    tracing::info!(
        embedded = bella_controller::dashboard_embedded(),
        "dashboard"
    );
    if let Some(token) = &handle.bootstrap_admin_token {
        let token_file = args.data_dir.join(ADMIN_TOKEN_FILE);
        eprintln!();
        eprintln!("first start: the administrator token is shown once below. Store it safely;");
        eprintln!("anyone who holds it controls this fleet.");
        eprintln!();
        eprintln!("    {token}");
        eprintln!();
        eprintln!(
            "It is also kept, readable by this account only, in {}.",
            token_file.display()
        );
        eprintln!(
            "On this host, `bella login --local --data-dir {}` uses it.",
            args.data_dir.display()
        );
        eprintln!();
    }
    if let Some(path) = &args.ready_file {
        write_ready_file(path, &url, fingerprint.as_deref())?;
    }
    if ctx.out.json {
        ctx.out.print_json(&json!({
            "url": url,
            "fingerprint": fingerprint,
            "listen": handle.local_addr.to_string(),
            "epoch": handle.epoch(),
        }));
    }
    Ok(())
}

/// Write `{"url", "fingerprint"}` so that a script can find the controller.
/// Written to a temporary name and renamed, so a reader never sees half.
#[cfg(feature = "controller")]
fn write_ready_file(path: &Path, url: &str, fingerprint: Option<&str>) -> CliResult<()> {
    let body = serde_json::to_vec_pretty(&json!({ "url": url, "fingerprint": fingerprint }))
        .map_err(|error| CliError::local(error.to_string()))?;
    let partial = path.with_extension("partial");
    std::fs::write(&partial, body)
        .and_then(|()| std::fs::rename(&partial, path))
        .map_err(|error| {
            CliError::local(format!(
                "cannot write the ready file {}: {error}",
                path.display()
            ))
        })
}

#[cfg(feature = "controller")]
pub fn run(ctx: &Ctx, args: &ControllerRunArgs) -> CliResult<Exit> {
    #[cfg(windows)]
    if bella_service::running_as_service() {
        return run_as_windows_service(args.clone());
    }
    let config = config(args)?;
    controller_runtime()?.block_on(async {
        let handle = Controller::start(config)
            .await
            .map_err(|error| CliError::local(format!("the controller could not start: {error}")))?;
        announce(ctx, &handle, args)?;
        shutdown_signal().await;
        eprintln!("stopping the controller");
        handle.shutdown().await;
        Ok(Exit::Success)
    })
}

#[cfg(not(feature = "controller"))]
pub fn run(_ctx: &Ctx, _args: &ControllerRunArgs) -> CliResult<Exit> {
    Err(CliError::local(
        "this slim `bella` build does not include the controller; run a controller-enabled build \
         on the controller host",
    ))
}

/// The controller under the Windows Service Control Manager: no console,
/// the stop request comes as a [`bella_service::ShutdownSignal`].
#[cfg(all(windows, feature = "controller"))]
fn run_as_windows_service(args: ControllerRunArgs) -> CliResult<Exit> {
    let name = std::env::var(bella_service::ENV_SERVICE_NAME)
        .unwrap_or_else(|_| bella_service::Role::Controller.default_name().to_string());
    bella_service::run_as_service(&name, move |signal| -> Result<(), String> {
        let config = config(&args).map_err(|error| error.message)?;
        let rt = controller_runtime().map_err(|error| error.message)?;
        rt.block_on(async {
            let handle = Controller::start(config)
                .await
                .map_err(|error| format!("the controller could not start: {error}"))?;
            tracing::info!(
                addr = %handle.local_addr,
                url = %handle.public_url(),
                fingerprint = %handle.fingerprint.map(|fp| fp.to_string()).unwrap_or_default(),
                dashboard_embedded = bella_controller::dashboard_embedded(),
                first_start = handle.bootstrap_admin_token.is_some(),
                "controller running as a service; the admin token, on a first start, is in the \
                 data directory"
            );
            let waiter = tokio::task::spawn_blocking(move || signal.wait());
            let _ = waiter.await;
            handle.shutdown().await;
            Ok::<(), String>(())
        })
    })
    .map_err(|error| CliError::local(error.to_string()))?;
    Ok(Exit::Success)
}

pub fn pair(ctx: &Ctx, args: &PairArgs) -> CliResult<Exit> {
    let ttl = parse_duration_secs(&args.ttl)
        .map_err(|error| CliError::local(format!("--ttl: {error}")))?;
    let client = ctx.blocking()?;
    let response = client.create_pairing_code(&CreatePairingCodeRequest {
        profile: crate::admin::profile(args.profile),
        ttl_secs: Some(ttl),
    })?;
    ctx.out.note(format!(
        "single use, valid until {}. Give it to the new machine over a channel you trust:",
        utc(response.expires_at)
    ));
    ctx.out.emit(
        &json!({ "enrollment": response.enrollment, "expires_at": response.expires_at }),
        || response.enrollment.clone(),
    );
    ctx.out
        .note("on the new machine: bella worker enroll '<the string above>' --data-dir <dir>");
    Ok(Exit::Success)
}

#[cfg(feature = "controller")]
pub fn compact(ctx: &Ctx, args: &ControllerCompactArgs) -> CliResult<Exit> {
    let data_dir = std::path::absolute(&args.data_dir).map_err(|error| {
        CliError::local(format!("--data-dir {}: {error}", args.data_dir.display()))
    })?;
    let report = Controller::compact_ledger(&data_dir)
        .map_err(|error| CliError::local(format!("ledger compaction failed: {error}")))?;
    let saved = report.before_bytes.saturating_sub(report.after_bytes);
    ctx.out.emit(
        &json!({
            "before_bytes": report.before_bytes,
            "after_bytes": report.after_bytes,
            "saved_bytes": saved,
            "before_freelist_pages": report.before_freelist_pages,
            "after_freelist_pages": report.after_freelist_pages,
            "incremental_auto_vacuum": report.incremental_auto_vacuum,
            "logs_compacted_attempts": report.logs_compacted_attempts,
            "log_chunks_removed": report.log_chunks_removed,
        }),
        || {
            format!(
                "compacted ledger: {} -> {} bytes (reclaimed {} bytes, freelist {} -> {} pages, \
                 log compaction: {} attempts / {} chunks removed, incremental_auto_vacuum={})",
                report.before_bytes,
                report.after_bytes,
                saved,
                report.before_freelist_pages,
                report.after_freelist_pages,
                report.logs_compacted_attempts,
                report.log_chunks_removed,
                report.incremental_auto_vacuum,
            )
        },
    );
    Ok(Exit::Success)
}

#[cfg(all(test, feature = "controller"))]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command, ControllerCmd};
    use clap::Parser;
    use std::time::Duration;

    fn parse_run_args(extra: &[&str]) -> ControllerRunArgs {
        let mut argv = vec![
            "bella",
            "controller",
            "run",
            "--data-dir",
            "/tmp/bella-test",
        ];
        argv.extend_from_slice(extra);
        let cli = Cli::try_parse_from(argv).expect("cli should parse");
        match cli.command {
            Command::Controller(ControllerCmd::Run(args)) => *args,
            _ => panic!("expected controller run command"),
        }
    }

    #[test]
    fn retention_flags_override_defaults() {
        let args = parse_run_args(&[
            "--artifact-retention",
            "48h",
            "--max-artifact-bytes",
            "50GiB",
        ]);
        let cfg = config(&args).expect("config should parse");
        assert_eq!(
            cfg.tuning.retention.artifacts,
            Duration::from_secs(48 * 3600)
        );
        assert_eq!(
            cfg.tuning.retention.max_artifact_bytes,
            Some(50 * 1024 * 1024 * 1024)
        );

        let unlimited = parse_run_args(&["--max-artifact-bytes", "unlimited"]);
        assert_eq!(
            config(&unlimited)
                .expect("unlimited should parse")
                .tuning
                .retention
                .max_artifact_bytes,
            None
        );

        let zero = parse_run_args(&["--max-artifact-bytes", "0B"]);
        assert_eq!(
            config(&zero)
                .expect("0B should parse")
                .tuning
                .retention
                .max_artifact_bytes,
            None
        );
    }
}

#[cfg(not(feature = "controller"))]
pub fn compact(_ctx: &Ctx, _args: &ControllerCompactArgs) -> CliResult<Exit> {
    Err(CliError::local(
        "this slim `bella` build does not include the controller; run a controller-enabled build \
         on the controller host",
    ))
}
