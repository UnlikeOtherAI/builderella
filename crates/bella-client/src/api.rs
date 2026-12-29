//! One method per route of `bella_core::api`.

use crate::client::{Call, Client};
use crate::error::ClientError;
use bella_core::api::{
    ArtifactView, CreatePairingCodeRequest, CreateReservationRequest, CreateTokenRequest,
    EnrollRequest, EnrollResponse, EnvironmentView, ExplainResponse, ExternalReservationView,
    FailureEvidence, FailureNote, FleetOverview, IDEMPOTENCY_HEADER, JobView, ListJobsQuery,
    ListMessagesQuery, ListNotesQuery, ListReservationsQuery, LogPage, LogQuery, MachineView,
    MissingObjectsRequest, MissingObjectsResponse, NoteRequest, Notice, PairingCodeResponse,
    PlanRequest, PlanResponse, ProjectPolicy, ProjectView, QueueView, RegisterSnapshotRequest,
    RenewReservationRequest, SnapshotView, SubmitJobRequest, TokenResponse, UpdateMachineRequest,
    WaitQuery, WaitResponse, WantedNote, WantedNotesQuery, WhoAmI,
};
use bella_core::{EnvironmentId, JobId, MachineId, ReservationId, SnapshotId};
use reqwest::Method;
use reqwest::header::{HeaderName, HeaderValue};
use std::time::{Duration, Instant};

/// The longest the controller holds `GET /jobs/{id}/wait` open.
pub const MAX_WAIT: Duration = Duration::from_secs(60);

/// A fresh idempotency key for [`Client::submit_job`].
///
/// Generate one key per intended job and reuse it for every repeat of that
/// submission, including repeats after a crash of the caller: the
/// controller returns the same job for the same key.
pub fn new_idempotency_key() -> String {
    uuid::Uuid::now_v7().simple().to_string()
}

impl Client {
    /// `GET /healthz`: the controller is up. Needs no token. The body of
    /// the answer is not interpreted.
    pub async fn health(&self) -> Result<(), ClientError> {
        let call = Call::new(Method::GET, self.endpoint(&["healthz"])?).unauthenticated();
        self.fetch(&call).await.map(|_| ())
    }

    /// `GET /version`: the controller's version and protocol version, as
    /// the JSON object the controller sends (`version`, `protocol_version`,
    /// `api_prefix`). Needs any valid token.
    pub async fn version(&self) -> Result<serde_json::Value, ClientError> {
        self.json(&Call::new(Method::GET, self.endpoint(&["version"])?))
            .await
    }

    /// `GET /whoami`: the principal behind this client's token.
    pub async fn whoami(&self) -> Result<WhoAmI, ClientError> {
        self.json(&Call::new(Method::GET, self.endpoint(&["whoami"])?))
            .await
    }

    /// `POST /tokens` (admin): mint a token. Sent once: a repeat would mint
    /// a second token.
    pub async fn create_token(
        &self,
        request: &CreateTokenRequest,
    ) -> Result<TokenResponse, ClientError> {
        let call = Call::new(Method::POST, self.endpoint(&["tokens"])?).json(request)?;
        self.json(&call).await
    }

    /// `POST /enroll/pairing-codes` (admin): create a single-use pairing
    /// code. Sent once.
    pub async fn create_pairing_code(
        &self,
        request: &CreatePairingCodeRequest,
    ) -> Result<PairingCodeResponse, ClientError> {
        let call =
            Call::new(Method::POST, self.endpoint(&["enroll", "pairing-codes"])?).json(request)?;
        self.json(&call).await
    }

    /// `POST /enroll`: exchange a pairing code for a machine identity. The
    /// code in the body is the credential, so no token is sent. Sent once:
    /// the code is single use.
    pub async fn enroll(&self, request: &EnrollRequest) -> Result<EnrollResponse, ClientError> {
        let call = Call::new(Method::POST, self.endpoint(&["enroll"])?)
            .unauthenticated()
            .json(request)?;
        self.json(&call).await
    }

    /// `POST /objects/missing`: which of these objects the controller does
    /// not have. A lookup, so it is retried.
    pub async fn missing_objects(
        &self,
        request: &MissingObjectsRequest,
    ) -> Result<MissingObjectsResponse, ClientError> {
        let call = Call::new(Method::POST, self.endpoint(&["objects", "missing"])?)
            .retry()
            .json(request)?;
        self.json(&call).await
    }

    /// `POST /snapshots`: publish a snapshot whose objects are uploaded.
    pub async fn register_snapshot(
        &self,
        request: &RegisterSnapshotRequest,
    ) -> Result<SnapshotView, ClientError> {
        let call = Call::new(Method::POST, self.endpoint(&["snapshots"])?).json(request)?;
        self.json(&call).await
    }

    /// `GET /snapshots/{id}`.
    pub async fn snapshot(&self, id: &SnapshotId) -> Result<SnapshotView, ClientError> {
        let url = self.endpoint(&["snapshots", id.digest().as_str()])?;
        self.json(&Call::new(Method::GET, url)).await
    }

    /// `GET /projects`.
    pub async fn projects(&self) -> Result<Vec<ProjectView>, ClientError> {
        self.json(&Call::new(Method::GET, self.endpoint(&["projects"])?))
            .await
    }

    /// `PUT /projects/{name}` (admin): create the project or replace its
    /// policy.
    pub async fn put_project(
        &self,
        name: &str,
        policy: &ProjectPolicy,
    ) -> Result<ProjectView, ClientError> {
        let call = Call::new(Method::PUT, self.endpoint(&["projects", name])?).json(policy)?;
        self.json(&call).await
    }

    /// `POST /plan`: could the fleet run this, and where? Changes nothing.
    pub async fn plan(&self, request: &PlanRequest) -> Result<PlanResponse, ClientError> {
        let call = Call::new(Method::POST, self.endpoint(&["plan"])?).json(request)?;
        self.json(&call).await
    }

    /// `POST /jobs`: submit a job.
    ///
    /// `idempotency_key` is required (see [`new_idempotency_key`]). Because
    /// of it the request is retried after a transient failure, every time
    /// with the same key, so a submission whose answer was lost yields the
    /// job that was created and not a second one.
    pub async fn submit_job(
        &self,
        request: &SubmitJobRequest,
        idempotency_key: &str,
    ) -> Result<JobView, ClientError> {
        if idempotency_key.trim().is_empty() {
            return Err(ClientError::invalid(
                "submit_job needs a non-empty idempotency key",
            ));
        }
        let key = HeaderValue::from_str(idempotency_key).map_err(|_| {
            ClientError::invalid(
                "the idempotency key contains characters that cannot be sent in a header",
            )
        })?;
        let route = if request
            .build
            .as_ref()
            .is_some_and(|b| b.share || !b.imports.is_empty())
        {
            "distributed-jobs"
        } else if request.build.is_some() {
            "component-jobs"
        } else {
            "jobs"
        };
        let call = Call::new(Method::POST, self.endpoint(&[route])?)
            .header(HeaderName::from_static(IDEMPOTENCY_HEADER), key)
            .retry()
            .json(request)?;
        self.json(&call).await
    }

    /// `GET /jobs`.
    pub async fn jobs(&self, query: &ListJobsQuery) -> Result<Vec<JobView>, ClientError> {
        let call = Call::new(Method::GET, self.endpoint(&["jobs"])?).query(query)?;
        self.json(&call).await
    }

    /// `GET /jobs/{id}`: the job with its frozen specification.
    pub async fn job(&self, id: &JobId) -> Result<JobView, ClientError> {
        let url = self.endpoint(&["jobs", id.as_str()])?;
        self.json(&Call::new(Method::GET, url)).await
    }

    /// `GET /jobs/{id}/wait`: long poll until the job has an outcome (or an
    /// event newer than `after_event`), or the timeout passes.
    ///
    /// `timeout_ms` is clamped to the controller's limit of
    /// [`MAX_WAIT`]. The HTTP timeout is that wait plus the configured
    /// request timeout, so the answer to a full-length poll still arrives.
    /// A timeout is a normal answer with `timed_out` set and cancels
    /// nothing.
    ///
    /// After a transient failure the poll is repeated for the time that is
    /// left, so the call as a whole stays within the wait asked for.
    pub async fn wait_job(
        &self,
        id: &JobId,
        query: &WaitQuery,
    ) -> Result<WaitResponse, ClientError> {
        let max_ms = u64::try_from(MAX_WAIT.as_millis()).unwrap_or(u64::MAX);
        let requested_ms = query.timeout_ms.map(|ms| ms.min(max_ms));
        let wait = requested_ms.map_or(MAX_WAIT, Duration::from_millis);
        let started = Instant::now();
        let url = self.endpoint(&["jobs", id.as_str(), "wait"])?;
        let mut first = true;
        self.with_retries(true, || {
            let remaining = wait.saturating_sub(started.elapsed());
            let query = WaitQuery {
                // The first try sends what the caller asked for, absent or
                // not; a repeat only has the remaining time.
                timeout_ms: if first {
                    requested_ms
                } else {
                    Some(u64::try_from(remaining.as_millis()).unwrap_or(max_ms))
                },
                after_event: query.after_event,
            };
            first = false;
            let url = url.clone();
            async move {
                let call = Call::new(Method::GET, url)
                    .query(&query)?
                    .timeout(remaining.saturating_add(self.options().request_timeout));
                self.json_once(&call).await
            }
        })
        .await
    }

    /// `POST /jobs/{id}/cancel`: request cancellation. Idempotent on the
    /// controller, so it is retried. The returned view shows how far
    /// cleanup got; cancellation is complete only when the job is settled.
    pub async fn cancel_job(&self, id: &JobId) -> Result<JobView, ClientError> {
        let url = self.endpoint(&["jobs", id.as_str(), "cancel"])?;
        self.json(&Call::new(Method::POST, url).retry()).await
    }

    pub async fn cancel_session_job(
        &self,
        id: &JobId,
        guard: &bella_core::api::SessionCancellation,
    ) -> Result<JobView, ClientError> {
        let url = self.endpoint(&["jobs", id.as_str(), "cancel-session"])?;
        self.json(&Call::new(Method::POST, url).retry().json(guard)?)
            .await
    }

    /// `POST /jobs/{id}/unpin`: clear a queued job's machine pin.
    pub async fn unpin_job(
        &self,
        id: &JobId,
        request: &bella_core::api::UnpinJobRequest,
    ) -> Result<JobView, ClientError> {
        let url = self.endpoint(&["jobs", id.as_str(), "unpin"])?;
        self.json(&Call::new(Method::POST, url).retry().json(request)?)
            .await
    }

    /// `POST /queue/unpin`: clear every machine pin on queued jobs (admin).
    pub async fn unpin_queue(&self) -> Result<bella_core::api::UnpinQueueResponse, ClientError> {
        let url = self.endpoint(&["queue", "unpin"])?;
        self.json(&Call::new(Method::POST, url).retry()).await
    }

    /// `GET /jobs/{id}/logs`: one bounded page of log output. The text is
    /// untrusted output of the build.
    pub async fn job_logs(&self, id: &JobId, query: &LogQuery) -> Result<LogPage, ClientError> {
        let url = self.endpoint(&["jobs", id.as_str(), "logs"])?;
        self.json(&Call::new(Method::GET, url).query(query)?).await
    }

    /// `GET /jobs/{id}/evidence`: the lines of a failed job's output that
    /// look like errors. The text is untrusted output of the build.
    pub async fn job_evidence(&self, id: &JobId) -> Result<FailureEvidence, ClientError> {
        let url = self.endpoint(&["jobs", id.as_str(), "evidence"])?;
        self.json(&Call::new(Method::GET, url)).await
    }

    /// `GET /messages`: what threads were or will be told about their jobs,
    /// and what was noted for the owner (admin).
    pub async fn notices(&self, query: &ListMessagesQuery) -> Result<Vec<Notice>, ClientError> {
        let url = self.endpoint(&["messages"])?;
        self.json(&Call::new(Method::GET, url).query(query)?).await
    }

    /// `GET /notes/wanted` (developer): recent failures `model` has not
    /// explained.
    pub async fn wanted_notes(&self, model: &str) -> Result<Vec<WantedNote>, ClientError> {
        let query = WantedNotesQuery {
            model: model.into(),
        };
        let url = self.endpoint(&["notes", "wanted"])?;
        self.json(&Call::new(Method::GET, url).query(&query)?).await
    }

    /// `POST /jobs/{id}/notes` (developer). The controller keeps the first
    /// note of each model, so this is retried.
    pub async fn add_note(&self, id: &JobId, request: &NoteRequest) -> Result<(), ClientError> {
        let url = self.endpoint(&["jobs", id.as_str(), "notes"])?;
        let call = Call::new(Method::POST, url).retry().json(request)?;
        self.fetch(&call).await.map(drop)
    }

    /// `GET /notes` (admin): recorded explanations and what became of the
    /// work.
    pub async fn notes(&self, query: &ListNotesQuery) -> Result<Vec<FailureNote>, ClientError> {
        let url = self.endpoint(&["notes"])?;
        self.json(&Call::new(Method::GET, url).query(query)?).await
    }

    /// `GET /jobs/{id}/artifacts`.
    pub async fn job_artifacts(&self, id: &JobId) -> Result<Vec<ArtifactView>, ClientError> {
        let url = self.endpoint(&["jobs", id.as_str(), "artifacts"])?;
        self.json(&Call::new(Method::GET, url)).await
    }

    /// `GET /jobs/{id}/explain`: why the job is where it is.
    pub async fn explain_job(&self, id: &JobId) -> Result<ExplainResponse, ClientError> {
        let url = self.endpoint(&["jobs", id.as_str(), "explain"])?;
        self.json(&Call::new(Method::GET, url)).await
    }

    /// `GET /environments`.
    pub async fn environments(&self) -> Result<Vec<EnvironmentView>, ClientError> {
        self.json(&Call::new(Method::GET, self.endpoint(&["environments"])?))
            .await
    }

    /// `GET /environments/{id}`.
    pub async fn environment(&self, id: &EnvironmentId) -> Result<EnvironmentView, ClientError> {
        let url = self.endpoint(&["environments", id.as_str()])?;
        self.json(&Call::new(Method::GET, url)).await
    }

    /// `POST /environments/{id}/renew`: extend the lease within policy.
    /// Idempotent on the controller, so it is retried.
    pub async fn renew_environment(
        &self,
        id: &EnvironmentId,
    ) -> Result<EnvironmentView, ClientError> {
        let url = self.endpoint(&["environments", id.as_str(), "renew"])?;
        self.json(&Call::new(Method::POST, url).retry()).await
    }

    /// `POST /environments/{id}/finish`: ask for the environment to be torn
    /// down. Idempotent on the controller, so it is retried.
    pub async fn finish_environment(
        &self,
        id: &EnvironmentId,
    ) -> Result<EnvironmentView, ClientError> {
        let url = self.endpoint(&["environments", id.as_str(), "finish"])?;
        self.json(&Call::new(Method::POST, url).retry()).await
    }

    /// `GET /reports`: dependency, output and resource findings.
    pub async fn reports(&self) -> Result<bella_core::api::FleetReports, ClientError> {
        self.json(&Call::new(Method::GET, self.endpoint(&["reports"])?))
            .await
    }

    /// `GET /fleet`.
    pub async fn fleet(&self) -> Result<FleetOverview, ClientError> {
        self.json(&Call::new(Method::GET, self.endpoint(&["fleet"])?))
            .await
    }

    /// `GET /machines/{id}`.
    pub async fn machine(&self, id: &MachineId) -> Result<MachineView, ClientError> {
        let url = self.endpoint(&["machines", id.as_str()])?;
        self.json(&Call::new(Method::GET, url)).await
    }

    /// `PATCH /machines/{id}` (admin): rename, replace the policy, drain or
    /// retire. Sent once.
    pub async fn update_machine(
        &self,
        id: &MachineId,
        request: &UpdateMachineRequest,
    ) -> Result<MachineView, ClientError> {
        let url = self.endpoint(&["machines", id.as_str()])?;
        self.json(&Call::new(Method::PATCH, url).json(request)?)
            .await
    }

    /// `GET /reservations`: active external machine reservations.
    pub async fn reservations(
        &self,
        query: &ListReservationsQuery,
    ) -> Result<Vec<ExternalReservationView>, ClientError> {
        let url = self.endpoint(&["reservations"])?;
        self.json(&Call::new(Method::GET, url).query(query)?).await
    }

    /// `GET /reservations/{id}`.
    pub async fn reservation(
        &self,
        id: &ReservationId,
    ) -> Result<ExternalReservationView, ClientError> {
        let url = self.endpoint(&["reservations", id.as_str()])?;
        self.json(&Call::new(Method::GET, url)).await
    }

    /// `POST /machines/{id}/reservations`: reserve part or all of a machine for external work.
    pub async fn create_reservation(
        &self,
        machine: &MachineId,
        request: &CreateReservationRequest,
    ) -> Result<ExternalReservationView, ClientError> {
        let url = self.endpoint(&["machines", machine.as_str(), "reservations"])?;
        self.json(&Call::new(Method::POST, url).json(request)?)
            .await
    }

    /// `POST /reservations/{id}/renew`: extend an active external reservation.
    pub async fn renew_reservation(
        &self,
        id: &ReservationId,
        request: &RenewReservationRequest,
    ) -> Result<ExternalReservationView, ClientError> {
        let url = self.endpoint(&["reservations", id.as_str(), "renew"])?;
        self.json(&Call::new(Method::POST, url).retry().json(request)?)
            .await
    }

    /// `DELETE /reservations/{id}`: release an active external reservation early.
    pub async fn release_reservation(
        &self,
        id: &ReservationId,
    ) -> Result<ExternalReservationView, ClientError> {
        let url = self.endpoint(&["reservations", id.as_str()])?;
        self.json(&Call::new(Method::DELETE, url).retry()).await
    }

    /// `GET /queue`.
    pub async fn queue(&self) -> Result<QueueView, ClientError> {
        self.json(&Call::new(Method::GET, self.endpoint(&["queue"])?))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idempotency_keys_are_unique_header_safe_text() {
        let a = new_idempotency_key();
        let b = new_idempotency_key();
        assert_ne!(a, b);
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(HeaderValue::from_str(&a).is_ok());
    }

    #[test]
    fn the_idempotency_header_name_is_a_valid_static_header() {
        assert_eq!(
            HeaderName::from_static(IDEMPOTENCY_HEADER).as_str(),
            "idempotency-key"
        );
    }
}
