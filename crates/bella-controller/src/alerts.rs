//! Alerts: the controller's warnings, pushed to a webhook so that someone
//! hears about a stuck job without having to ask.
//!
//! Every `interval` the controller works out which conditions hold: each
//! queued job no machine can ever run, each job waiting only for machines
//! that are out of contact, each machine silent past its threshold, and one
//! condition for all jobs that have waited too long. A condition that
//! starts holding is delivered as `alert.raised`, one that stops as
//! `alert.cleared`, each once. Deliveries go out in order; one that fails
//! is retried on the next check, and the queue behind it waits. One the
//! receiver refuses with a client error is dropped.
//!
//! Which conditions were raised is kept in memory only. After a restart
//! the conditions that still hold are raised again, with the same
//! `condition` id, so a receiver can tell a repeat from a new problem.

use crate::state::App;
use crate::warnings::{self, WarningThresholds};
use bella_core::UnixMillis;
use bella_core::api::{JobView, MachineView, Warning, WarningCode, WarningScope};
use bella_core::ids::{CommandId, FleetId, JobId};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// Deliveries kept while the webhook is unreachable; the oldest are
/// dropped beyond this.
const MAX_OUTBOX: usize = 1_000;
/// How long one delivery may take.
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Where alerts go and how they are signed.
#[derive(Clone)]
pub struct AlertConfig {
    /// `https://…` URL that receives each alert as a JSON `POST`. Plain
    /// `http://` is accepted for a receiver on the local network.
    pub url: String,
    /// Key for the `X-Bella-Signature` HMAC-SHA256 of each delivery.
    pub secret: Option<Vec<u8>>,
    /// How often conditions are checked and failed deliveries retried.
    pub interval: Duration,
}

impl std::fmt::Debug for AlertConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlertConfig")
            .field("url", &self.url)
            .field("signed", &self.secret.is_some())
            .field("interval", &self.interval)
            .finish()
    }
}

/// The job a condition is about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct JobRef {
    pub id: JobId,
    pub project: String,
    pub recipe: String,
    pub created_at: UnixMillis,
    /// The job's page on the dashboard.
    pub dashboard: String,
}

/// Something that holds now, under an id that stays the same while it does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Condition {
    /// `never_runnable/<job id>`, `no_machine_online/<job id>`,
    /// `machine_offline/<machine id>` or `queued_too_long`.
    pub id: String,
    pub warning: Warning,
    pub job: Option<JobRef>,
}

/// Everything that holds now, ordered by id.
pub(crate) fn conditions(
    queued: &[JobView],
    machines: &[MachineView],
    now: UnixMillis,
    thresholds: &WarningThresholds,
    dashboard: &str,
) -> Vec<Condition> {
    let mut found = Vec::new();
    let mut waiting_long: Vec<&JobView> = Vec::new();
    for job in queued {
        for mut warning in warnings::for_job(job, None, now, thresholds) {
            if warning.code == WarningCode::QueuedTooLong {
                waiting_long.push(job);
                continue;
            }
            warning.jobs = vec![job.id.clone()];
            found.push(Condition {
                id: format!("{}/{}", code_name(warning.code), job.id),
                warning,
                job: Some(JobRef {
                    id: job.id.clone(),
                    project: job.project_name.clone(),
                    recipe: job.recipe.clone(),
                    created_at: job.created_at,
                    dashboard: format!("{dashboard}/#/jobs/{}", job.id),
                }),
            });
        }
    }
    if !waiting_long.is_empty() {
        let shown: Vec<String> = waiting_long
            .iter()
            .take(5)
            .map(|job| {
                format!(
                    "{} ({}, {})",
                    job.id,
                    job.project_name,
                    warnings::duration(now.since(job.created_at))
                )
            })
            .collect();
        let more = waiting_long.len().saturating_sub(shown.len());
        found.push(Condition {
            id: code_name(WarningCode::QueuedTooLong).to_string(),
            warning: Warning {
                scope: WarningScope::Fleet,
                code: WarningCode::QueuedTooLong,
                message: format!(
                    "{} queued job(s) have waited over {}: {}{}",
                    waiting_long.len(),
                    warnings::duration(thresholds.queued),
                    shown.join(", "),
                    if more > 0 {
                        format!(" and {more} more")
                    } else {
                        String::new()
                    }
                ),
                fix: Some(
                    "free or add capacity for them; `bella queue` shows what each one waits for"
                        .into(),
                ),
                jobs: waiting_long.iter().map(|job| job.id.clone()).collect(),
                machines: Vec::new(),
                since: waiting_long.iter().map(|job| job.created_at).min(),
            },
            job: None,
        });
    }
    for machine in machines {
        let Some(gone) = warnings::offline_for(machine, now, thresholds.offline) else {
            continue;
        };
        found.push(Condition {
            id: format!("{}/{}", code_name(WarningCode::MachineOffline), machine.id),
            warning: Warning {
                scope: WarningScope::Fleet,
                code: WarningCode::MachineOffline,
                message: format!(
                    "{} has been out of contact for {}",
                    machine.name,
                    warnings::duration(gone)
                ),
                fix: Some(format!(
                    "start the worker service on {0}, or retire it if it is gone for good \
                     (`bella machine retire {0}`)",
                    machine.name
                )),
                jobs: Vec::new(),
                machines: vec![machine.name.clone()],
                since: machine.last_seen_at,
            },
            job: None,
        });
    }
    found.sort_by(|a, b| a.id.cmp(&b.id));
    found
}

fn code_name(code: WarningCode) -> &'static str {
    match code {
        WarningCode::NeverRunnable => "never_runnable",
        WarningCode::NoMachineOnline => "no_machine_online",
        WarningCode::QueuedTooLong => "queued_too_long",
        WarningCode::MachineOffline => "machine_offline",
        WarningCode::ProjectQueueBacklog => "project_queue_backlog",
        WarningCode::WorkerVersionDrift => "worker_version_drift",
        WarningCode::UnhealthyCapabilities => "unhealthy_capabilities",
        // A note to one submitter, never sent as an alert.
        WarningCode::RepeatedFailure => "repeated_failure",
        WarningCode::Other => "other",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    Raised,
    Cleared,
}

impl Event {
    fn name(self) -> &'static str {
        match self {
            Event::Raised => "alert.raised",
            Event::Cleared => "alert.cleared",
        }
    }
}

/// The conditions already raised.
#[derive(Debug, Default)]
pub(crate) struct Tracker {
    raised: BTreeMap<String, Condition>,
}

impl Tracker {
    /// Compare with what holds now. A new condition is raised, a gone one
    /// cleared with the text it was raised with. One that still holds is
    /// not raised again when only its wording changes, such as its age.
    pub(crate) fn update(&mut self, current: Vec<Condition>) -> Vec<(Event, Condition)> {
        let current: BTreeMap<String, Condition> = current
            .into_iter()
            .map(|condition| (condition.id.clone(), condition))
            .collect();
        let mut changes = Vec::new();
        let gone: Vec<String> = self
            .raised
            .keys()
            .filter(|id| !current.contains_key(*id))
            .cloned()
            .collect();
        for id in gone {
            if let Some(condition) = self.raised.remove(&id) {
                changes.push((Event::Cleared, condition));
            }
        }
        for (id, condition) in current {
            if let Entry::Vacant(slot) = self.raised.entry(id) {
                slot.insert(condition.clone());
                changes.push((Event::Raised, condition));
            }
        }
        changes
    }
}

/// The JSON body of one delivery.
#[derive(Debug, Serialize)]
pub(crate) struct Payload {
    pub event: &'static str,
    /// Unique per delivery; a retry of the same delivery keeps it.
    pub delivery_id: String,
    /// Stable while the condition holds; the same in `raised` and `cleared`.
    pub condition: String,
    pub fleet_id: FleetId,
    /// The controller's public URL.
    pub controller: String,
    /// When the change was noticed.
    pub at: UnixMillis,
    pub warning: Warning,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<JobRef>,
}

/// HMAC-SHA256 (RFC 2104).
pub(crate) fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let hashed: [u8; 32] = Sha256::digest(key).into();
        block[..32].copy_from_slice(&hashed);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|byte| byte ^ 0x36));
    inner.update(message);
    let inner: [u8; 32] = inner.finalize().into();
    let mut outer = Sha256::new();
    outer.update(block.map(|byte| byte ^ 0x5c));
    outer.update(inner);
    outer.finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `sha256=<hex>` over `<timestamp>.<body>`, the value of
/// `X-Bella-Signature`.
pub(crate) fn signature(secret: &[u8], timestamp: u64, body: &[u8]) -> String {
    let mut signed = format!("{timestamp}.").into_bytes();
    signed.extend_from_slice(body);
    format!("sha256={}", hex(&hmac_sha256(secret, &signed)))
}

/// Check the webhook URL and build the HTTPS client, with the operating
/// system's trust store for the receiver's certificate.
pub(crate) fn client(config: &AlertConfig) -> Result<reqwest::Client, String> {
    use rustls_platform_verifier::BuilderVerifierExt;
    let url = reqwest::Url::parse(&config.url)
        .map_err(|error| format!("alert webhook `{}`: {error}", config.url))?;
    if !matches!(url.scheme(), "https" | "http") || url.host().is_none() {
        return Err(format!(
            "alert webhook `{}` must be an https:// or http:// URL with a host",
            config.url
        ));
    }
    if config.interval.is_zero() {
        return Err("the alert interval must be longer than zero".into());
    }
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let tls = tokio_rustls::rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .and_then(|builder| builder.with_platform_verifier())
        .map_err(|error| format!("alert webhook TLS: {error}"))?
        .with_no_client_auth();
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .timeout(DELIVERY_TIMEOUT)
        .user_agent(concat!("bella/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| format!("alert webhook client: {error}"))
}

/// What became of one delivery attempt.
#[derive(Debug)]
enum Sent {
    Delivered,
    /// The receiver turned this delivery down for good: sending it again
    /// would not change the answer.
    Refused(String),
    /// Worth another try at the next check.
    Failed(String),
}

/// A 4xx answer refuses the delivery itself, except 408 and 429, which ask
/// for a later try.
pub(crate) fn refused_for_good(status: u16) -> bool {
    (400..500).contains(&status) && status != 408 && status != 429
}

/// Send one delivery. The timestamp and signature are those of this
/// attempt, so a retry after an outage is as fresh as a first try.
async fn deliver(
    client: &reqwest::Client,
    config: &AlertConfig,
    payload: &Payload,
    sent_at: UnixMillis,
) -> Sent {
    let body = match serde_json::to_vec(payload) {
        Ok(body) => body,
        Err(error) => return Sent::Refused(format!("could not encode the alert: {error}")),
    };
    let timestamp = sent_at.0 / 1000;
    let mut request = client
        .post(&config.url)
        .header("content-type", "application/json")
        .header("x-bella-event", payload.event)
        .header("x-bella-delivery", &payload.delivery_id)
        .header("x-bella-timestamp", timestamp.to_string());
    if let Some(secret) = &config.secret {
        request = request.header("x-bella-signature", signature(secret, timestamp, &body));
    }
    match request.body(body).send().await {
        Err(error) => Sent::Failed(error.to_string()),
        Ok(response) if response.status().is_success() => Sent::Delivered,
        Ok(response) if refused_for_good(response.status().as_u16()) => {
            Sent::Refused(format!("the receiver answered {}", response.status()))
        }
        Ok(response) => Sent::Failed(format!("the receiver answered {}", response.status())),
    }
}

/// Check, compare and deliver until the controller shuts down.
pub(crate) async fn run(app: App, config: AlertConfig, client: reqwest::Client) {
    info!(url = %config.url, signed = config.secret.is_some(), "alert webhook configured");
    let dashboard = app.public_url.to_string();
    let mut tracker = Tracker::default();
    let mut outbox: VecDeque<Payload> = VecDeque::new();
    let mut ticker = tokio::time::interval(config.interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = app.shutdown.cancelled() => return,
            _ = ticker.tick() => {}
        }
        // Queue reasons are rewritten by the first pass after a start.
        if app.is_reconciling() {
            continue;
        }
        let now = app.now();
        let thresholds = app.tuning.warnings;
        let read = app
            .db(|ledger| {
                let queued: Vec<JobView> = ledger
                    .queue_view()?
                    .entries
                    .into_iter()
                    .map(|entry| entry.job)
                    .collect();
                Ok((queued, ledger.machine_views()?))
            })
            .await;
        match read {
            Ok((queued, machines)) => {
                let holding = conditions(&queued, &machines, now, &thresholds, &dashboard);
                for (event, condition) in tracker.update(holding) {
                    outbox.push_back(Payload {
                        event: event.name(),
                        delivery_id: CommandId::generate().to_string(),
                        condition: condition.id,
                        fleet_id: app.fleet_id.clone(),
                        controller: dashboard.clone(),
                        at: now,
                        warning: condition.warning,
                        job: condition.job,
                    });
                }
            }
            Err(error) => warn!(%error, "alerts: could not read the queue and machines"),
        }
        while outbox.len() > MAX_OUTBOX {
            if let Some(dropped) = outbox.pop_front() {
                warn!(condition = %dropped.condition, event = dropped.event, "alerts: outbox full, dropped the oldest delivery");
            }
        }
        while let Some(next) = outbox.front() {
            let sent = tokio::select! {
                () = app.shutdown.cancelled() => return,
                sent = deliver(&client, &config, next, app.now()) => sent,
            };
            match sent {
                Sent::Delivered => {
                    info!(condition = %next.condition, event = next.event, "alert delivered");
                    outbox.pop_front();
                }
                // One alert the receiver will never take must not hold up
                // the ones behind it.
                Sent::Refused(error) => {
                    warn!(%error, condition = %next.condition, event = next.event, "alerts: the receiver refused the delivery; dropped it");
                    outbox.pop_front();
                }
                Sent::Failed(error) => {
                    warn!(%error, condition = %next.condition, waiting = outbox.len(), "alerts: delivery failed; retrying at the next check");
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn condition(id: &str, message: &str) -> Condition {
        Condition {
            id: id.into(),
            warning: Warning {
                scope: WarningScope::Job,
                code: WarningCode::NeverRunnable,
                message: message.into(),
                fix: None,
                jobs: Vec::new(),
                machines: Vec::new(),
                since: None,
            },
            job: None,
        }
    }

    #[test]
    fn conditions_are_raised_and_cleared_once_each() {
        let mut tracker = Tracker::default();
        let first = tracker.update(vec![condition("a", "one"), condition("b", "two")]);
        assert_eq!(
            first
                .iter()
                .map(|(event, c)| (*event, c.id.as_str()))
                .collect::<Vec<_>>(),
            vec![(Event::Raised, "a"), (Event::Raised, "b")]
        );
        // Still holding, with new wording: nothing to send.
        assert!(
            tracker
                .update(vec![condition("a", "one, later"), condition("b", "two")])
                .is_empty()
        );
        let next = tracker.update(vec![condition("b", "two"), condition("c", "three")]);
        assert_eq!(next.len(), 2);
        assert_eq!(next[0].0, Event::Cleared);
        assert_eq!(next[0].1.id, "a");
        assert_eq!(
            next[0].1.warning.message, "one",
            "cleared with the raised text"
        );
        assert_eq!(next[1].0, Event::Raised);
        assert_eq!(next[1].1.id, "c");
    }

    #[test]
    fn only_a_final_client_error_drops_a_delivery() {
        for status in [400, 401, 403, 404, 410, 422] {
            assert!(refused_for_good(status), "{status}");
        }
        for status in [200, 302, 408, 429, 500, 502, 503] {
            assert!(!refused_for_good(status), "{status}");
        }
    }

    #[test]
    fn hmac_matches_rfc_4231() {
        // Test case 2.
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Test case 6: a key longer than the block size.
        assert_eq!(
            hex(&hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
        assert_eq!(
            signature(b"Jefe", 1_800_000_000, b"{}"),
            format!("sha256={}", hex(&hmac_sha256(b"Jefe", b"1800000000.{}")))
        );
    }

    #[test]
    fn only_web_urls_are_accepted() {
        let config = |url: &str| AlertConfig {
            url: url.into(),
            secret: None,
            interval: Duration::from_secs(60),
        };
        assert!(client(&config("ftp://example.com/hook")).is_err());
        assert!(client(&config("not a url")).is_err());
        assert!(client(&config("https://example.com/hook")).is_ok());
        assert!(client(&config("http://192.168.1.10:8080/hook")).is_ok());
        let debug = format!(
            "{:?}",
            AlertConfig {
                secret: Some(b"hunter2".to_vec()),
                ..config("https://example.com/hook")
            }
        );
        assert!(!debug.contains("hunter2"), "{debug}");
    }
}
