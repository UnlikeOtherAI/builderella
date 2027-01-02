//! The connection loop: connect with backoff, greet, reconcile, then move
//! messages until the connection ends, and start over.
//!
//! Three things run side by side on one connection and none waits for
//! another: reading and applying controller messages, the heartbeat timer,
//! and the writer. The writer always sends replies and heartbeats before
//! events and log chunks, and log chunks are bounded by the unacknowledged
//! window, so a flood of output delays neither commands nor heartbeats.

use crate::core::{Core, WorkerError};
use crate::{Connection, Connector, WorkerConfig};
use bella_core::defaults;
use bella_core::protocol::{ControllerMsg, WorkerMsg};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

/// Run a blocking part of the daemon off the async threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, WorkerError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| WorkerError::Internal(format!("a worker task failed: {error}")))
}

pub(crate) async fn run(
    config: WorkerConfig,
    shutdown: impl Future<Output = ()>,
) -> Result<(), WorkerError> {
    let refresh_tools = config.hooks.inventory.is_none();
    let data_dir = config.data_dir.clone();
    let connector = config.connector.clone();
    let core = blocking(move || Core::start(config)).await??;
    core.spawn_protection_loop()?;

    tokio::pin!(shutdown);
    tokio::select! {
        () = &mut shutdown => {}
        () = connection_loop(core.clone(), connector) => {}
        () = refresh_capabilities(&core, &data_dir), if refresh_tools => {}
    }
    let stopping = core.clone();
    blocking(move || stopping.shutdown()).await?;
    release(core).await;
    Ok(())
}

/// Probe away from the heartbeat, protection and connection loops. A slow
/// probe can finish after shutdown starts, but it holds no core or directory
/// lock and cannot publish anything on its own.
///
/// Applies capability hysteresis: when a previously healthy capability fails a
/// probe (for example timing out under heavy CPU load), retries on a 60s
/// confirmation cadence instead of flapping immediately to `Unhealthy`, and
/// uses bounded exponential backoff (`60s -> 120s -> 240s -> 600s`) while any
/// capability is `Unhealthy` so transient failures recover quickly.
async fn refresh_capabilities(core: &Arc<Core>, data_dir: &std::path::Path) {
    let mut hysteresis = crate::inventory::CapabilityHysteresis::with_startup_suspects(
        core.startup_suspect_capabilities.clone(),
    );
    let mut next_interval = hysteresis.initial_interval(&core.inventory.borrow().capabilities);
    // Run periodic background probes with lower concurrency and a wider
    // deadline so multi-process shims (such as Windows `npm.cmd`) and Rust
    // toolchains do not starve each other or time out under heavy build load.
    let refresh_options = bella_probe::ProbeOptions {
        timeout: Duration::from_secs(30),
        max_parallel: 2,
        ..bella_probe::ProbeOptions::default()
    };
    loop {
        tokio::time::sleep(next_interval).await;
        let opts = refresh_options.clone();
        match blocking(move || bella_probe::detect_capabilities(&opts)).await {
            Ok(observed) => {
                let previous = core.inventory.borrow().capabilities.clone();
                let (capabilities, interval) = hysteresis.reconcile(&previous, observed);
                next_interval = interval;
                let worker = core.clone();
                let dir = data_dir.to_owned();
                if let Err(error) = blocking(move || {
                    crate::inventory::update_capabilities(&dir, &worker.inventory, capabilities);
                })
                .await
                {
                    tracing::warn!(%error, "could not publish worker capabilities");
                }
            }
            Err(error) => {
                tracing::warn!(%error, "could not refresh worker capabilities");
                next_interval = crate::inventory::NORMAL_REFRESH_INTERVAL;
            }
        }
    }
}

/// How long `run` waits for the last users of the core to finish.
const LAST_HOLDERS: Duration = Duration::from_secs(10);

/// Drop the core, and with it the data directory's lock, once nothing else
/// holds it. A blocking call that the dropped connection left running can
/// outlive `shutdown` by a moment; a daemon started right after `run`
/// returns would otherwise find the directory still locked.
async fn release(mut core: Arc<Core>) {
    let deadline = std::time::Instant::now() + LAST_HOLDERS;
    loop {
        match Arc::try_unwrap(core) {
            Ok(last) => {
                // Closing the journal can touch the disk.
                let _ = blocking(move || drop(last)).await;
                return;
            }
            Err(shared) if std::time::Instant::now() >= deadline => {
                tracing::warn!(
                    holders = Arc::strong_count(&shared) - 1,
                    "worker parts were still running at shutdown; the data directory stays \
                     locked until they finish"
                );
                return;
            }
            Err(shared) => {
                core = shared;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}

/// A small xorshift generator for backoff jitter; nothing here needs to be
/// unpredictable.
struct Jitter(u64);

impl Jitter {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15);
        Self(nanos | 1)
    }

    /// A duration in `[0, limit]`.
    fn up_to(&mut self, limit: Duration) -> Duration {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        let millis = limit.as_millis().min(u128::from(u64::MAX)) as u64;
        Duration::from_millis(if millis == 0 {
            0
        } else {
            self.0 % (millis + 1)
        })
    }
}

/// The delay before connection attempt number `failures + 1`: the minimum
/// doubled per failure up to the maximum, plus a random part of up to half.
fn backoff(min: Duration, max: Duration, failures: u32, jitter: &mut Jitter) -> Duration {
    let doubled = min.saturating_mul(1u32.checked_shl(failures.min(16)).unwrap_or(u32::MAX));
    let base = doubled.min(max.max(min));
    base + jitter.up_to(base / 2)
}

async fn connection_loop(core: Arc<Core>, connector: Arc<dyn Connector>) {
    let mut jitter = Jitter::new();
    let mut failures = 0u32;
    let mut last_error: Option<String> = None;
    loop {
        match connector.connect().await {
            Ok(connection) => {
                last_error = None;
                let served = serve(&core, connection).await;
                match served {
                    Ok(reason) => {
                        tracing::info!(%reason, "control connection ended");
                        failures = 0;
                    }
                    Err(reason) => {
                        tracing::warn!(%reason, "control connection failed");
                        failures = failures.saturating_add(1);
                    }
                }
            }
            Err(error) => {
                let text = error.to_string();
                let changed = last_error.as_deref() != Some(text.as_str());
                if failures == 0 || changed || failures.is_multiple_of(10) {
                    let hint = connect_failure_hint(&text);
                    if let Some(hint) = hint {
                        tracing::warn!(
                            %error,
                            attempt = failures + 1,
                            hint,
                            "could not connect to the controller"
                        );
                    } else {
                        tracing::warn!(
                            %error,
                            attempt = failures + 1,
                            "could not connect to the controller"
                        );
                    }
                } else {
                    tracing::debug!(%error, attempt = failures + 1, "could not connect to the controller");
                }
                last_error = Some(text);
                failures = failures.saturating_add(1);
            }
        }
        let delay = backoff(
            core.tuning.reconnect_min,
            core.tuning.reconnect_max,
            failures.saturating_sub(1),
            &mut jitter,
        );
        tokio::time::sleep(delay).await;
    }
}

fn connect_failure_hint(error: &str) -> Option<&'static str> {
    if cfg!(target_os = "macos")
        && (error.contains("os error 65") || error.contains("No route to host"))
    {
        return Some(
            "macOS Local Network privacy blocks unsigned or newly replaced LaunchAgent binaries \
             from reaching LAN hosts; sign `bella` with a stable Developer ID identifier or allow \
             it in System Settings -> Privacy & Security -> Local Network",
        );
    }
    None
}

/// Serve one connection. `Ok` when it was established and later ended,
/// `Err` when the handshake failed.
async fn serve(core: &Arc<Core>, connection: Connection) -> Result<String, String> {
    let Connection { tx, rx } = connection;

    // Subscribe before Hello so a refresh during the handshake is delivered.
    let inventory = core.inventory.subscribe();
    let greeter = core.clone();
    let (generation, hello) = blocking(move || greeter.hello())
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("could not prepare the greeting: {error}"))?;
    let outcome = serve_generation(core, generation, hello, tx, rx, inventory).await;
    core.disconnected(generation);
    outcome
}

async fn serve_generation(
    core: &Arc<Core>,
    generation: u64,
    hello: WorkerMsg,
    tx: mpsc::Sender<WorkerMsg>,
    mut rx: mpsc::Receiver<ControllerMsg>,
    inventory: tokio::sync::watch::Receiver<bella_core::machine::Inventory>,
) -> Result<String, String> {
    tx.send(hello)
        .await
        .map_err(|_| "the connection closed before the greeting".to_string())?;

    let welcome = tokio::time::timeout(core.tuning.handshake_timeout, rx.recv())
        .await
        .map_err(|_| "the controller did not answer the greeting in time".to_string())?;
    let heartbeat_interval = match welcome {
        Some(ControllerMsg::Welcome {
            protocol_version,
            controller_epoch,
            fleet_id,
            policy,
            heartbeat_interval_ms,
            ..
        }) => {
            let greeted = core.clone();
            blocking(move || {
                greeted.welcome(
                    generation,
                    protocol_version,
                    controller_epoch,
                    &fleet_id,
                    &policy,
                )
            })
            .await
            .map_err(|error| error.to_string())??;
            core.tuning.heartbeat_interval.unwrap_or_else(|| {
                if heartbeat_interval_ms == 0 {
                    defaults::HEARTBEAT_INTERVAL
                } else {
                    Duration::from_millis(heartbeat_interval_ms)
                }
            })
        }
        Some(ControllerMsg::Close { reason }) => {
            return Err(format!("the controller refused the connection: {reason}"));
        }
        Some(_) => return Err("the controller did not start with a welcome".to_string()),
        None => return Err("the connection closed during the greeting".to_string()),
    };

    let (control_tx, control_rx) = mpsc::unbounded_channel::<WorkerMsg>();
    let (hb_sync_tx, hb_sync_rx) = mpsc::unbounded_channel::<tokio::sync::oneshot::Sender<()>>();
    let ended = tokio::select! {
        reason = read(core, generation, &mut rx, &control_tx, &hb_sync_tx) => reason,
        reason = heartbeats(core, heartbeat_interval, &control_tx, inventory, hb_sync_rx) => reason,
        reason = write(core, generation, &tx, control_rx, &hb_sync_tx) => reason,
    };
    Ok(ended)
}

/// Apply controller messages in the order they arrive. Consecutive log
/// acknowledgements already queued in `rx` are coalesced into one journal
/// commit, preserving strict ordering against every other message type.
async fn read(
    core: &Arc<Core>,
    generation: u64,
    rx: &mut mpsc::Receiver<ControllerMsg>,
    control: &mpsc::UnboundedSender<WorkerMsg>,
    hb_sync: &mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>,
) -> String {
    // One at a time, and beside the messages that follow: T3 Code can take
    // seconds to answer.
    let threads = Arc::new(tokio::sync::Mutex::new(()));
    let mut pending: Option<ControllerMsg> = None;
    loop {
        let message = match pending.take() {
            Some(msg) => msg,
            None => match rx.recv().await {
                Some(msg) => msg,
                None => break,
            },
        };
        let message = match message {
            ControllerMsg::ThreadMessage {
                id,
                thread_ref,
                text,
                marker,
            } => {
                let program = crate::threads::program(&core.inventory.borrow());
                let (control, turn) = (control.clone(), threads.clone());
                tokio::spawn(async move {
                    let _turn = turn.lock().await;
                    let result =
                        crate::threads::deliver(program, &thread_ref, &text, &marker).await;
                    // Without a connection the controller asks again, and
                    // the message is found in the thread.
                    let _ = control.send(WorkerMsg::ThreadMessageResult { id, result });
                });
                continue;
            }
            ControllerMsg::LogsAcked {
                attempt_id,
                step,
                stream,
                through_offset,
            } => {
                let mut batch = vec![(attempt_id, step, stream, through_offset)];
                while batch.len() < 64 {
                    match rx.try_recv() {
                        Ok(ControllerMsg::LogsAcked {
                            attempt_id,
                            step,
                            stream,
                            through_offset,
                        }) => {
                            batch.push((attempt_id, step, stream, through_offset));
                        }
                        Ok(other) => {
                            pending = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                let handler = core.clone();
                if let Err(error) =
                    blocking(move || handler.on_logs_acked_batch(generation, &batch)).await
                {
                    return error.to_string();
                }
                continue;
            }
            message => message,
        };
        let handler = core.clone();
        let replies = match blocking(move || handler.on_message(generation, message)).await {
            Ok(Ok(replies)) => replies,
            Ok(Err(reason)) => return reason,
            Err(error) => return error.to_string(),
        };
        for reply in replies {
            if matches!(reply, WorkerMsg::OfferReply { .. }) {
                // Flush the refreshed budget and admission flags ahead of every
                // offer reply so the controller observes post-offer capacity
                // (including `allow_idle_entry = false` on accept and tighter
                // headroom on reject) before dispatching further queued work.
                let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                if hb_sync.send(ack_tx).is_ok() {
                    let _ = ack_rx.await;
                }
            }
            if control.send(reply).is_err() {
                return "the connection's writer ended".to_string();
            }
        }
    }
    "the controller closed the connection".to_string()
}

/// Send a heartbeat every interval, and at once whenever something a
/// scheduler cares about changed.
async fn heartbeats(
    core: &Arc<Core>,
    interval: Duration,
    control: &mpsc::UnboundedSender<WorkerMsg>,
    mut inventory: tokio::sync::watch::Receiver<bella_core::machine::Inventory>,
    mut sync_rx: mpsc::UnboundedReceiver<tokio::sync::oneshot::Sender<()>>,
) -> String {
    let mut pending_acks: Vec<tokio::sync::oneshot::Sender<()>> = Vec::new();
    loop {
        while let Ok(ack) = sync_rx.try_recv() {
            pending_acks.push(ack);
        }
        let reporter = core.clone();
        match blocking(move || reporter.heartbeat()).await {
            Ok(Ok(heartbeat)) => {
                if control.send(heartbeat).is_err() {
                    return "the connection's writer ended".to_string();
                }
            }
            Ok(Err(error)) => tracing::warn!(%error, "could not build a heartbeat"),
            Err(error) => return error.to_string(),
        }
        for ack in pending_acks.drain(..) {
            let _ = ack.send(());
        }
        if let Ok(ack) = sync_rx.try_recv() {
            pending_acks.push(ack);
            continue;
        }
        tokio::select! {
            () = tokio::time::sleep(interval) => {}
            () = core.heartbeat_wake.notified() => {}
            Some(ack) = sync_rx.recv() => {
                pending_acks.push(ack);
            }
            Ok(()) = inventory.changed() => {
                let updated = inventory.borrow_and_update().clone();
                if control.send(WorkerMsg::InventoryChanged { inventory: Box::new(updated) }).is_err() {
                    return "the connection's writer ended".to_string();
                }
            }
        }
    }
}

/// Move messages onto the connection: replies and heartbeats first, then
/// journaled events, then log chunks within the unacknowledged window.
async fn write(
    core: &Arc<Core>,
    generation: u64,
    tx: &mpsc::Sender<WorkerMsg>,
    mut control: mpsc::UnboundedReceiver<WorkerMsg>,
    hb_sync: &mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>,
) -> String {
    const CLOSED: &str = "the connection closed";
    loop {
        while let Ok(message) = control.try_recv() {
            if tx.send(message).await.is_err() {
                return CLOSED.to_string();
            }
        }
        let collector = core.clone();
        let (batch, next_flush_in) =
            match blocking(move || collector.collect_outbound(generation)).await {
                Ok(result) => result,
                Err(error) => return error.to_string(),
            };
        let more = !batch.is_empty();
        for message in batch {
            if matches!(
                &message,
                WorkerMsg::AttemptEvent { event }
                    if matches!(event.event, bella_core::protocol::AttemptEvent::Released { .. })
            ) {
                // Ensure the controller observes our post-release effective
                // budget before `Released` frees the reservation and triggers
                // dispatch.
                let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                if hb_sync.send(ack_tx).is_ok() {
                    let _ = ack_rx.await;
                }
            }
            // Anything urgent that arrived meanwhile goes first.
            while let Ok(urgent) = control.try_recv() {
                if tx.send(urgent).await.is_err() {
                    return CLOSED.to_string();
                }
            }
            if tx.send(message).await.is_err() {
                return CLOSED.to_string();
            }
        }
        if more {
            continue;
        }
        if let Some(delay) = next_flush_in {
            tokio::select! {
                message = control.recv() => match message {
                    Some(message) => {
                        if tx.send(message).await.is_err() {
                            return CLOSED.to_string();
                        }
                    }
                    None => return "the connection's reader ended".to_string(),
                },
                () = core.wake.notified() => {}
                () = tokio::time::sleep(delay) => {}
            }
        } else {
            tokio::select! {
                message = control.recv() => match message {
                    Some(message) => {
                        if tx.send(message).await.is_err() {
                            return CLOSED.to_string();
                        }
                    }
                    None => return "the connection's reader ended".to_string(),
                },
                () = core.wake.notified() => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_up_to_the_maximum_with_bounded_jitter() {
        let mut jitter = Jitter::new();
        let min = Duration::from_millis(100);
        let max = Duration::from_millis(1000);
        for (failures, base) in [
            (0u32, 100u64),
            (1, 200),
            (2, 400),
            (3, 800),
            (4, 1000),
            (40, 1000),
        ] {
            for _ in 0..50 {
                let delay = backoff(min, max, failures, &mut jitter).as_millis() as u64;
                assert!(
                    delay >= base && delay <= base + base / 2,
                    "{failures}: {delay}"
                );
            }
        }
    }
}
