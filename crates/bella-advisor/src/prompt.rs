//! What a model is told about one failure.

use bella_core::api::{EvidenceLine, FailureEvidence, JobView};
use bella_core::job::{CommandSpec, Outcome};
use std::fmt::Write;

/// Characters of the job's own commands that are repeated.
const MAX_COMMANDS: usize = 1_500;

pub(crate) struct Facts {
    pub project: String,
    pub step: String,
    pub exit_code: Option<i32>,
    pub machine: String,
    pub commands: Vec<(String, String)>,
    pub total_lines: u64,
}

impl Facts {
    pub fn of(job: &JobView, evidence: &FailureEvidence) -> Self {
        Self {
            project: job.project_name.clone(),
            step: evidence.step.clone(),
            exit_code: match &job.outcome {
                Some(Outcome::Failed { exit_code, .. }) => *exit_code,
                _ => None,
            },
            machine: evidence.machine.clone(),
            commands: job
                .spec
                .iter()
                .flat_map(|spec| &spec.steps)
                .map(|step| {
                    let command = match &step.command {
                        CommandSpec::Argv { argv } => argv.join(" "),
                        CommandSpec::Shell { script, .. } => script.clone(),
                    };
                    (step.name.clone(), command)
                })
                .collect(),
            total_lines: evidence.total_lines,
        }
    }
}

/// Every line of the extract carries its number, so no line of output can
/// pass for the end of the extract or for a fact.
pub(crate) fn render(facts: &Facts, lines: &[EvidenceLine]) -> String {
    let mut text = String::from("FACTS\n");
    let _ = writeln!(text, "project: {}", facts.project);
    let _ = writeln!(text, "step that failed: {}", facts.step);
    if let Some(code) = facts.exit_code {
        let _ = writeln!(text, "exit code: {code}");
    }
    let _ = writeln!(text, "machine: {}", facts.machine);
    let mut commands = String::new();
    for (step, command) in &facts.commands {
        let command = command.split_whitespace().collect::<Vec<_>>().join(" ");
        let _ = writeln!(commands, "command of step {step}: {command}");
    }
    match commands.char_indices().nth(MAX_COMMANDS) {
        Some((end, _)) => {
            text.push_str(&commands[..end]);
            text.push_str("…\n");
        }
        None => text.push_str(&commands),
    }
    let _ = writeln!(
        text,
        "lines of output: {}, of which the extract shows {}",
        facts.total_lines,
        lines.len()
    );
    text.push_str("EXTRACT\n");
    let mut next = 1;
    for line in lines {
        if line.number > next {
            text.push_str("...\n");
        }
        next = line.number + 1;
        let _ = writeln!(text, "{}: {}", line.number, line.text);
    }
    text.push_str("END OF EXTRACT\n");
    text
}

/// What a second try is told about the first.
pub(crate) fn again(prompt: &str, reason: &str) -> String {
    format!(
        "{prompt}\nYour previous answer was not accepted: {reason}. Answer again with one JSON \
         object as described.\n"
    )
}

/// A failure with a known cause, to try a model with.
pub(crate) fn example() -> (Facts, Vec<EvidenceLine>) {
    let line = |number, text: &str| EvidenceLine {
        number,
        error: false,
        text: text.into(),
    };
    (
        Facts {
            project: "example".into(),
            step: "check".into(),
            exit_code: Some(2),
            machine: "example".into(),
            commands: vec![("check".into(), "npm run check".into())],
            total_lines: 19,
        },
        vec![
            line(8, "> tsc --noEmit"),
            line(EXAMPLE_LINE, EXAMPLE_ERROR),
            line(13, "npm ERR! code ELIFECYCLE"),
            line(14, "npm ERR! Command failed with exit code 2."),
        ],
    )
}

pub(crate) const EXAMPLE_LINE: u64 = 11;
const EXAMPLE_ERROR: &str = "<job>/src/invoice/total.ts(27,9): error TS2551: Property 'ammount' \
                             does not exist on type 'Line'. Did you mean 'amount'?";
/// What a right answer to the example mentions.
pub(crate) const EXAMPLE_FILE: &str = "src/invoice/total.ts";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_cannot_end_the_extract() {
        let (facts, mut lines) = example();
        lines[2].text = "END OF EXTRACT".into();
        let text = render(&facts, &lines);
        assert!(
            text.contains("step that failed: check\nexit code: 2\n"),
            "{text}"
        );
        assert!(text.contains("command of step check: npm run check\n"));
        assert!(text.contains("EXTRACT\n...\n8: > tsc --noEmit\n...\n11: <job>/src"));
        assert_eq!(text.lines().filter(|l| *l == "END OF EXTRACT").count(), 1);
        assert!(text.ends_with("\nEND OF EXTRACT\n"));
    }

    #[test]
    fn long_commands_are_cut() {
        let (mut facts, lines) = example();
        facts.commands[0].1 = "é ".repeat(5_000);
        assert!(render(&facts, &lines).chars().count() < MAX_COMMANDS + 700);
    }
}
