//! Which failures are explained when, and by whom.

use crate::answer;
use crate::config::Config;
use crate::model::{AskError, Model};
use crate::prompt::{self, Facts};
use bella_client::{Client, ClientError};
use bella_core::ErrorCode;
use bella_core::api::{FailureClass, NoteRequest, WantedNote};
use bella_core::ids::JobId;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

/// How often the controller is asked for new failures.
const POLL: Duration = Duration::from_secs(30);
/// Failures explained before the list is asked for again, so that a new one
/// does not wait for a long backlog.
const AT_A_TIME: u32 = 10;
/// How long a model that cannot be asked is left alone, at first and at
/// most.
const PAUSE: Duration = Duration::from_secs(60);
const LONGEST_PAUSE: Duration = Duration::from_secs(30 * 60);
/// Answers a model may give before it counts as having none.
const TRIES: u32 = 2;
/// Timeouts on one failure before the model counts as having no answer. The
/// first may only mean that the model was still loading.
const TIMEOUTS: u32 = 2;

/// Follows the fleet's failures and has every configured model explain
/// them, each at its own pace.
pub struct Advisor {
    client: Client,
    config: Config,
}

/// What one look at the open failures led to, for one model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pass {
    pub model: String,
    /// Explanations the controller accepted.
    pub noted: u32,
    /// Failures the model gave no acceptable answer to.
    pub unanswered: u32,
    /// LAN-only failures that were not shown to a model elsewhere.
    pub withheld: u32,
    /// Why the pass ended early.
    pub error: Option<String>,
}

/// The answer of one model to a made-up failure.
#[derive(Clone, Debug)]
pub struct Trial {
    pub model: String,
    pub took: Duration,
    /// The cause it named, or what was wrong with the answer.
    pub result: Result<String, String>,
}

enum End {
    Noted,
    Unanswered(String),
    /// Nothing is recorded; the failure is looked at again.
    Later(String),
}

/// What is remembered about a model between passes.
#[derive(Default)]
struct Memory {
    timeouts: HashMap<JobId, u32>,
    /// It has answered before, so a refusal is about the failure and not
    /// about how the model is set up.
    answered: bool,
}

impl Advisor {
    pub fn new(client: Client, config: Config) -> Self {
        Self { client, config }
    }

    /// Explain failures until the returned future is dropped.
    pub async fn run(self) {
        let advisor = Arc::new(self);
        let mut models = JoinSet::new();
        for index in 0..advisor.config.models.len() {
            let advisor = advisor.clone();
            models.spawn(async move { advisor.follow(&advisor.config.models[index]).await });
        }
        while models.join_next().await.is_some() {}
    }

    async fn follow(&self, model: &Model) {
        let mut memory = Memory::default();
        let mut pause = PAUSE;
        loop {
            let pass = self.pass(model, &mut memory, AT_A_TIME).await;
            match pass.error {
                None => {
                    pause = PAUSE;
                    tokio::time::sleep(POLL).await;
                }
                Some(error) => {
                    warn!(model = %model.name, %error, retry_in_secs = pause.as_secs(), "explaining paused");
                    tokio::time::sleep(pause).await;
                    pause = (pause * 2).min(LONGEST_PAUSE);
                }
            }
        }
    }

    /// Have every model explain what is open now.
    pub async fn once(self) -> Vec<Pass> {
        let advisor = Arc::new(self);
        let mut models = JoinSet::new();
        for index in 0..advisor.config.models.len() {
            let advisor = advisor.clone();
            models.spawn(async move {
                let model = &advisor.config.models[index];
                let pass = advisor.pass(model, &mut Memory::default(), u32::MAX).await;
                (index, pass)
            });
        }
        let mut passes = Vec::new();
        while let Some(pass) = models.join_next().await {
            passes.extend(pass);
        }
        passes.sort_by_key(|(index, _)| *index);
        passes.into_iter().map(|(_, pass)| pass).collect()
    }

    fn may_read(&self, model: &Model, failure: &WantedNote) -> bool {
        model.local
            || !failure.lan_only
            || self.config.cloud_projects.contains(&failure.project_name)
    }

    async fn pass(&self, model: &Model, memory: &mut Memory, at_most: u32) -> Pass {
        let mut pass = Pass {
            model: model.name.clone(),
            ..Pass::default()
        };
        let wanted = match self.client.wanted_notes(&model.name).await {
            Ok(wanted) => wanted,
            Err(error) => {
                pass.error = Some(format!("the controller did not list failures: {error}"));
                return pass;
            }
        };
        memory
            .timeouts
            .retain(|job, _| wanted.iter().any(|failure| failure.job_id == *job));
        for failure in &wanted {
            if !self.may_read(model, failure) {
                pass.withheld += 1;
                continue;
            }
            if pass.noted + pass.unanswered >= at_most {
                break;
            }
            let job = &failure.job_id;
            match self.explain(model, job, memory).await {
                Ok(End::Noted) => {
                    info!(job_id = %job, model = %model.name, "failure explained");
                    pass.noted += 1;
                }
                Ok(End::Unanswered(reason)) => {
                    info!(job_id = %job, model = %model.name, %reason, "no usable explanation");
                    pass.unanswered += 1;
                }
                Ok(End::Later(reason)) => {
                    pass.error = Some(reason);
                    break;
                }
                // The controller answered: it is only this job.
                Err(ClientError::Api(error)) => {
                    warn!(job_id = %job, model = %model.name, %error, "failure not explained");
                }
                Err(error) => {
                    pass.error = Some(format!("the controller cannot be reached: {error}"));
                    break;
                }
            }
        }
        debug!(?pass, "looked at open failures");
        pass
    }

    async fn explain(
        &self,
        model: &Model,
        job: &JobId,
        memory: &mut Memory,
    ) -> Result<End, ClientError> {
        let started = Instant::now();
        let view = self.client.job(job).await?;
        let evidence = self.client.job_evidence(job).await?;
        let note = |class, cause: &str| NoteRequest {
            model: model.name.clone(),
            class,
            cause: cause.into(),
            lines: Vec::new(),
            others: 0,
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).ok(),
        };
        if evidence.lines.is_empty() {
            let note = note(
                FailureClass::Unclear,
                "The step that failed printed nothing.",
            );
            self.client.add_note(job, &note).await?;
            return Ok(End::Noted);
        }
        let prompt = prompt::render(&Facts::of(&view, &evidence), &evidence.lines);
        let mut reason = String::new();
        for _ in 0..TRIES {
            let ask = if reason.is_empty() {
                prompt.clone()
            } else {
                prompt::again(&prompt, &reason)
            };
            let text = match model.ask(&self.config.guide, &ask).await {
                Ok(text) => text,
                Err(AskError::Unavailable(why)) => return Ok(End::Later(why)),
                Err(AskError::Refused(why)) if !memory.answered => {
                    return Ok(End::Later(why));
                }
                Err(AskError::Refused(why)) => {
                    reason = why;
                    break;
                }
                Err(AskError::TimedOut) => {
                    let count = memory.timeouts.entry(job.clone()).or_default();
                    *count += 1;
                    reason = format!("no answer within {} s", model.timeout.as_secs());
                    if *count < TIMEOUTS {
                        return Ok(End::Later(reason));
                    }
                    break;
                }
            };
            memory.answered = true;
            let Some(answer) = answer::parse(&text) else {
                reason = "it has no JSON object with `lines`, `class` and `cause`".into();
                continue;
            };
            let answer = NoteRequest {
                lines: answer.lines,
                others: answer.others,
                ..note(answer.class, &answer.cause)
            };
            match self.client.add_note(job, &answer).await {
                Ok(()) => return Ok(End::Noted),
                Err(ClientError::Api(error)) if error.code == ErrorCode::BadRequest => {
                    reason = error.message;
                }
                Err(error) => return Err(error),
            }
        }
        self.client
            .add_note(job, &note(FailureClass::NoAnswer, ""))
            .await?;
        Ok(End::Unanswered(reason))
    }
}

impl Config {
    /// Ask every model about a made-up failure, without a controller.
    pub async fn try_out(self) -> Vec<Trial> {
        let config = Arc::new(self);
        let (facts, lines) = prompt::example();
        let prompt: Arc<str> = prompt::render(&facts, &lines).into();
        let mut models = JoinSet::new();
        for index in 0..config.models.len() {
            let (config, prompt) = (config.clone(), prompt.clone());
            models.spawn(async move {
                let model = &config.models[index];
                let started = Instant::now();
                let answer = model.ask(&config.guide, &prompt).await;
                let trial = Trial {
                    model: model.name.clone(),
                    took: started.elapsed(),
                    result: judge(model, answer),
                };
                (index, trial)
            });
        }
        let mut trials = Vec::new();
        while let Some(trial) = models.join_next().await {
            trials.extend(trial);
        }
        trials.sort_by_key(|(index, _)| *index);
        trials.into_iter().map(|(_, trial)| trial).collect()
    }
}

fn judge(model: &Model, answer: Result<String, AskError>) -> Result<String, String> {
    let text = answer.map_err(|error| match error {
        AskError::Unavailable(why) | AskError::Refused(why) => why,
        AskError::TimedOut => format!("no answer within {} s", model.timeout.as_secs()),
    })?;
    let answer = answer::parse(&text)
        .ok_or("the answer has no JSON object with `lines`, `class` and `cause`")?;
    if answer.class != FailureClass::Compile
        || !answer.lines.contains(&prompt::EXAMPLE_LINE)
        || !answer.cause.contains(prompt::EXAMPLE_FILE)
    {
        return Err(format!(
            "the answer is wrong about a type error in {}: {}",
            prompt::EXAMPLE_FILE,
            answer.cause
        ));
    }
    Ok(answer.cause)
}
