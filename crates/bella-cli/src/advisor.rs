//! `bella advisor …`: language models that explain failed jobs, and how
//! their explanations compare with what fixed the jobs.

use crate::cli::{AdvisorCmd, AdvisorReportArgs, AdvisorRunArgs};
use crate::ctx::Ctx;
#[cfg(feature = "advisor")]
use crate::ctx::{runtime, shutdown_signal};
#[cfg(feature = "advisor")]
use crate::error::CliError;
use crate::error::{CliResult, Exit, wire_name};
use crate::output::utc;
#[cfg(feature = "advisor")]
use bella_advisor::{Advisor, Config};
use bella_core::api::{FailureClass, FailureNote, ListNotesQuery, NoteVerdict};
#[cfg(feature = "advisor")]
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;

pub fn advisor(ctx: &Ctx, command: &AdvisorCmd) -> CliResult<Exit> {
    match command {
        AdvisorCmd::Run(args) => run(ctx, args),
        AdvisorCmd::Check(args) => check(ctx, &args.config),
        AdvisorCmd::Report(args) => report(ctx, args),
    }
}

#[cfg(feature = "advisor")]
fn load(ctx: &Ctx, path: &Path) -> CliResult<Config> {
    let config = Config::load(path).map_err(|error| CliError::local(error.to_string()))?;
    for line in config.summary() {
        ctx.out.note(line);
    }
    Ok(config)
}

#[cfg(feature = "advisor")]
fn run(ctx: &Ctx, args: &AdvisorRunArgs) -> CliResult<Exit> {
    let advisor = Advisor::new(ctx.client()?, load(ctx, &args.config)?);
    if !args.once {
        ctx.out
            .note("explaining failed jobs; `bella advisor report` shows the results");
        runtime()?.block_on(async {
            tokio::select! {
                () = advisor.run() => {}
                () = shutdown_signal() => {}
            }
        });
        return Ok(Exit::Success);
    }
    let passes = runtime()?.block_on(async {
        tokio::select! {
            passes = advisor.once() => Some(passes),
            () = shutdown_signal() => None,
        }
    });
    let Some(passes) = passes else {
        return Ok(Exit::Interrupted);
    };
    let value: Vec<_> = passes
        .iter()
        .map(|pass| {
            json!({
                "model": pass.model,
                "noted": pass.noted,
                "unanswered": pass.unanswered,
                "withheld": pass.withheld,
                "error": pass.error,
            })
        })
        .collect();
    ctx.out.emit(&value, || {
        let lines: Vec<String> = passes
            .iter()
            .map(|pass| {
                let mut line = format!(
                    "{}: {} explained, {} without a usable answer",
                    pass.model, pass.noted, pass.unanswered
                );
                if pass.withheld > 0 {
                    line.push_str(&format!(", {} LAN-only not shown to it", pass.withheld));
                }
                if let Some(error) = &pass.error {
                    line.push_str(&format!("; stopped: {error}"));
                }
                line
            })
            .collect();
        lines.join("\n")
    });
    let stopped = passes.iter().any(|pass| pass.error.is_some());
    Ok(if stopped { Exit::Usage } else { Exit::Success })
}

#[cfg(feature = "advisor")]
fn check(ctx: &Ctx, path: &Path) -> CliResult<Exit> {
    let config = load(ctx, path)?;
    let trials = runtime()?.block_on(config.try_out());
    let value: Vec<_> = trials
        .iter()
        .map(|trial| {
            json!({
                "model": trial.model,
                "ok": trial.result.is_ok(),
                "took_ms": u64::try_from(trial.took.as_millis()).unwrap_or(u64::MAX),
                "message": trial.result.as_ref().unwrap_or_else(|error| error),
            })
        })
        .collect();
    ctx.out.emit(&value, || {
        let lines: Vec<String> = trials
            .iter()
            .map(|trial| {
                let (state, message) = match &trial.result {
                    Ok(cause) => ("works", cause),
                    Err(error) => ("FAILED", error),
                };
                format!(
                    "{}: {state} after {:.1} s: {message}",
                    trial.model,
                    trial.took.as_secs_f64()
                )
            })
            .collect();
        lines.join("\n")
    });
    let failed = trials.iter().any(|trial| trial.result.is_err());
    Ok(if failed { Exit::Usage } else { Exit::Success })
}

#[cfg(not(feature = "advisor"))]
fn run(_ctx: &Ctx, _args: &AdvisorRunArgs) -> CliResult<Exit> {
    Err(crate::error::CliError::local(
        "this slim `bella` build does not include the LLM advisor (`bella advisor report` still works)",
    ))
}

#[cfg(not(feature = "advisor"))]
fn check(_ctx: &Ctx, _path: &Path) -> CliResult<Exit> {
    Err(crate::error::CliError::local(
        "this slim `bella` build does not include the LLM advisor",
    ))
}

fn report(ctx: &Ctx, args: &AdvisorReportArgs) -> CliResult<Exit> {
    let notes = ctx.blocking()?.notes(&ListNotesQuery {
        limit: Some(args.limit),
    })?;
    ctx.out.emit(&notes, || {
        if notes.is_empty() {
            return "No explanations recorded.".into();
        }
        let mut lines = vec![
            "Agents do not see these explanations.".to_string(),
            String::new(),
        ];
        lines.extend(totals(&notes));
        lines.extend(notes.iter().map(describe));
        lines.join("\n")
    });
    Ok(Exit::Success)
}

/// One line per model.
fn totals(notes: &[FailureNote]) -> Vec<String> {
    let mut models: BTreeMap<&str, Vec<&FailureNote>> = BTreeMap::new();
    for note in notes {
        models.entry(&note.model).or_default().push(note);
    }
    models
        .into_iter()
        .map(|(model, notes)| {
            let class = |class| notes.iter().filter(|note| note.class == class).count();
            let verdict = |verdict| {
                notes
                    .iter()
                    .filter(|note| note.fix.as_ref().is_some_and(|fix| fix.verdict == verdict))
                    .count()
            };
            let mut took: Vec<u64> = notes.iter().filter_map(|note| note.elapsed_ms).collect();
            took.sort_unstable();
            let median = took.get(took.len() / 2).copied().unwrap_or(0);
            format!(
                "{model}: {} failures, {} unclear, {} without a usable answer, median {:.1} s\n  \
                 passed later: {} after a change to a file it named, {} after changes to other \
                 files, {} where it named no file, {} without any change",
                notes.len(),
                class(FailureClass::Unclear),
                class(FailureClass::NoAnswer),
                median as f64 / 1000.0,
                verdict(NoteVerdict::NamedTheFix),
                verdict(NoteVerdict::NamedOtherFiles),
                verdict(NoteVerdict::NamedNoFile),
                verdict(NoteVerdict::PassedUnchanged),
            )
        })
        .collect()
}

fn describe(note: &FailureNote) -> String {
    let lines: Vec<String> = note.lines.iter().map(u64::to_string).collect();
    let mut text = format!(
        "\n{}  {}  {} {}  {}: {}",
        utc(note.at),
        note.job_id,
        note.project_name,
        note.recipe,
        note.model,
        wire_name(&note.class)
    );
    if !note.cause.is_empty() {
        text.push_str(&format!("\n  {}", note.cause));
    }
    if !lines.is_empty() {
        text.push_str(&format!("\n  lines {}", lines.join(", ")));
    }
    if let Some(fix) = &note.fix {
        text.push_str(&match fix.verdict {
            NoteVerdict::PassedUnchanged => {
                format!("\n  passed without any change in {}", fix.job_id)
            }
            _ => format!(
                "\n  passed in {} after {} changed files{}",
                fix.job_id,
                fix.changed,
                if fix.named.is_empty() {
                    ", none of them named here".to_string()
                } else {
                    format!(", among them {}", fix.named.join(", "))
                }
            ),
        });
    }
    text
}
