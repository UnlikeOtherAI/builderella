//! The HTTP surface: authentication and roles, objects, snapshots, the
//! event stream, enrollment limits, TLS and the dashboard.

use crate::common::*;
use bella_controller::{Controller, ControllerConfig, ControllerError, EnrollLimits, Tls};
use bella_core::ErrorCode;
use bella_core::api::{
    CreatePairingCodeRequest, EnrollRequest, EnrollResponse, MissingObjectsRequest,
    MissingObjectsResponse, PairingCodeResponse, ProjectPolicy, RegisterSnapshotRequest, Role,
    SnapshotView, UpdateMachineRequest, WhoAmI,
};
use bella_core::ids::Digest;
use bella_core::machine::MachineProfile;
use bella_core::snapshot::{Entry, Manifest, RootManifest};
use bella_net::{Enrollment, Fingerprint};
use futures_util::StreamExt;
use std::io::Cursor;
use std::time::Duration;

/// A61: a developer cannot change machine or project policy, mint tokens
/// or create pairing codes; a viewer cannot submit; a machine token works
/// only for the worker socket, objects and snapshots.
#[tokio::test]
async fn a61_roles_are_enforced_on_every_route() {
    let harness = Harness::start().await;
    let developer = harness.developer().await;
    let viewer = harness.api(&harness.token(Role::Viewer).await);
    let enrolled = harness.enroll("builder", 8, 16).await;
    let machine = harness.api(&enrolled.token);
    let view = harness.machine(&enrolled.machine_id).await;

    let forbidden = |result: Result<serde_json::Value, Refusal>, what: &str| {
        let refusal = result.expect_err(what);
        assert_eq!(refusal.status, 403, "{what}");
        assert_eq!(refusal.error.code, ErrorCode::Forbidden, "{what}");
    };

    let mut policy = view.policy.clone();
    policy.foreground_cpu_percent = 0;
    let patch = UpdateMachineRequest {
        policy: Some(policy),
        ..UpdateMachineRequest::default()
    };
    let machine_path = format!("/machines/{}", enrolled.machine_id);
    forbidden(
        developer.try_patch(&machine_path, &patch).await,
        "developer patches a machine policy",
    );
    forbidden(
        developer
            .try_patch(
                &machine_path,
                &UpdateMachineRequest {
                    drain: Some(true),
                    ..UpdateMachineRequest::default()
                },
            )
            .await,
        "developer drains a machine",
    );
    forbidden(
        developer
            .try_put("/projects/app", &ProjectPolicy::default())
            .await,
        "developer changes a project policy",
    );
    forbidden(
        developer
            .try_post(
                "/tokens",
                &bella_core::api::CreateTokenRequest {
                    name: "escalation".into(),
                    role: Role::Admin,
                },
            )
            .await,
        "developer mints a token",
    );
    forbidden(
        developer
            .try_post(
                "/enroll/pairing-codes",
                &CreatePairingCodeRequest {
                    profile: MachineProfile::DedicatedBuilder,
                    ttl_secs: None,
                },
            )
            .await,
        "developer creates a pairing code",
    );

    // Nothing changed.
    let after = harness.machine(&enrolled.machine_id).await;
    assert_eq!(after.policy, view.policy);
    assert!(after.flags.is_empty());

    // A viewer reads but does not submit or upload.
    let snapshot = harness
        .snapshot(&developer, "app", &[("a", &b"a"[..])])
        .await;
    let _: Vec<serde_json::Value> = viewer.get("/jobs").await;
    forbidden(
        viewer
            .try_post("/jobs", &request("app", snapshot.clone(), spec()))
            .await,
        "viewer submits",
    );
    let refusal = viewer
        .put_bytes(
            &Digest::of_bytes(b"v"),
            "application/octet-stream",
            b"v".to_vec(),
        )
        .await
        .expect_err("viewer uploads");
    assert_eq!(refusal.status, 403);

    // A machine token is refused on user routes...
    for path in ["/fleet", "/jobs", "/whoami", "/queue", "/projects"] {
        forbidden(machine.try_get(path).await, &format!("machine GET {path}"));
    }
    forbidden(
        machine
            .try_post("/jobs", &request("app", snapshot.clone(), spec()))
            .await,
        "machine submits",
    );
    // ...and accepted for what a worker needs.
    let _: SnapshotView = machine.get(&format!("/snapshots/{snapshot}")).await;
    let response = machine
        .raw(
            reqwest::Method::GET,
            &format!("/objects/{}", Digest::of_bytes(b"a")),
        )
        .await;
    assert_eq!(response.status(), 200);
    machine
        .put_object(&Digest::of_bytes(b"artifact"), b"artifact")
        .await;

    // A principal cannot open the worker socket.
    let opened = open_socket(harness.addr(), None, &harness.admin).await;
    assert_eq!(opened.err(), Some(403));

    // Missing and malformed tokens are 401 in the API's error shape.
    let refusal = harness
        .anonymous()
        .try_get::<WhoAmI>("/whoami")
        .await
        .unwrap_err();
    assert_eq!(refusal.status, 401);
    assert_eq!(refusal.error.code, ErrorCode::Unauthorized);
    assert_eq!(refusal.headers["www-authenticate"], "Bearer");
    let refusal = harness
        .api("bella_dev_not-a-real-token")
        .try_get::<WhoAmI>("/whoami")
        .await
        .unwrap_err();
    assert_eq!(refusal.status, 401);
    assert_eq!(
        open_socket(harness.addr(), None, "nonsense").await.err(),
        Some(401)
    );

    // The administrator may do all of it.
    let changed: bella_core::api::MachineView = harness
        .admin_api()
        .try_patch(&machine_path, &patch)
        .await
        .expect("an administrator patches the policy");
    assert_eq!(changed.policy.foreground_cpu_percent, 0);
    assert!(changed.policy.revision > view.policy.revision);
}

#[tokio::test]
async fn whoami_version_and_health() {
    let harness = Harness::start().await;
    let me: WhoAmI = harness.admin_api().get("/whoami").await;
    assert_eq!(me.role, Role::Admin);
    let version: serde_json::Value = harness.admin_api().get("/version").await;
    assert_eq!(
        version["protocol_version"],
        bella_core::protocol::PROTOCOL_VERSION
    );
    for url in [
        format!("http://{}/healthz", harness.addr()),
        harness.anonymous().url("/healthz"),
    ] {
        let response = http_client(None).get(&url).send().await.unwrap();
        assert_eq!(response.status(), 200, "{url}");
    }
    let unknown = harness
        .admin_api()
        .try_get::<serde_json::Value>("/nope")
        .await;
    assert_eq!(unknown.unwrap_err().error.code, ErrorCode::NotFound);
}

/// Encode `content` the way the store keeps it.
fn stored_encoding(content: &[u8]) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    bella_store::format::encode(&mut &content[..], &mut out, u64::MAX).unwrap();
    out.into_inner()
}

#[tokio::test]
async fn objects_in_both_encodings_and_digest_mismatch_refused() {
    let harness = Harness::start().await;
    let api = harness.developer().await;

    // Raw bytes in.
    let raw = b"raw object content\n".repeat(1000);
    let raw_digest = Digest::of_bytes(&raw);
    assert_eq!(
        api.put_bytes(&raw_digest, "application/octet-stream", raw.clone())
            .await
            .unwrap(),
        204
    );
    // The store's encoding in.
    let stored = b"stored object content".repeat(500);
    let stored_digest = Digest::of_bytes(&stored);
    assert_eq!(
        api.put_bytes(
            &stored_digest,
            "application/vnd.builderella.object",
            stored_encoding(&stored)
        )
        .await
        .unwrap(),
        204
    );
    // An object already stored is accepted again.
    assert_eq!(
        api.put_bytes(&raw_digest, "application/octet-stream", raw.clone())
            .await
            .unwrap(),
        204
    );

    // HEAD: 200 with the length, or 404.
    let head = api
        .raw(reqwest::Method::HEAD, &format!("/objects/{raw_digest}"))
        .await;
    assert_eq!(head.status(), 200);
    assert_eq!(
        head.headers()["x-bella-object-length"],
        raw.len().to_string().as_str()
    );
    let absent = Digest::of_bytes(b"never uploaded");
    let head = api
        .raw(reqwest::Method::HEAD, &format!("/objects/{absent}"))
        .await;
    assert_eq!(head.status(), 404);

    // GET in the stored encoding, verified by decoding it.
    for (digest, content) in [(&raw_digest, &raw), (&stored_digest, &stored)] {
        let response = api
            .raw(reqwest::Method::GET, &format!("/objects/{digest}"))
            .await;
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.headers()["content-type"],
            "application/vnd.builderella.object"
        );
        let body = response.bytes().await.unwrap();
        let (mut reader, length) = bella_store::format::decode(&body[..], digest).unwrap();
        assert_eq!(length, content.len() as u64);
        let mut decoded = Vec::new();
        std::io::Read::read_to_end(&mut reader, &mut decoded).unwrap();
        assert_eq!(&decoded, content);

        let response = api
            .raw(reqwest::Method::GET, &format!("/objects/{digest}?raw=1"))
            .await;
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.headers()["content-type"],
            "application/octet-stream"
        );
        assert_eq!(&response.bytes().await.unwrap()[..], &content[..]);
    }
    let missing = api
        .raw(reqwest::Method::GET, &format!("/objects/{absent}"))
        .await;
    assert_eq!(missing.status(), 404);

    // Content that does not match its digest is refused with 409, in both
    // encodings, and nothing is published.
    let wrong = Digest::of_bytes(b"something else");
    let refusal = api
        .put_bytes(&wrong, "application/octet-stream", b"not that".to_vec())
        .await
        .unwrap_err();
    assert_eq!(refusal.status, 409);
    assert_eq!(refusal.error.code, ErrorCode::Conflict);
    let refusal = api
        .put_bytes(
            &wrong,
            "application/vnd.builderella.object",
            stored_encoding(b"not that either"),
        )
        .await
        .unwrap_err();
    assert_eq!(refusal.status, 409);
    let head = api
        .raw(reqwest::Method::HEAD, &format!("/objects/{wrong}"))
        .await;
    assert_eq!(head.status(), 404);

    // A body that is not the store's encoding is a bad request.
    let refusal = api
        .put_bytes(
            &wrong,
            "application/vnd.builderella.object",
            b"garbage".to_vec(),
        )
        .await
        .unwrap_err();
    assert_eq!(refusal.status, 400);

    // Which of these still need uploading.
    let answer: MissingObjectsResponse = api
        .post(
            "/objects/missing",
            &MissingObjectsRequest {
                digests: vec![raw_digest.clone(), absent.clone(), stored_digest.clone()],
            },
        )
        .await;
    assert_eq!(answer.missing, vec![absent]);
}

#[tokio::test]
async fn a_snapshot_with_a_missing_object_is_refused() {
    let harness = Harness::start().await;
    let api = harness.developer().await;
    let present = b"present".to_vec();
    api.put_object(&Digest::of_bytes(&present), &present).await;
    let absent = Digest::of_bytes(b"absent");
    let manifest = Manifest::new(vec![RootManifest {
        mount: ".".into(),
        entries: vec![
            Entry::File {
                path: "present".into(),
                digest: Digest::of_bytes(&present),
                size: present.len() as u64,
                executable: false,
            },
            Entry::File {
                path: "absent".into(),
                digest: absent.clone(),
                size: 6,
                executable: false,
            },
        ],
    }]);
    let register = RegisterSnapshotRequest {
        project: "app".into(),
        manifest: manifest.clone(),
        meta: meta(),
    };
    let refusal = api
        .try_post::<SnapshotView>("/snapshots", &register)
        .await
        .unwrap_err();
    assert_eq!(refusal.error.code, ErrorCode::SnapshotIncomplete);
    assert_eq!(refusal.status, 422);
    assert_eq!(
        refusal.error.details["missing"][0],
        serde_json::to_value(&absent).unwrap()
    );
    assert_eq!(refusal.error.details["missing_count"], 1);
    let unknown = api
        .try_get::<SnapshotView>(&format!("/snapshots/{}", manifest.id()))
        .await;
    assert_eq!(unknown.unwrap_err().status, 404);

    // Once the object is there the same snapshot registers, and its id is
    // the digest of the manifest object, which is itself stored.
    api.put_object(&absent, b"absent").await;
    let view: SnapshotView = api.post("/snapshots", &register).await;
    assert_eq!(view.id, manifest.id());
    assert_eq!(&view.manifest_digest, view.id.digest());
    let head = api
        .raw(
            reqwest::Method::HEAD,
            &format!("/objects/{}", view.manifest_digest),
        )
        .await;
    assert_eq!(head.status(), 200);

    // A manifest that does not validate is a bad request.
    let escaping = Manifest::new(vec![RootManifest {
        mount: ".".into(),
        entries: vec![Entry::Symlink {
            path: "out".into(),
            target: "../../etc".into(),
        }],
    }]);
    let refusal = api
        .try_post::<SnapshotView>(
            "/snapshots",
            &RegisterSnapshotRequest {
                project: "app".into(),
                manifest: escaping,
                meta: meta(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(refusal.error.code, ErrorCode::BadRequest);
}

// ------------------------------------------------------------------ events

/// One parsed server-sent event, or a comment line.
#[derive(Debug)]
enum Sse {
    Event {
        id: u64,
        kind: String,
        data: bella_core::api::EventRecord,
    },
    Comment,
}

struct SseReader {
    body: std::pin::Pin<Box<dyn futures_util::Stream<Item = reqwest::Result<bytes::Bytes>> + Send>>,
    buffer: String,
}

impl SseReader {
    async fn open(api: &Api, query: &str, last_event_id: Option<u64>) -> Self {
        let mut builder = api.builder(reqwest::Method::GET, &format!("/events{query}"));
        if let Some(id) = last_event_id {
            builder = builder.header("last-event-id", id.to_string());
        }
        let response = builder.send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        Self {
            body: Box::pin(response.bytes_stream()),
            buffer: String::new(),
        }
    }

    /// The next frame, or `None` if nothing arrives within `limit`.
    async fn next_within(&mut self, limit: Duration) -> Option<Sse> {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if let Some(end) = self.buffer.find("\n\n") {
                let block: String = self.buffer.drain(..end + 2).collect();
                return Some(parse_sse(block.trim_end()));
            }
            let chunk = tokio::time::timeout_at(deadline, self.body.next())
                .await
                .ok()??;
            self.buffer
                .push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
        }
    }

    /// The next event, skipping comments; panics after [`PATIENCE`].
    async fn next_event(&mut self) -> (u64, String, bella_core::api::EventRecord) {
        loop {
            match self.next_within(PATIENCE).await.expect("an event arrives") {
                Sse::Event { id, kind, data } => return (id, kind, data),
                Sse::Comment => {}
            }
        }
    }

    /// Every event that arrives before no event has come for `quiet`.
    /// Keep-alive comments do not count as activity.
    async fn drain(&mut self, quiet: Duration) -> Vec<u64> {
        let mut seen = Vec::new();
        let mut until = tokio::time::Instant::now() + quiet;
        loop {
            let left = until.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return seen;
            }
            match self.next_within(left).await {
                Some(Sse::Event { id, .. }) => {
                    seen.push(id);
                    until = tokio::time::Instant::now() + quiet;
                }
                Some(Sse::Comment) => {}
                None => return seen,
            }
        }
    }
}

fn parse_sse(block: &str) -> Sse {
    if block.starts_with(':') {
        return Sse::Comment;
    }
    let mut lines = block.lines();
    let id = lines
        .next()
        .unwrap()
        .strip_prefix("id: ")
        .unwrap()
        .parse()
        .unwrap();
    let kind = lines
        .next()
        .unwrap()
        .strip_prefix("event: ")
        .unwrap()
        .to_string();
    let data = serde_json::from_str(lines.next().unwrap().strip_prefix("data: ").unwrap()).unwrap();
    assert!(lines.next().is_none(), "one data line per event: {block}");
    Sse::Event { id, kind, data }
}

#[tokio::test]
async fn events_replay_after_a_sequence_and_otherwise_only_new_ones() {
    let harness = Harness::start_with(|config| {
        config.tuning.sse_keepalive = Duration::from_millis(200);
    })
    .await;
    let api = harness.admin_api();

    // Replay from the beginning: gap-free sequences from 1, in order, with
    // the event kind in both the field and the record.
    let mut replay = SseReader::open(&api, "?after=0", None).await;
    let (first, kind, record) = replay.next_event().await;
    assert_eq!(first, 1);
    assert_eq!(kind, record.kind);
    assert_eq!(record.seq, 1);
    let mut history = vec![first];
    history.extend(replay.drain(Duration::from_millis(500)).await);
    for pair in history.windows(2) {
        assert_eq!(pair[1], pair[0] + 1, "sequences are consecutive");
    }
    let newest = *history.last().unwrap();
    drop(replay);

    // Live only: nothing recorded before the stream opened is sent, and a
    // keep-alive comment comes while it is idle.
    let mut live = SseReader::open(&api, "", None).await;
    let mut comment = false;
    let until = tokio::time::Instant::now() + Duration::from_millis(700);
    loop {
        let left = until.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match live.next_within(left).await {
            Some(Sse::Comment) => comment = true,
            Some(Sse::Event { id, .. }) => panic!("an old event {id} was sent to a live stream"),
            None => break,
        }
    }
    assert!(comment, "an idle stream gets keep-alive comments");
    harness.token(Role::Viewer).await;
    let (id, kind, record) = live.next_event().await;
    assert!(id > newest);
    assert_eq!(kind, "principal.created");
    assert_eq!(record.seq, id);

    // Resuming after a sequence, by query or by header, starts right after it.
    let mut resumed = SseReader::open(&api, &format!("?after={newest}"), None).await;
    assert_eq!(resumed.next_event().await.0, newest + 1);
    let mut resumed = SseReader::open(&api, "", Some(newest - 1)).await;
    assert_eq!(resumed.next_event().await.0, newest);
    // A reconnect that repeats an older `after` with a newer header resumes
    // from the header.
    let mut resumed = SseReader::open(&api, "?after=1", Some(newest)).await;
    assert_eq!(resumed.next_event().await.0, newest + 1);
}

// -------------------------------------------------------------- enrollment

#[tokio::test]
async fn enrollment_is_rate_limited_before_the_code_is_checked() {
    let harness = Harness::start_with(|config| {
        config.tuning.enroll_limits = EnrollLimits {
            per_source_burst: 2,
            per_source_refill: Duration::from_secs(60),
            global_burst: 100,
            global_refill: Duration::from_secs(1),
        };
    })
    .await;
    let pairing: PairingCodeResponse = harness
        .admin_api()
        .post(
            "/enroll/pairing-codes",
            &CreatePairingCodeRequest {
                profile: MachineProfile::DedicatedBuilder,
                ttl_secs: None,
            },
        )
        .await;
    let attempt = |code: String| EnrollRequest {
        code,
        name: "guesser".into(),
        boot_id: boot(1),
        inventory: inventory("guesser", 4, 8),
    };
    let wrong = bella_net::PairingCode::generate().unwrap().to_string();
    for _ in 0..2 {
        let refusal = harness
            .anonymous()
            .try_post::<EnrollResponse>("/enroll", &attempt(wrong.clone()))
            .await
            .unwrap_err();
        assert_eq!(refusal.error.code, ErrorCode::Unauthorized);
    }
    // Over the limit even the right code is refused, without being used up.
    let refusal = harness
        .anonymous()
        .try_post::<EnrollResponse>("/enroll", &attempt(pairing.code.clone()))
        .await
        .unwrap_err();
    assert_eq!(refusal.status, 503);
    assert_eq!(refusal.error.code, ErrorCode::Unavailable);
    let retry_after: u64 = refusal.headers["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=60).contains(&retry_after));

    harness.advance(Duration::from_secs(60));
    let enrolled: EnrollResponse = harness
        .anonymous()
        .post("/enroll", &attempt(pairing.code.clone()))
        .await;
    assert!(enrolled.machine_token.starts_with(bella_net::TOKEN_PREFIX));
    // A pairing code is single use.
    harness.advance(Duration::from_secs(60));
    let refusal = harness
        .anonymous()
        .try_post::<EnrollResponse>("/enroll", &attempt(pairing.code))
        .await
        .unwrap_err();
    assert_eq!(refusal.error.code, ErrorCode::Unauthorized);
}

// --------------------------------------------------------------------- TLS

#[tokio::test]
async fn tls_with_a_pinned_client_and_a_wrong_pin_refused() {
    let harness = Harness::start_with(|config| {
        config.tls = Tls::SelfSigned {
            subject_alt_names: Vec::new(),
        };
    })
    .await;
    let fingerprint = harness.fingerprint().expect("TLS is on");
    assert!(harness.handle().public_url().starts_with("https://"));

    // The pinned client gets through.
    let me: WhoAmI = harness.admin_api().get("/whoami").await;
    assert_eq!(me.role, Role::Admin);

    // A client pinning another certificate is refused at the handshake.
    let wrong = http_client(Some(Fingerprint::of_certificate(b"another certificate")));
    let result = wrong
        .get(format!("https://{}/api/v1/healthz", harness.addr()))
        .send()
        .await;
    assert!(result.is_err(), "a wrong pin must fail the handshake");
    // Plain HTTP on the TLS port gets no answer.
    let plain = http_client(None)
        .get(format!("http://{}/api/v1/healthz", harness.addr()))
        .send()
        .await;
    assert!(plain.is_err() || !plain.unwrap().status().is_success());

    // The enrollment string carries the URL and the pin.
    let pairing: PairingCodeResponse = harness
        .admin_api()
        .post(
            "/enroll/pairing-codes",
            &CreatePairingCodeRequest {
                profile: MachineProfile::DedicatedBuilder,
                ttl_secs: Some(60),
            },
        )
        .await;
    let enrollment = Enrollment::parse(&pairing.enrollment, false).unwrap();
    assert_eq!(enrollment.fingerprint(), Some(fingerprint));
    assert_eq!(enrollment.url().port(), harness.addr().port());
    assert_eq!(enrollment.code().to_string(), pairing.code);

    // A worker over TLS completes the handshake.
    let enrolled = harness.enroll("tls-builder", 4, 8).await;
    let (mut worker, verdicts) =
        FakeWorker::connect(&harness, &enrolled, boot(1), 1, Vec::new()).await;
    assert!(verdicts.is_empty());
    worker.heartbeat().await;
}

#[tokio::test]
async fn plain_http_is_refused_off_loopback() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = ControllerConfig::new(dir.path(), "0.0.0.0:0".parse().unwrap());
    config.tls = Tls::Disabled;
    match Controller::start(config.clone()).await {
        Err(ControllerError::InsecureListen(_)) => {}
        other => panic!("expected a refusal, got {other:?}"),
    }
    // Nothing was created for the refused start.
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
}

#[tokio::test]
async fn the_admin_token_is_created_once_and_kept_private() {
    let mut harness = Harness::start().await;
    let file = harness.dir.path().join(bella_controller::ADMIN_TOKEN_FILE);
    let stored = std::fs::read_to_string(&file).unwrap();
    assert_eq!(stored.trim(), harness.admin);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "the token file is private");
    }
    let epoch = harness.handle().epoch();
    harness.restart().await;
    assert!(harness.handle().bootstrap_admin_token.is_none());
    assert_eq!(harness.handle().epoch(), epoch + 1);
    let me: WhoAmI = harness.admin_api().get("/whoami").await;
    assert_eq!(me.role, Role::Admin);
    assert!(harness.dir.path().join("ledger.sqlite").is_file());
    assert!(harness.dir.path().join("objects").is_dir());
}

// --------------------------------------------------------------- dashboard

#[tokio::test]
async fn the_dashboard_is_served_with_its_security_headers() {
    let harness = Harness::start().await;
    let base = format!("http://{}", harness.addr());
    let client = http_client(None);
    let page = client.get(format!("{base}/")).send().await.unwrap();
    assert_eq!(page.status(), 200);
    let headers = page.headers().clone();
    assert_eq!(headers["content-type"], "text/html; charset=utf-8");
    assert_eq!(headers["cache-control"], "no-cache");
    let csp = headers["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("default-src 'none'"));
    assert!(csp.contains("frame-ancestors 'none'"));
    assert!(!csp.contains("unsafe-inline"));
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["x-frame-options"], "DENY");
    let body = page.text().await.unwrap();
    assert!(body.contains("<html"), "{body}");

    for path in [
        "/nope",
        "/assets/../ledger.sqlite",
        "/%2e%2e/ledger.sqlite",
        "/assets/missing.js",
    ] {
        let response = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(response.status(), 404, "{path}");
    }
}

#[tokio::test]
async fn dedicated_machine_policy_round_trips_and_filters_plans() {
    use bella_core::api::{MachineView, PlanRequest, PlanResponse};
    use bella_core::machine::DedicationRule;
    use bella_core::platform::{Arch, Os, Platform, PlatformSelector};

    let harness = Harness::start().await;
    let developer = harness.developer().await;
    let enrolled = harness.enroll("dictator", 10, 32).await;
    let machine_path = format!("/machines/{}", enrolled.machine_id);
    let view = harness.machine(&enrolled.machine_id).await;

    // Dedicate the machine to Linux-only builds (matching the test harness worker's OS)
    // and iOS targets.
    let mut policy = view.policy.clone();
    policy.dedicated_to = vec![
        DedicationRule::Platform {
            platform: PlatformSelector::os(Os::Linux),
        },
        DedicationRule::Target {
            target: "ios".into(),
        },
    ];
    let updated: MachineView = harness
        .admin_api()
        .try_patch(
            &machine_path,
            &UpdateMachineRequest {
                policy: Some(policy),
                change_dedicated_to: Some(true),
                ..UpdateMachineRequest::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.policy.dedicated_to.len(), 2);

    // An unrelated policy edit without `change_dedicated_to` preserves `dedicated_to`.
    let mut legacy = updated.policy.clone();
    legacy.dedicated_to.clear();
    legacy.foreground_cpu_percent = 25;
    let preserved: MachineView = harness
        .admin_api()
        .try_patch(
            &machine_path,
            &UpdateMachineRequest {
                policy: Some(legacy),
                ..UpdateMachineRequest::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(preserved.policy.foreground_cpu_percent, 25);
    assert_eq!(preserved.policy.dedicated_to.len(), 2);

    // Planning a portable (`hosts = ["any"]`) job reports the machine dedicated.
    let mut portable = spec();
    portable.compatibility.build_hosts = vec![PlatformSelector::default()];
    let plan: PlanResponse = developer
        .post(
            "/plan",
            &PlanRequest {
                project: "app".into(),
                spec: portable,
                origin_platform: Platform {
                    os: Os::Linux,
                    arch: Arch::X86_64,
                },
            },
        )
        .await;
    assert!(!plan.feasible);
    let blocker = plan.placements[0].blocker.as_ref().unwrap();
    assert!(
        blocker.message.contains("dedicated to"),
        "{}",
        blocker.message
    );

    // Planning a matching Linux-only job is feasible.
    let mut linux_only = spec();
    linux_only.compatibility.build_hosts = vec![PlatformSelector::os(Os::Linux)];
    let plan: PlanResponse = developer
        .post(
            "/plan",
            &PlanRequest {
                project: "app".into(),
                spec: linux_only,
                origin_platform: Platform {
                    os: Os::Linux,
                    arch: Arch::X86_64,
                },
            },
        )
        .await;
    assert!(plan.feasible);
}

#[tokio::test]
async fn prefer_workloads_policy_validates_switches_atomically_and_allows_overflow_plans() {
    use bella_core::api::{MachineView, PlanRequest, PlanResponse};
    use bella_core::machine::DedicationRule;
    use bella_core::platform::{Arch, Os, Platform, PlatformSelector};

    let harness = Harness::start().await;
    let developer = harness.developer().await;
    let enrolled = harness.enroll("dictator", 10, 32).await;
    let machine_path = format!("/machines/{}", enrolled.machine_id);
    let view = harness.machine(&enrolled.machine_id).await;

    // 1. Start with hard dedication.
    let mut dedicated_policy = view.policy.clone();
    dedicated_policy.dedicated_to = vec![DedicationRule::Platform {
        platform: PlatformSelector::os(Os::Linux),
    }];
    let dedicated: MachineView = harness
        .admin_api()
        .try_patch(
            &machine_path,
            &UpdateMachineRequest {
                policy: Some(dedicated_policy),
                change_dedicated_to: Some(true),
                ..UpdateMachineRequest::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(dedicated.policy.dedicated_to.len(), 1);

    // 2. Reject `DedicationRule::PinnedOnly` in `prefer_workloads`.
    let mut bad_policy = dedicated.policy.clone();
    bad_policy.prefer_workloads = vec![DedicationRule::PinnedOnly];
    let err = harness
        .admin_api()
        .try_patch::<MachineView>(
            &machine_path,
            &UpdateMachineRequest {
                policy: Some(bad_policy),
                change_prefer_workloads: Some(true),
                ..UpdateMachineRequest::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.status, 400);
    assert_eq!(err.error.code, ErrorCode::BadRequest);

    // 3. Atomically clear `dedicated_to` and set `prefer_workloads` in ONE PATCH.
    let mut switch_policy = dedicated.policy.clone();
    switch_policy.dedicated_to.clear();
    switch_policy.prefer_workloads = vec![
        DedicationRule::Platform {
            platform: PlatformSelector::os(Os::Linux),
        },
        DedicationRule::Capability {
            capability: "Xcode".into(),
        },
    ];
    let switched: MachineView = harness
        .admin_api()
        .try_patch(
            &machine_path,
            &UpdateMachineRequest {
                policy: Some(switch_policy),
                change_dedicated_to: Some(true),
                change_prefer_workloads: Some(true),
                ..UpdateMachineRequest::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(switched.policy.revision, dedicated.policy.revision + 1);
    assert!(switched.policy.dedicated_to.is_empty());
    assert_eq!(switched.policy.prefer_workloads.len(), 2);
    assert_eq!(
        switched.policy.prefer_workloads[1],
        DedicationRule::Capability {
            capability: "xcode".into(),
        }
    );

    // 4. Legacy / partial PATCH without `change_prefer_workloads` preserves `prefer_workloads`.
    let mut legacy = switched.policy.clone();
    legacy.prefer_workloads.clear();
    legacy.foreground_cpu_percent = 25;
    let preserved: MachineView = harness
        .admin_api()
        .try_patch(
            &machine_path,
            &UpdateMachineRequest {
                policy: Some(legacy),
                ..UpdateMachineRequest::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(preserved.policy.foreground_cpu_percent, 25);
    assert_eq!(
        preserved.policy.prefer_workloads,
        switched.policy.prefer_workloads
    );

    // 5. Planning a portable (`hosts = ["any"]`) job treats the preferring machine as feasible.
    let mut portable = spec();
    portable.compatibility.build_hosts = vec![PlatformSelector::default()];
    let plan: PlanResponse = developer
        .post(
            "/plan",
            &PlanRequest {
                project: "app".into(),
                spec: portable,
                origin_platform: Platform {
                    os: Os::Linux,
                    arch: Arch::X86_64,
                },
            },
        )
        .await;
    assert!(plan.feasible);
}

#[tokio::test]
async fn unpin_clears_machine_pins_for_single_job_and_whole_queue() {
    use bella_core::api::{JobView, UnpinJobRequest, UnpinQueueResponse};
    use bella_core::platform::{Os, PlacementChoice, PlatformSelector};

    let harness = Harness::start().await;
    let developer = harness.developer().await;
    let _worker = harness.enroll("box-one", 8, 16).await;
    let snapshot = harness
        .snapshot(&developer, "app", &[("a", &b"a"[..])])
        .await;

    // 1. Recipe with build_hosts pinned to `box-one` -> unpinning restores PlacementChoice::Any.
    let mut recipe_spec = spec();
    recipe_spec.compatibility.build_hosts = vec![PlatformSelector::os(Os::Linux)];
    recipe_spec.placement = PlacementChoice::Machine {
        machine: "box-one".into(),
    };
    let job1: JobView = developer
        .post("/jobs", &request("app", snapshot.clone(), recipe_spec))
        .await;

    let unpinned1: JobView = developer
        .post(
            &format!("/jobs/{}/unpin", job1.id),
            &UnpinJobRequest::default(),
        )
        .await;
    assert_eq!(unpinned1.spec.unwrap().placement, PlacementChoice::Any);

    // 2. Ad-hoc command (`build_hosts` empty) pinned to Linux `box-one` -> queue unpin
    //    converts it to `Require { platform: linux }` so it spreads across Linux workers.
    let mut adhoc_spec = spec();
    adhoc_spec.compatibility.build_hosts.clear();
    adhoc_spec.placement = PlacementChoice::Machine {
        machine: "box-one".into(),
    };
    let job2: JobView = developer
        .post("/jobs", &request("app", snapshot, adhoc_spec))
        .await;

    let bulk: UnpinQueueResponse = harness
        .admin_api()
        .post("/queue/unpin", &serde_json::json!({}))
        .await;
    assert_eq!(bulk.unpinned.len(), 1);
    assert_eq!(bulk.unpinned[0].id, job2.id);
    assert_eq!(
        bulk.unpinned[0].spec.as_ref().unwrap().placement,
        PlacementChoice::Require {
            platform: PlatformSelector::os(Os::Linux),
        }
    );

    // Calling queue unpin again finds nothing left to unpin.
    let again: UnpinQueueResponse = harness
        .admin_api()
        .post("/queue/unpin", &serde_json::json!({}))
        .await;
    assert!(again.unpinned.is_empty());

    // Fleet compatibility returns deterministic per-machine verdicts for active jobs.
    let compat: bella_core::api::FleetCompatibility =
        harness.admin_api().get("/fleet/compatibility").await;
    assert_eq!(compat.machines.len(), 1);
    assert_eq!(compat.jobs.len(), 2);
    assert!(compat.jobs.iter().all(|j| j.cells.len() == 1));
}

#[tokio::test]
async fn explain_pin_checks_other_workers_without_changing_the_job() {
    use bella_core::api::ExplainResponse;
    use bella_core::job::JobPhase;
    use bella_core::platform::PlacementChoice;

    let harness = Harness::start().await;
    let developer = harness.developer().await;
    let pinned = harness.enroll("pinned", 8, 16).await;
    let _small = harness.enroll("small", 8, 8).await;
    let mut spec = spec_with_memory(12);
    spec.placement = PlacementChoice::Machine {
        machine: pinned.machine_id.to_string(),
    };
    let job = harness.submit(&developer, "app", spec).await;
    let path = format!("/jobs/{}/explain", job.id);
    let explain: ExplainResponse = developer.get(&path).await;
    assert_eq!(explain.phase, JobPhase::Queued);
    assert!(
        explain
            .suggestions
            .iter()
            .any(|s| s.contains("without another compatible worker"))
    );

    let _offline = harness.enroll("offline", 8, 32).await;
    let explain: ExplainResponse = developer.get(&path).await;
    assert!(
        explain
            .suggestions
            .iter()
            .any(|s| s.contains("temporarily unavailable"))
    );

    let _ready = harness.worker("ready").await;
    let explain: ExplainResponse = developer.get(&path).await;
    assert!(
        explain
            .suggestions
            .iter()
            .any(|s| s.contains("Another worker can fit this job"))
    );
    let queued = harness.job(&job.id).await;
    assert_eq!(queued.phase, JobPhase::Queued);
    assert_eq!(queued.pinned_machine, Some(pinned.machine_id.to_string()));
}

#[tokio::test]
async fn adaptive_load_backs_off_on_expired_offer_and_persists_across_restart() {
    let mut harness = Harness::start().await;
    let mut worker = harness.worker("box-one").await;
    let machine_id = worker.machine_id.clone();

    let before = harness.machine(&machine_id).await;
    assert_eq!(
        before.adaptive.as_ref().map(|a| a.cpu_scale_bps),
        Some(10_000)
    );

    // Submit a job; receive the offer on the worker and leave it unanswered
    // until the offer expires so the controller observes unresponsiveness.
    let developer = harness.developer().await;
    let _job = harness.submit(&developer, "app", spec()).await;
    let (_cmd_id, _offer) = worker.expect_offer().await;

    // Advance the controller clock past offer_expiry so the sweep expires it.
    harness.clock.advance(Duration::from_secs(60));
    let lowered = harness
        .machine_until(&machine_id, "adaptive cap drops below 100%", |m| {
            m.adaptive
                .as_ref()
                .is_some_and(|a| a.cpu_scale_bps < 10_000 && a.distress_events >= 1)
        })
        .await;
    let adaptive = lowered.adaptive.expect("adaptive view present");
    assert_eq!(adaptive.cpu_scale_bps, 8500);
    assert_eq!(adaptive.distress_events, 1);

    // Learned adaptive state survives a controller restart.
    worker.disconnect().await;
    harness.restart().await;
    let after_restart = harness.machine(&machine_id).await;
    assert_eq!(
        after_restart.adaptive.as_ref().map(|a| a.cpu_scale_bps),
        Some(8500)
    );
    assert_eq!(
        after_restart.adaptive.as_ref().map(|a| a.distress_events),
        Some(1)
    );
}

#[tokio::test]
async fn submit_and_plan_advise_when_past_runs_were_overreserved() {
    use bella_core::api::{OptimizationCode, PlanRequest, PlanResponse};
    use bella_core::job::{CleanupState, JobPhase, Outcome};
    use bella_core::platform::{Arch, Os, Platform};
    use bella_core::protocol::{AttemptEvent, ScopeIdentity, ScopeKind, UsageSummary};
    use bella_core::resources::{ResourceEnvelope, ResourceVector};

    let harness = Harness::start().await;
    let mut worker = harness.worker("builder-one").await;
    let developer = harness.developer().await;

    let mut oversized = spec_with_memory(8);
    oversized.recipe = "slow-build".into();
    oversized.envelope = ResourceEnvelope::fixed(ResourceVector::new(4000, 8 * GIB, 0));

    // Run 1: reserves 4 CPUs / 8 GiB, actually uses 0.5 CPU avg and 1 GiB peak.
    let first = harness.submit(&developer, "app", oversized.clone()).await;
    assert!(
        !first.optimization_hints.iter().any(|h| matches!(
            h.code,
            OptimizationCode::OverreservedMemory | OptimizationCode::OverreservedCpu
        )),
        "no historical hints before any run finishes: {:?}",
        first.optimization_hints
    );
    assert!(
        first
            .optimization_hints
            .iter()
            .any(|hint| hint.code == OptimizationCode::UncachedBuild && hint.action.is_none())
    );
    let offer = worker.start_next().await;
    worker
        .events(
            &offer.attempt,
            vec![
                AttemptEvent::Preparing,
                AttemptEvent::Started {
                    scope: ScopeIdentity {
                        kind: ScopeKind::UnixProcessGroup,
                        name: "attempt-1".into(),
                        detail: String::new(),
                    },
                },
            ],
        )
        .await;
    let live = harness.job(&first.id).await;
    assert!(
        live.current_attempt()
            .unwrap()
            .observation_started_at
            .is_some()
    );
    assert!(!live.optimization_hints.iter().any(|hint| matches!(
        hint.code,
        OptimizationCode::UncachedBuild
            | OptimizationCode::OverreservedMemory
            | OptimizationCode::OverreservedCpu
    )));
    harness.clock.advance(Duration::from_secs(30));
    worker
        .events(
            &offer.attempt,
            vec![AttemptEvent::Exited {
                outcome: Outcome::Succeeded,
                usage: UsageSummary {
                    cpu_time_ms: 15_000,
                    memory_current_bytes: 512 * (1 << 20),
                    memory_peak_bytes: GIB,
                    ..UsageSummary::default()
                },
            }],
        )
        .await;
    let cleaning = harness.job(&first.id).await;
    assert!(!cleaning.optimization_hints.iter().any(|hint| matches!(
        hint.code,
        OptimizationCode::UncachedBuild
            | OptimizationCode::OverreservedMemory
            | OptimizationCode::OverreservedCpu
    )));
    worker.event(&offer.attempt, released()).await;
    harness
        .job_until(&first.id, "first job finishes and releases", |j| {
            j.phase == JobPhase::Finished && j.cleanup == CleanupState::Released
        })
        .await;

    // Run 2: submitting the same over-reserved recipe immediately returns past
    // utilization statistics and next-run sizing advice.
    let second = harness.submit(&developer, "app", oversized.clone()).await;
    assert!(
        second
            .optimization_hints
            .iter()
            .any(|hint| hint.code == OptimizationCode::UncachedBuild
                && hint.action.is_some()
                && hint.message.contains("Comparable completed runs"))
    );
    let mem_hint = second
        .optimization_hints
        .iter()
        .find(|h| h.code == OptimizationCode::OverreservedMemory)
        .expect("submit response should include historical memory advice");
    assert!(
        mem_hint.message.contains("Last run of recipe `slow-build`"),
        "{}",
        mem_hint.message
    );
    assert!(mem_hint.message.contains("12%"), "{}", mem_hint.message);
    assert!(
        mem_hint
            .action
            .as_deref()
            .unwrap_or("")
            .contains("For the next run"),
        "{:?}",
        mem_hint.action
    );
    let cpu_hint = second
        .optimization_hints
        .iter()
        .find(|h| h.code == OptimizationCode::OverreservedCpu)
        .expect("submit response should include historical CPU advice");
    assert!(
        cpu_hint.message.contains("Last run of recipe `slow-build`"),
        "{}",
        cpu_hint.message
    );
    assert!(cpu_hint.message.contains("12%"), "{}", cpu_hint.message);

    // Planning the same recipe surfaces the same past-utilization advice too.
    let plan: PlanResponse = developer
        .post(
            "/plan",
            &PlanRequest {
                project: "app".into(),
                spec: oversized.clone(),
                origin_platform: Platform {
                    os: Os::Macos,
                    arch: Arch::Aarch64,
                },
            },
        )
        .await;
    assert!(
        plan.advice
            .iter()
            .any(|line| line.contains("Over-reserved memory (past runs)")),
        "{:?}",
        plan.advice
    );
    assert!(
        plan.advice
            .iter()
            .any(|line| line.contains("Under-utilized CPU (past runs)")),
        "{:?}",
        plan.advice
    );

    // Run 3: when the caller follows the advice and lowers cpu/memory, neither
    // over-reservation hint fires.
    let mut right_sized = oversized.clone();
    right_sized.envelope = ResourceEnvelope::fixed(ResourceVector::new(1000, 2 * GIB, 0));
    let third = harness.submit(&developer, "app", right_sized).await;
    assert!(
        !third.optimization_hints.iter().any(|h| matches!(
            h.code,
            OptimizationCode::OverreservedMemory | OptimizationCode::OverreservedCpu
        )),
        "right-sized submission should not warn: {:?}",
        third.optimization_hints
    );

    // A recipe that requires `docker` builds inside the Docker daemon, where
    // the worker cannot measure it: the same history gives no shrink advice.
    let mut in_docker = oversized.clone();
    in_docker
        .compatibility
        .requires
        .push(bella_core::platform::CapabilityRequirement {
            name: "docker".into(),
            version: None,
            attributes: Default::default(),
        });
    let plan_docker: PlanResponse = developer
        .post(
            "/plan",
            &PlanRequest {
                project: "app".into(),
                spec: in_docker,
                origin_platform: Platform {
                    os: Os::Macos,
                    arch: Arch::Aarch64,
                },
            },
        )
        .await;
    assert!(
        !plan_docker.advice.iter().any(|line| {
            line.contains("Over-reserved memory") || line.contains("Under-utilized CPU")
        }),
        "docker plan should not emit shrink advice: {:?}",
        plan_docker.advice
    );

    // An ad-hoc shell pipeline that invokes `docker run` without declaring
    // `requires = ["docker"]` also runs inside dockerd, so it must not receive
    // over-reservation warnings or shrink advice.
    let mut ad_hoc_docker = oversized.clone();
    ad_hoc_docker.recipe = bella_core::job::AD_HOC_RECIPE.into();
    ad_hoc_docker.steps[0].command = bella_core::job::CommandSpec::Argv {
        argv: vec![
            "sh".into(),
            "-ec".into(),
            "tar -cf - . | docker run --rm -i --cpus=4 --memory=4g node:24-alpine npm test".into(),
        ],
    };
    let ad_hoc_docker_job = harness
        .submit(&developer, "app", ad_hoc_docker.clone())
        .await;
    assert!(
        !ad_hoc_docker_job.auto_size,
        "ad-hoc docker command should persist auto_size=false"
    );
    assert!(
        !ad_hoc_docker_job
            .optimization_hints
            .iter()
            .any(|h| matches!(
                h.code,
                OptimizationCode::OverreservedMemory | OptimizationCode::OverreservedCpu
            )),
        "ad-hoc docker submission should not warn: {:?}",
        ad_hoc_docker_job.optimization_hints
    );
    let plan_ad_hoc_docker: PlanResponse = developer
        .post(
            "/plan",
            &PlanRequest {
                project: "app".into(),
                spec: ad_hoc_docker,
                origin_platform: Platform {
                    os: Os::Macos,
                    arch: Arch::Aarch64,
                },
            },
        )
        .await;
    assert!(
        !plan_ad_hoc_docker.advice.iter().any(|line| {
            line.contains("Over-reserved memory") || line.contains("Under-utilized CPU")
        }),
        "ad-hoc docker plan should not emit shrink advice: {:?}",
        plan_ad_hoc_docker.advice
    );

    // Run 4: opting out with `auto_size = false` suppresses downward
    // over-reservation hints even when recent warm runs used much less memory/CPU.
    let mut fixed_headroom = oversized;
    fixed_headroom.auto_size = false;
    let fourth = harness
        .submit(&developer, "app", fixed_headroom.clone())
        .await;
    assert!(
        !fourth.optimization_hints.iter().any(|h| matches!(
            h.code,
            OptimizationCode::OverreservedMemory | OptimizationCode::OverreservedCpu
        )),
        "auto_size=false submission should not warn: {:?}",
        fourth.optimization_hints
    );
    let plan_no_auto: PlanResponse = developer
        .post(
            "/plan",
            &PlanRequest {
                project: "app".into(),
                spec: fixed_headroom,
                origin_platform: Platform {
                    os: Os::Macos,
                    arch: Arch::Aarch64,
                },
            },
        )
        .await;
    assert!(
        !plan_no_auto.advice.iter().any(|line| {
            line.contains("Over-reserved memory") || line.contains("Under-utilized CPU")
        }),
        "auto_size=false plan should not emit shrink advice: {:?}",
        plan_no_auto.advice
    );
}

#[tokio::test]
async fn failures_are_searched_compared_and_announced_to_the_next_submitter() {
    use bella_core::api::{FailureEvidence, JobView, SessionInfo, WarningCode};
    use bella_core::job::Outcome;

    let harness = Harness::start().await;
    let mut worker = harness.worker("box-one").await;
    let developer = harness.developer().await;
    let failed = Outcome::Failed {
        step: Some("compile".into()),
        exit_code: Some(1),
    };
    let mut jobs = Vec::new();
    for source in ["one", "two"] {
        let snapshot = harness
            .snapshot(&developer, "app", &[("a", source.as_bytes())])
            .await;
        let mut submission = request("app", snapshot, spec());
        submission.session = Some(SessionInfo {
            id: bella_core::SessionId::derive(source.as_bytes()),
            label: None,
            agent: None,
            origin_machine: Some("desk".into()),
            thread_ref: Some(format!("t3:thread-{source}")),
        });
        let job: JobView = developer.post("/jobs", &submission).await;
        assert!(job.warnings.is_empty(), "{:?}", job.warnings);
        let offer = worker.start_next().await;
        worker
            .log(
                &offer.attempt,
                "compile",
                b"starting\nerror: cannot find b\ndone\n",
            )
            .await;
        worker.finish(&offer.attempt, failed.clone()).await;
        jobs.push(job.id);
    }

    let second = harness
        .job_until(&jobs[1], "the failure history", |job| {
            job.failure_history.is_some()
        })
        .await;
    let history = second.failure_history.unwrap();
    assert_eq!(
        (history.occurrences, history.previous),
        (2, Some(jobs[0].clone()))
    );
    assert_eq!(second.failure_errors.unwrap().first_line, 2);
    assert_eq!(history.other_session, Some(jobs[0].clone()));

    let viewer = harness.api(&harness.token(Role::Viewer).await);
    let evidence: FailureEvidence = viewer.get(&format!("/jobs/{}/evidence", jobs[1])).await;
    assert_eq!(
        evidence.numbered(),
        ["1: starting", "2: error: cannot find b", "3: done"]
    );
    assert_eq!(evidence.machine, "box-one");

    // The next submitter is told, whatever its source, once both are kept.
    let snapshot = harness.snapshot(&developer, "app", &[("a", b"3")]).await;
    let deadline = tokio::time::Instant::now() + PATIENCE;
    let third = loop {
        let job: JobView = developer
            .post("/jobs", &request("app", snapshot.clone(), spec()))
            .await;
        if !job.warnings.is_empty() {
            break job;
        }
        assert!(tokio::time::Instant::now() < deadline, "never warned");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(third.warnings.len(), 1, "{:?}", third.warnings);
    assert_eq!(third.warnings[0].code, WarningCode::RepeatedFailure);
    assert!(third.warnings[0].jobs.contains(&jobs[0]));
    let refusal = developer
        .try_get::<FailureEvidence>(&format!("/jobs/{}/evidence", third.id))
        .await
        .unwrap_err();
    assert_eq!(refusal.error.code, ErrorCode::InvalidState);
}

#[tokio::test]
async fn an_eviction_lowers_the_memory_cap_and_is_no_clean_run() {
    use bella_core::job::{Outcome, PROTECTIVE_EVICTION};

    let mut harness = Harness::start().await;
    let mut worker = harness.worker("box-one").await;
    let machine_id = worker.machine_id.clone();
    let developer = harness.developer().await;
    harness.submit(&developer, "app", spec()).await;
    let offer = worker.start_next().await;
    worker
        .finish(
            &offer.attempt,
            Outcome::InfraInterrupted {
                detail: format!("{PROTECTIVE_EVICTION}: memory pressure critical"),
            },
        )
        .await;
    let lowered = harness
        .machine_until(&machine_id, "the memory cap to drop", |m| {
            m.adaptive
                .as_ref()
                .is_some_and(|a| a.memory_scale_bps < 10_000)
        })
        .await
        .adaptive
        .unwrap();
    assert_eq!((lowered.memory_scale_bps, lowered.evictions), (8_500, 1));
    assert_eq!((lowered.cpu_scale_bps, lowered.clean_runs), (10_000, 0));

    worker.disconnect().await;
    harness.restart().await;
    let kept = harness.machine(&machine_id).await.adaptive.unwrap();
    assert_eq!((kept.memory_scale_bps, kept.evictions), (8_500, 1));
}

#[tokio::test]
async fn external_reservations_rbac_scheduler_dispatch_and_expiry() {
    use bella_core::api::{
        CreateReservationRequest, ExternalReservationView, JobView, RenewReservationRequest,
    };
    use bella_core::job::{JobPhase, Outcome, QueueReasonCode};
    use bella_core::machine::ReservationShare;
    use bella_core::resources::{ResourceEnvelope, ResourceVector};

    let harness = Harness::start().await;
    let mut worker = harness.worker("maxis").await; // 16 CPUs, 64 GiB (dedicated ceiling 14.4 / 57.6 GiB)
    let machine_id = worker.machine_id.clone();

    // Version advertises external_reservations_v1.
    let version: serde_json::Value = harness.admin_api().get("/version").await;
    assert_eq!(version["external_reservations_v1"], true);

    let viewer = harness.api(&harness.token(Role::Viewer).await);
    let dev1 = harness.developer().await;
    let dev2 = harness.developer().await;
    let admin = harness.admin_api();

    let whole_req = CreateReservationRequest {
        share: ReservationShare::Whole,
        duration_secs: Some(10),
        indefinite: false,
        reason: "DeepTest2 session".into(),
    };

    // Viewer cannot create reservations.
    let refusal = viewer
        .try_post::<ExternalReservationView>(
            &format!("/machines/{machine_id}/reservations"),
            &whole_req,
        )
        .await
        .unwrap_err();
    assert_eq!(refusal.status, 403);

    // Developer cannot create indefinite or >24h reservations.
    let refusal = dev1
        .try_post::<ExternalReservationView>(
            &format!("/machines/{machine_id}/reservations"),
            &CreateReservationRequest {
                share: ReservationShare::Whole,
                duration_secs: None,
                indefinite: true,
                reason: "forever".into(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(refusal.status, 403);

    let refusal = dev1
        .try_post::<ExternalReservationView>(
            &format!("/machines/{machine_id}/reservations"),
            &CreateReservationRequest {
                share: ReservationShare::Whole,
                duration_secs: Some(48 * 3600),
                indefinite: false,
                reason: "too long".into(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(refusal.status, 400);

    // Dev1 reserves the whole machine for 30 minutes.
    let rsv: ExternalReservationView = dev1
        .post(&format!("/machines/{machine_id}/reservations"), &whole_req)
        .await;
    assert!(rsv.exclusive);
    assert_eq!(rsv.machine_id, machine_id);

    // Machine view reflects the reservation.
    let m = harness.machine(&machine_id).await;
    assert!(m.external_exclusive);
    assert_eq!(m.external_reservations.len(), 1);

    // Dev2 cannot renew or release dev1's reservation.
    assert_eq!(
        dev2.try_post::<ExternalReservationView>(
            &format!("/reservations/{}/renew", rsv.id),
            &RenewReservationRequest {
                duration_secs: Some(3600),
                indefinite: false,
            },
        )
        .await
        .unwrap_err()
        .status,
        403
    );
    assert_eq!(
        dev2.try_delete::<ExternalReservationView>(&format!("/reservations/{}", rsv.id))
            .await
            .unwrap_err()
            .status,
        403
    );

    // Submitting a job while whole-reserved queues it with ExternalReservation (not never_runnable).
    let waiting: JobView = harness.submit(&dev1, "app", spec()).await;
    let explained = harness
        .job_until(&waiting.id, "queue reason is external_reservation", |j| {
            j.queue_reason
                .as_ref()
                .is_some_and(|r| r.code == QueueReasonCode::ExternalReservation)
        })
        .await;
    assert_eq!(explained.phase, JobPhase::Queued);
    assert!(
        explained
            .warnings
            .iter()
            .all(|w| w.code != bella_core::api::WarningCode::NeverRunnable),
        "temporary external reservation must not trigger never_runnable: {:?}",
        explained.warnings
    );

    // Advance the clock past the 10 s lease (still within the 15 s telemetry freshness
    // window, so the worker stays connected and fresh) -> expiry sweep expires the
    // reservation and dispatches the waiting job immediately.
    harness.advance(Duration::from_secs(11));
    harness
        .machine_until(&machine_id, "external reservation expires", |m| {
            !m.external_exclusive && m.external_reservations.is_empty()
        })
        .await;
    let offer = worker.start_next().await;
    assert_eq!(offer.job_id, waiting.id);
    worker.finish(&offer.attempt, Outcome::Succeeded).await;
    harness
        .job_until(&waiting.id, "waiting job finishes after expiry", |j| {
            j.phase == JobPhase::Finished
        })
        .await;

    // Now test a partial 50% reservation (8 CPUs, 32 GiB withheld from 14.4 CPUs / 57.6 GiB ceiling
    // -> 6.4 CPUs / 25.6 GiB left for Builderella).
    let partial: ExternalReservationView = admin
        .post(
            &format!("/machines/{machine_id}/reservations"),
            &CreateReservationRequest {
                share: ReservationShare::Percent {
                    cpu_percent: 50,
                    memory_percent: 50,
                    disk_bytes: 0,
                },
                duration_secs: None,
                indefinite: true,
                reason: "half host for containers".into(),
            },
        )
        .await;
    assert!(!partial.exclusive);
    assert!(partial.expires_at.is_none());

    // A 4-CPU job fits immediately alongside the 50% external reservation.
    let mut small_spec = spec();
    small_spec.envelope = ResourceEnvelope::fixed(ResourceVector::new(4000, 8 * GIB, 0));
    let small_job = harness.submit(&dev1, "app", small_spec).await;
    let small_offer = worker.start_next().await;
    assert_eq!(small_offer.job_id, small_job.id);
    worker
        .finish(&small_offer.attempt, Outcome::Succeeded)
        .await;
    harness
        .job_until(&small_job.id, "small job finishes", |j| {
            j.phase == JobPhase::Finished
        })
        .await;

    // An 8-CPU job waits with ExternalReservation until the partial reservation is released.
    let mut big_spec = spec();
    big_spec.envelope = ResourceEnvelope::fixed(ResourceVector::new(8000, 8 * GIB, 0));
    let big_job = harness.submit(&dev1, "app", big_spec).await;
    harness
        .job_until(
            &big_job.id,
            "big job blocked by external reservation",
            |j| {
                j.queue_reason
                    .as_ref()
                    .is_some_and(|r| r.code == QueueReasonCode::ExternalReservation)
            },
        )
        .await;

    // Releasing the reservation immediately unblocks and dispatches the 8-CPU job.
    let released: ExternalReservationView =
        admin.delete(&format!("/reservations/{}", partial.id)).await;
    assert!(released.released_at.is_some());
    let big_offer = worker.start_next().await;
    assert_eq!(big_offer.job_id, big_job.id);
    worker.finish(&big_offer.attempt, Outcome::Succeeded).await;
}

#[tokio::test]
async fn machine_policy_tokens_are_validated_and_reflected_in_budget() {
    let harness = Harness::start().await;
    let admin = harness.admin_api();
    let enrolled = harness.enroll("gpu-box", 8, 16).await;
    let path = format!("/machines/{}", enrolled.machine_id);
    let view = harness.machine(&enrolled.machine_id).await;

    // Invalid token name and zero count are rejected with 400.
    for (name, count) in [("GPU", 1), ("", 1), ("gpu", 0)] {
        let mut bad = view.policy.clone();
        bad.tokens.insert(name.into(), count);
        let refusal = admin
            .try_patch::<serde_json::Value>(
                &path,
                &UpdateMachineRequest {
                    policy: Some(bad),
                    ..UpdateMachineRequest::default()
                },
            )
            .await
            .expect_err("invalid token policy must be rejected");
        assert_eq!(
            refusal.status, 400,
            "token {name}={count} must return 400: {refusal:?}"
        );
    }

    // Valid tokens persist and appear in managed_ceiling.
    let mut good = view.policy.clone();
    good.tokens.insert("gpu".into(), 1);
    good.tokens.insert("ios-simulator".into(), 2);
    let updated: bella_core::api::MachineView = admin
        .try_patch(
            &path,
            &UpdateMachineRequest {
                policy: Some(good),
                ..UpdateMachineRequest::default()
            },
        )
        .await
        .expect("valid token policy is accepted");
    assert_eq!(updated.policy.tokens.get("gpu"), Some(&1));
    assert_eq!(updated.policy.tokens.get("ios-simulator"), Some(&2));
    assert_eq!(updated.managed_ceiling.token("gpu"), 1);
    assert_eq!(updated.managed_ceiling.token("ios-simulator"), 2);
}
