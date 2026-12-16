//! Alerts reach a webhook: signed, retried after a failure, raised once and
//! cleared once.

use crate::common::*;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use bella_controller::AlertConfig;
use bella_core::api::JobView;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;

const SECRET: &[u8] = b"alert signing key";

struct Delivery {
    headers: HeaderMap,
    body: Bytes,
    answered: StatusCode,
}

struct Receiver {
    deliveries: mpsc::UnboundedSender<Delivery>,
    /// Answer the next delivery with 503.
    refuse_next: AtomicBool,
}

async fn receive(
    State(receiver): State<Arc<Receiver>>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let answered = if receiver.refuse_next.swap(false, Ordering::SeqCst) {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::NO_CONTENT
    };
    let _ = receiver.deliveries.send(Delivery {
        headers,
        body,
        answered,
    });
    answered
}

/// A webhook on loopback, and the deliveries it receives.
async fn webhook(refuse_first: bool) -> (String, mpsc::UnboundedReceiver<Delivery>) {
    let (sender, deliveries) = mpsc::unbounded_channel();
    let receiver = Arc::new(Receiver {
        deliveries: sender,
        refuse_next: AtomicBool::new(refuse_first),
    });
    let router = Router::new()
        .route("/hooks/bella", post(receive))
        .with_state(receiver);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hooks/bella", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (url, deliveries)
}

async fn next(deliveries: &mut mpsc::UnboundedReceiver<Delivery>, what: &str) -> Delivery {
    tokio::time::timeout(PATIENCE, deliveries.recv())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
        .expect("the webhook is still running")
}

fn header<'a>(delivery: &'a Delivery, name: &str) -> &'a str {
    delivery
        .headers
        .get(name)
        .unwrap_or_else(|| panic!("no {name} header"))
        .to_str()
        .unwrap()
}

/// HMAC-SHA256 as the receiver computes it (RFC 2104).
fn hmac(key: &[u8], message: &[u8]) -> String {
    let mut block = [0u8; 64];
    block[..key.len()].copy_from_slice(key);
    let mut inner = Sha256::new();
    inner.update(block.map(|byte| byte ^ 0x36));
    inner.update(message);
    let inner: [u8; 32] = inner.finalize().into();
    let mut outer = Sha256::new();
    outer.update(block.map(|byte| byte ^ 0x5c));
    outer.update(inner);
    let mac: [u8; 32] = outer.finalize().into();
    mac.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn assert_signed(delivery: &Delivery) {
    let timestamp = header(delivery, "x-bella-timestamp");
    let mut signed = format!("{timestamp}.").into_bytes();
    signed.extend_from_slice(&delivery.body);
    assert_eq!(
        header(delivery, "x-bella-signature"),
        format!("sha256={}", hmac(SECRET, &signed))
    );
    assert_eq!(header(delivery, "content-type"), "application/json");
}

#[tokio::test]
async fn a_job_no_machine_can_run_is_alerted_until_it_is_cancelled() {
    let (url, mut deliveries) = webhook(true).await;
    let harness = Harness::start_with(move |config| {
        config.alerts = Some(AlertConfig {
            url: url.clone(),
            secret: Some(SECRET.to_vec()),
            interval: Duration::from_millis(50),
        });
    })
    .await;
    let developer = harness.developer().await;
    let _worker = harness.worker("builder").await;
    // 500 GiB on a 64 GiB machine: it can never start.
    let job = harness
        .submit(&developer, "app", spec_with_memory(500))
        .await;
    let condition = format!("never_runnable/{}", job.id);

    // The first try is refused and the same delivery is sent again.
    let refused = next(&mut deliveries, "the first delivery").await;
    assert_eq!(refused.answered, StatusCode::SERVICE_UNAVAILABLE);
    let raised = next(&mut deliveries, "the retried delivery").await;
    assert_eq!(raised.answered, StatusCode::NO_CONTENT);
    assert_eq!(raised.body, refused.body);
    assert_eq!(
        header(&raised, "x-bella-delivery"),
        header(&refused, "x-bella-delivery")
    );
    assert_signed(&raised);
    assert_eq!(header(&raised, "x-bella-event"), "alert.raised");
    assert!(header(&raised, "user-agent").starts_with("bella/"));

    let body: Value = serde_json::from_slice(&raised.body).unwrap();
    assert_eq!(body["event"], "alert.raised");
    assert_eq!(body["condition"], condition);
    assert_eq!(body["warning"]["code"], "never_runnable");
    assert_eq!(body["warning"]["jobs"][0], job.id.to_string());
    assert!(
        body["warning"]["fix"]
            .as_str()
            .unwrap()
            .contains("lower the job's cpu or memory"),
        "{body}"
    );
    assert_eq!(body["job"]["id"], job.id.to_string());
    assert_eq!(body["job"]["project"], "app");
    assert!(
        body["job"]["dashboard"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/#/jobs/{}", job.id)),
        "{body}"
    );
    assert_eq!(
        header(&raised, "x-bella-timestamp"),
        (body["at"].as_u64().unwrap() / 1000).to_string()
    );

    // Nothing more while it holds; cancelling it clears it.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(deliveries.try_recv().is_err(), "the alert is raised once");
    let _: JobView = developer.action(&format!("/jobs/{}/cancel", job.id)).await;
    let cleared = next(&mut deliveries, "the cleared alert").await;
    assert_signed(&cleared);
    let body: Value = serde_json::from_slice(&cleared.body).unwrap();
    assert_eq!(body["event"], "alert.cleared");
    assert_eq!(body["condition"], condition);
    assert_ne!(
        header(&cleared, "x-bella-delivery"),
        header(&raised, "x-bella-delivery")
    );
}

#[tokio::test]
async fn a_webhook_that_is_not_a_web_url_stops_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let mut config =
        bella_controller::ControllerConfig::new(dir.path(), "127.0.0.1:0".parse().unwrap());
    config.tls = bella_controller::Tls::Disabled;
    config.alerts = Some(AlertConfig {
        url: "ftp://alerts.example/hook".into(),
        secret: None,
        interval: Duration::from_secs(60),
    });
    let refused = bella_controller::Controller::start(config).await.err();
    let message = refused.expect("the start is refused").to_string();
    assert!(message.starts_with("invalid alert webhook"), "{message}");
}
