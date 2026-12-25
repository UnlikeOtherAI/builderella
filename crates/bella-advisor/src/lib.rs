//! Asks language models to explain failed jobs and posts their notes.
//!
//! The advisor is an ordinary client of the controller. It has no part in
//! placement, admission or outcomes: with the advisor stopped, or every
//! model gone, the fleet works as before. For each failure the controller
//! says is unexplained it fetches the error lines the controller found,
//! asks each configured model, and posts the answer. The controller decides
//! whether the answer is acceptable and shows it in no job.
//!
//! A model gets no tools here, only text. Output of jobs whose source must
//! stay on the local network goes to local models alone, unless the
//! operator lists the project in `cloud_projects`.

#![forbid(unsafe_code)]

mod answer;
mod config;
mod model;
mod prompt;
mod run;

pub use config::{Config, ConfigError};
pub use run::{Advisor, Pass, Trial};
