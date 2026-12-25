//! Messages to the conversations that submitted jobs, over real sockets.

use crate::common::{Api, FakeWorker, Harness, NowMillis, eventually, request, spec};
use bella_controller::ControllerConfig;
use bella_core::ErrorCode;
use bella_core::api::{JobView, MessageRule, Notice, NoticeState, SESSION_HEADER, SessionInfo};
use bella_core::ids::{JobId, SessionId};
use bella_core::job::Outcome;
use bella_core::platform::{Capability, CapabilityState};
use bella_core::protocol::{ControllerMsg, T3_CAPABILITY, ThreadDelivery, WorkerMsg};
use std::time::Duration;

/// Long enough for several looks at the threads.
const A_WHILE: Duration = Duration::from_millis(400);

fn often(config: &mut ControllerConfig) {
    config.tuning.thread_watch_interval = Duration::from_millis(20);
}

fn session() -> SessionInfo {
    SessionInfo {
        id: SessionId::derive(b"desk/t3:thread-one"),
        label: None,
        agent: None,
        // Host names are not case-sensitive.
        origin_machine: Some("DESK".into()),
        thread_ref: Some("t3:thread-one".into()),
    }
}

async fn has_t3(worker: &mut FakeWorker) {
    let mut inventory = worker.inventory.clone();
    inventory.capabilities.push(Capability {
        name: T3_CAPABILITY.into(),
        version: None,
        state: CapabilityState::Installed,
        attributes: Default::default(),
    });
    worker
        .send(WorkerMsg::InventoryChanged {
            inventory: Box::new(inventory),
        })
        .await;
}

/// Submit from the thread, fail on `worker`, and let the time go by in which
/// somebody could have read the result.
async fn fail(harness: &Harness, developer: &Api, worker: &mut FakeWorker) -> JobId {
    let snapshot = harness.snapshot(developer, "app", &[("a", b"1")]).await;
    let mut submission = request("app", snapshot, spec());
    submission.session = Some(session());
    let job: JobView = developer.post("/jobs", &submission).await;
    let offer = worker.start_next().await;
    worker
        .finish(
            &offer.attempt,
            Outcome::Failed {
                step: Some("compile".into()),
                exit_code: Some(1),
            },
        )
        .await;
    harness
        .job_until(&job.id, "the end of the job", |job| job.phase.is_terminal())
        .await;
    job.id
}

/// In steps, because a worker that is silent for 30 s loses its connection.
async fn let_40_s_pass(harness: &Harness, worker: &mut FakeWorker) {
    for _ in 0..4 {
        harness.advance(Duration::from_secs(10));
        let now = harness.clock.now_millis();
        worker.heartbeat().await;
        harness
            .machine_until(&worker.machine_id, "the heartbeat", |machine| {
                machine
                    .telemetry
                    .as_ref()
                    .is_some_and(|sample| sample.sampled_at == now)
            })
            .await;
    }
}

async fn notice(harness: &Harness, what: &str, wanted: impl Fn(&Notice) -> bool) -> Notice {
    let admin = harness.admin_api();
    eventually(what, || async {
        let notices: Vec<Notice> = admin.get("/messages").await;
        notices.into_iter().find(|notice| wanted(notice))
    })
    .await
}

async fn message(worker: &mut FakeWorker) -> (u64, String, String) {
    worker
        .expect("a message to a thread", |message| match message {
            ControllerMsg::ThreadMessage {
                id,
                thread_ref,
                text,
                marker,
            } => {
                assert!(text.ends_with(marker.as_str()), "{text}");
                Some((*id, thread_ref.clone(), text.clone()))
            }
            _ => None,
        })
        .await
}

async fn answer(worker: &mut FakeWorker, id: u64, result: ThreadDelivery) {
    worker
        .send(WorkerMsg::ThreadMessageResult { id, result })
        .await;
}

/// Nothing goes to a thread for a while.
async fn silence(worker: &mut FakeWorker) {
    let until = tokio::time::Instant::now() + A_WHILE;
    while let Some(message) = worker
        .poll(until.saturating_duration_since(tokio::time::Instant::now()))
        .await
    {
        assert!(
            !matches!(message, ControllerMsg::ThreadMessage { .. }),
            "{message:?}"
        );
    }
}

#[tokio::test]
async fn a_failure_reaches_its_thread_once_it_is_free() {
    let harness = Harness::start_with(often).await;
    let developer = harness.developer().await;
    let mut desk = harness.worker("desk").await;
    let job = fail(&harness, &developer, &mut desk).await;
    let_40_s_pass(&harness, &mut desk).await;

    // Nobody can reach the thread yet.
    let waiting = notice(&harness, "a reason", |n| n.detail.is_some()).await;
    assert_eq!(waiting.state, NoticeState::Waiting);
    assert_eq!(waiting.rule, MessageRule::JobFailed);
    assert_eq!(waiting.job_id, job);
    let detail = waiting.detail.unwrap();
    assert!(detail.contains("no connected worker"), "{detail}");

    has_t3(&mut desk).await;
    let (id, thread, text) = message(&mut desk).await;
    assert_eq!(thread, "t3:thread-one");
    assert!(
        text.contains(job.as_str()) && text.contains("failed in step `compile`"),
        "{text}"
    );
    let busy = ThreadDelivery::Later {
        reason: "the thread is working".into(),
    };
    answer(&mut desk, id, busy).await;
    let (again, _, _) = message(&mut desk).await;
    assert_eq!(again, id);
    // An answer to something else changes nothing.
    answer(&mut desk, id + 1, ThreadDelivery::Sent).await;
    notice(&harness, "the thread's state", |n| {
        n.state == NoticeState::Waiting && n.detail.as_deref() == Some("the thread is working")
    })
    .await;

    answer(&mut desk, id, ThreadDelivery::Sent).await;
    notice(&harness, "the message to be sent", |n| {
        n.state == NoticeState::Sent && n.sent_at.is_some() && n.detail.is_none()
    })
    .await;
    silence(&mut desk).await;

    let refusal = developer
        .try_get::<Vec<Notice>>("/messages")
        .await
        .unwrap_err();
    assert_eq!(refusal.error.code, ErrorCode::Forbidden);
}

#[tokio::test]
async fn a_thread_that_read_the_result_gets_no_message() {
    let harness = Harness::start_with(often).await;
    let developer = harness.developer().await;
    let mut desk = harness.worker("desk").await;
    has_t3(&mut desk).await;
    let job = fail(&harness, &developer, &mut desk).await;
    let path = format!("/jobs/{job}/wait");
    let read = developer
        .builder(reqwest::Method::GET, &path)
        .header(SESSION_HEADER, session().id.as_str());
    let _: serde_json::Value = developer.send(read).await.unwrap();
    let_40_s_pass(&harness, &mut desk).await;
    silence(&mut desk).await;

    // Without the header it is somebody else, such as the dashboard.
    let next = fail(&harness, &developer, &mut desk).await;
    let _: serde_json::Value = developer.get(&format!("/jobs/{next}")).await;
    let_40_s_pass(&harness, &mut desk).await;
    let (id, _, text) = message(&mut desk).await;
    assert!(text.contains(next.as_str()) && !text.contains(job.as_str()));
    let closed = ThreadDelivery::Gone {
        reason: "the thread is closed".into(),
    };
    answer(&mut desk, id, closed).await;
    notice(&harness, "the message to be given up", |n| {
        n.state == NoticeState::Dropped && n.detail.as_deref() == Some("the thread is closed")
    })
    .await;
    silence(&mut desk).await;
}

#[tokio::test]
async fn messages_can_be_turned_off() {
    let harness = Harness::start_with(|config| {
        often(config);
        config.tuning.thread_messages = false;
    })
    .await;
    let developer = harness.developer().await;
    let mut desk = harness.worker("desk").await;
    has_t3(&mut desk).await;
    fail(&harness, &developer, &mut desk).await;
    let_40_s_pass(&harness, &mut desk).await;
    notice(&harness, "the listed message", |n| {
        n.state == NoticeState::Waiting
    })
    .await;
    silence(&mut desk).await;
}
