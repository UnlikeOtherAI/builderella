//! Brings what the ledger wants a conversation to know to the machine the
//! conversation runs on, whose worker hands it over.
//!
//! One message per thread is on its way at a time. A thread that is busy is
//! asked again later; by then the ledger has cleared what no longer holds.

use crate::error::Failure;
use crate::state::{App, lock};
use bella_core::api::NoticeState;
use bella_core::ids::MachineId;
use bella_core::platform::CapabilityState;
use bella_core::protocol::{ControllerMsg, T3_CAPABILITY, ThreadDelivery};
use bella_ledger::ThreadMail;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// A worker that has not said what became of a message by now will not. The
/// message is sent again; the worker looks for it in the thread first.
const ANSWER: Duration = Duration::from_secs(3 * 60);
/// Longest pause before a busy thread is asked again.
const LONGEST_PAUSE: Duration = Duration::from_secs(2 * 60);

/// What is going on with one thread's message.
pub(crate) enum Delivery {
    /// A worker has it.
    Sent {
        id: u64,
        machine: MachineId,
        notices: Vec<u64>,
        until: Instant,
        pause: Duration,
    },
    /// Not before `until`.
    Held { until: Instant, pause: Duration },
}

/// Deliveries by the thread they are for, paired with a monotonic settlement
/// generation so an in-flight `watch_threads()` read never re-sends a notice
/// that settled concurrently.
#[derive(Default)]
pub(crate) struct Deliveries {
    by_thread: HashMap<(String, Option<String>), Delivery>,
    settled_gen: u64,
}

pub(crate) async fn run(app: App) {
    let period = app.tuning.thread_watch_interval;
    let mut tick = tokio::time::interval(period.max(Duration::from_millis(1)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = app.shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        // What is running is not known before the workers have reported.
        if app.is_reconciling() {
            continue;
        }
        if let Err(failure) = pass(&app).await {
            warn!(?failure, "threads not looked after");
        }
    }
}

async fn pass(app: &App) -> Result<(), Failure> {
    let gen_before = lock(&app.deliveries).settled_gen;
    let patience = app.tuning.warnings.queued;
    let mail = app.db(move |ledger| ledger.watch_threads(patience)).await?;
    let now = Instant::now();
    lock(&app.deliveries)
        .by_thread
        .retain(|thread, delivery| match delivery {
            Delivery::Sent { until, .. } => *until > now,
            Delivery::Held { .. } => mail
                .iter()
                .any(|m| (&m.thread_ref, &m.origin_machine) == (&thread.0, &thread.1)),
        });
    if mail.is_empty() || !app.tuning.thread_messages {
        return Ok(());
    }
    let hosts = Arc::new(hosts(app).await?);
    for message in mail {
        deliver(app, &hosts, message, gen_before).await?;
    }
    Ok(())
}

/// Connected machines with T3 Code, by host name.
async fn hosts(app: &App) -> Result<Vec<(String, MachineId)>, Failure> {
    let machines = app.db(|ledger| ledger.machine_views()).await?;
    Ok(machines
        .into_iter()
        .filter(|m| {
            m.connected
                && m.inventory
                    .capabilities
                    .iter()
                    .any(|c| c.name == T3_CAPABILITY && c.state == CapabilityState::Installed)
        })
        .map(|m| (m.inventory.os.hostname, m.id))
        .collect())
}

async fn deliver(
    app: &App,
    hosts: &[(String, MachineId)],
    mail: ThreadMail,
    gen_before: u64,
) -> Result<(), Failure> {
    let thread = (mail.thread_ref.clone(), mail.origin_machine.clone());
    let now = Instant::now();
    let pause = {
        let deliveries = lock(&app.deliveries);
        if deliveries.settled_gen != gen_before {
            return Ok(());
        }
        match deliveries.by_thread.get(&thread) {
            Some(Delivery::Sent { .. }) => return Ok(()),
            Some(Delivery::Held { until, .. }) if *until > now => return Ok(()),
            Some(Delivery::Held { pause, .. }) => *pause,
            None => Duration::ZERO,
        }
    };
    let host = mail.origin_machine.as_deref().unwrap_or_default();
    let conn = hosts
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case(host))
        .find_map(|(_, machine)| app.hub.ready(machine));
    let Some(conn) = conn else {
        let reason = "no connected worker with T3 Code on the thread's machine".to_string();
        return settle(
            app,
            thread,
            mail.notices,
            pause,
            ThreadDelivery::Later { reason },
        )
        .await;
    };
    // Noted first: the answer can arrive before this task runs again.
    {
        let mut deliveries = lock(&app.deliveries);
        if deliveries.settled_gen != gen_before
            || matches!(
                deliveries.by_thread.get(&thread),
                Some(Delivery::Sent { .. })
            )
        {
            return Ok(());
        }
        deliveries.by_thread.insert(
            thread.clone(),
            Delivery::Sent {
                id: mail.id,
                machine: conn.machine.clone(),
                notices: mail.notices.clone(),
                until: now + ANSWER,
                pause,
            },
        );
    }
    let sent = conn.send_control(ControllerMsg::ThreadMessage {
        id: mail.id,
        thread_ref: mail.thread_ref,
        text: mail.text,
        marker: mail.marker,
    });
    if let Err(error) = sent {
        let reason = error.to_string();
        return settle(
            app,
            thread,
            mail.notices,
            pause,
            ThreadDelivery::Later { reason },
        )
        .await;
    }
    debug!(message = mail.id, machine_id = %conn.machine, "message handed to a worker");
    Ok(())
}

/// A worker reports what became of a message it was given. An answer to
/// anything else is ignored.
pub(crate) async fn answered(app: &App, machine: &MachineId, id: u64, result: ThreadDelivery) {
    let found = {
        let deliveries = lock(&app.deliveries);
        deliveries
            .by_thread
            .iter()
            .find_map(|(thread, delivery)| match delivery {
                Delivery::Sent {
                    id: given,
                    machine: to,
                    notices,
                    pause,
                    ..
                } if *given == id && to == machine => {
                    Some((thread.clone(), notices.clone(), *pause))
                }
                _ => None,
            })
    };
    let Some((thread, notices, pause)) = found else {
        debug!(message = id, "an answer to a message that is not under way");
        return;
    };
    if let Err(failure) = settle(app, thread, notices, pause, result).await {
        warn!(
            ?failure,
            message = id,
            "the result of a message was not recorded"
        );
    }
}

async fn settle(
    app: &App,
    thread: (String, Option<String>),
    notices: Vec<u64>,
    pause: Duration,
    result: ThreadDelivery,
) -> Result<(), Failure> {
    let (state, detail) = match result {
        ThreadDelivery::Sent => (NoticeState::Sent, None),
        ThreadDelivery::Later { reason } => (NoticeState::Waiting, Some(reason)),
        ThreadDelivery::Gone { reason } => (NoticeState::Dropped, Some(reason)),
    };
    match state {
        NoticeState::Waiting => {
            debug!(thread = %thread.0, reason = detail.as_deref(), "message waits")
        }
        _ => info!(
            thread = %thread.0,
            notices = notices.len(),
            ?state,
            reason = detail.as_deref(),
            "message settled"
        ),
    }
    // Recorded before the thread is free again, so the next look does not
    // find the same notices waiting.
    let recorded = app
        .db(move |ledger| ledger.mail_result(&notices, state, detail.as_deref()))
        .await;
    let mut deliveries = lock(&app.deliveries);
    deliveries.settled_gen = deliveries.settled_gen.wrapping_add(1);
    if state == NoticeState::Waiting || recorded.is_err() {
        let pause = (pause * 2)
            .min(LONGEST_PAUSE)
            .max(app.tuning.thread_watch_interval);
        deliveries.by_thread.insert(
            thread,
            Delivery::Held {
                until: Instant::now() + pause,
                pause,
            },
        );
    } else {
        deliveries.by_thread.remove(&thread);
    }
    Ok(recorded?)
}
