//! Models' explanations of failed jobs: which failures want one, which
//! explanations are accepted, and how each compares with what later made
//! the same work pass.
//!
//! A model read untrusted output, so its note is untrusted too. It is
//! accepted only when the lines it cites were shown to it and every file it
//! names appears in them or in the job. No job view shows a note.

use crate::db::{
    Ctx, all_rows, clamp_int, count, digest, enum_text, enumeration, exec, id, int, json, ms,
    opt_json, opt_row, opt_text, opt_uint, text, time, to_json, uint, uint32,
};
use crate::failures::{self, Work};
use crate::{Ledger, LedgerError, Result, jobs};
use bella_core::api::{
    FailureClass, FailureNote, JobView, MAX_CAUSE_CHARS, MAX_NOTE_LINES, NoteFix, NoteRequest,
    NoteVerdict, WantedNote,
};
use bella_core::ids::{Digest, JobId, PrincipalId};
use bella_core::job::{CommandSpec, JobSpec, Outcome};
use bella_core::snapshot::{Entry, Manifest};
use rusqlite::params;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

/// A failure older than this no longer wants an explanation.
const WANTED_FOR: Duration = Duration::from_secs(24 * 60 * 60);
/// How long after a failure a pass of the same work may count as its fix.
const COMPARED_FOR: Duration = Duration::from_secs(3 * 24 * 60 * 60);
/// Failures looked at for one answer about what is wanted. More than a busy
/// day has: those a model may not read stay on its list.
const LOOKED_AT: u32 = 500;
const MAX_MODEL_CHARS: usize = 64;
/// File names kept with one note, and named files listed with its fix.
const MAX_NAMES: usize = 48;
const MAX_NAMED: usize = 10;
/// Later passes compared with one note at a time.
const PASSES: i64 = 5;
/// Longer endings than this are members of a class, not extensions.
const MAX_EXTENSION: usize = 5;
/// Names a model may know without having read them: how Bella runs jobs is
/// part of its instructions.
const KNOWN: &[&str] = &["node_modules", "builderella.toml"];

/// A pass that has not been compared with a note yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteComparison {
    note: u64,
    pass: JobId,
    pass_seq: u64,
    /// Manifests of the source that failed and the source that passed.
    pub failed: Digest,
    pub passed: Digest,
    pub names: Vec<String>,
}

fn before(c: &Ctx<'_>, age: Duration) -> i64 {
    ms(c.now).saturating_sub(i64::try_from(age.as_millis()).unwrap_or(i64::MAX))
}

/// Words of a text without the punctuation around them. `:` separates, so
/// that `src/a.ts:12` gives the file by itself.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || "()[]{}<>,;:'\"`=|*".contains(c))
        .map(|word| word.trim_matches(['.', '?', '!', '…', '"', '“', '”', '‘', '’', '-']))
        .filter(|word| !word.is_empty())
}

/// A word that only makes sense if it is exactly right: a path, a file or
/// an identifier. Numbers and prose are not names.
fn is_name(word: &str) -> bool {
    word.len() > 3
        && word.chars().any(char::is_alphabetic)
        && (word.contains(['/', '\\', '_', '@', '$']) || has_inner_dot(word))
}

fn has_inner_dot(word: &str) -> bool {
    word.as_bytes()
        .windows(3)
        .any(|w| w[1] == b'.' && w[0].is_ascii_alphanumeric() && w[2].is_ascii_alphanumeric())
}

/// Forward slashes, without the directory every job has of its own.
fn plain(text: &str) -> String {
    text.replace('\\', "/").replace("<job>/", "")
}

/// Whether a name was read somewhere. `a/b.c` also counts when both parts
/// were: a model may join a directory and a file it saw apart, or write
/// `width/height` for two names. So does `CartTest.addsUp`, which some test
/// tools print as `CartTest > addsUp`; a file's extension is too short for it.
fn was_read(name: &str, known: &str) -> bool {
    let name = plain(name);
    let name = name.trim_start_matches("./").trim_start_matches('/');
    KNOWN.contains(&name)
        || known.contains(name)
        || name.contains('/') && name.split('/').all(|part| known.contains(part))
        || name.rsplit_once('.').is_some_and(|(of, member)| {
            member.len() > MAX_EXTENSION && known.contains(of) && known.contains(member)
        })
}

/// Names in `text` that can be files of the source.
fn file_names(text: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for word in words(&plain(text)) {
        let name = word.trim_start_matches("./").trim_start_matches('/');
        if is_name(name)
            && (name.contains('/') || has_inner_dot(name))
            && !names.iter().any(|n| n == name)
        {
            names.push(name.to_string());
        }
    }
    names
}

fn command_text(spec: &JobSpec) -> String {
    let mut text = spec.recipe.clone();
    for step in &spec.steps {
        text.push('\n');
        text.push_str(&step.name);
        text.push(' ');
        match &step.command {
            CommandSpec::Argv { argv } => text.push_str(&argv.join(" ")),
            CommandSpec::Shell { script, .. } => text.push_str(script),
        }
    }
    text
}

/// The cause as it is stored: one line without markup.
fn tidy(cause: &str) -> String {
    cause
        .replace('`', "'")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Check a note against what the model was shown. `shown` holds the quoted
/// lines by number.
fn accept(
    request: &NoteRequest,
    cause: &str,
    shown: &BTreeMap<u64, String>,
    job: &str,
) -> Result<(), String> {
    let model = &request.model;
    if model.is_empty()
        || model.len() > MAX_MODEL_CHARS
        || !model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:/".contains(&b))
    {
        return Err(format!(
            "the model name must be 1 to {MAX_MODEL_CHARS} letters, digits or any of `-_.:/`"
        ));
    }
    if request.class == FailureClass::Other {
        return Err("the class is not one of the known classes".into());
    }
    if cause.is_empty() {
        return Err("the cause is empty".into());
    }
    if cause.chars().count() > MAX_CAUSE_CHARS {
        return Err(format!(
            "the cause is longer than {MAX_CAUSE_CHARS} characters"
        ));
    }
    if cause.chars().any(char::is_control) {
        return Err("the cause contains control characters".into());
    }
    if cause.contains("://") {
        return Err("the cause contains a link".into());
    }
    if request.lines.len() > MAX_NOTE_LINES {
        return Err(format!("more than {MAX_NOTE_LINES} lines are cited"));
    }
    if request.lines.is_empty() && request.class != FailureClass::Unclear {
        return Err("no line is cited".into());
    }
    if let Some(line) = request.lines.iter().find(|line| !shown.contains_key(*line)) {
        return Err(format!("line {line} is not in the extract"));
    }
    let mut known = String::from(job);
    for text in shown.values() {
        known.push('\n');
        known.push_str(text);
    }
    let known = plain(&known);
    match words(cause).find(|word| is_name(word) && !was_read(word, &known)) {
        Some(name) => Err(format!(
            "`{name}` appears neither in the extract nor in the job's commands"
        )),
        None => Ok(()),
    }
}

fn files(manifest: &Manifest) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    for root in &manifest.roots {
        for entry in &root.entries {
            let path = match root.mount.as_str() {
                "." => entry.path().to_string(),
                mount => format!("{mount}/{}", entry.path()),
            };
            let content = match entry {
                Entry::File {
                    digest, executable, ..
                } => format!("{digest}{executable}"),
                Entry::Symlink { target, .. } => format!("-> {target}"),
                Entry::Dir { .. } => continue,
            };
            files.insert(path, content);
        }
    }
    files
}

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Compare a note's names with the difference between the source that
/// failed and the source that passed. Returns the verdict, how many files
/// differ, and which of them the note names.
pub fn compare(
    failed: &Manifest,
    passed: &Manifest,
    names: &[String],
) -> (NoteVerdict, u32, Vec<String>) {
    let (failed, passed) = (files(failed), files(passed));
    let all: BTreeSet<&String> = failed.keys().chain(passed.keys()).collect();
    let changed: BTreeSet<&String> = all
        .iter()
        .copied()
        .filter(|path| failed.get(*path) != passed.get(*path))
        .collect();
    if changed.is_empty() {
        return (NoteVerdict::PassedUnchanged, 0, Vec::new());
    }
    let mut same_base: HashMap<&str, u32> = HashMap::new();
    for path in &all {
        *same_base.entry(base_name(path)).or_default() += 1;
    }
    let names_path = |path: &str| {
        names.iter().any(|name| {
            if name.contains('/') {
                path == name
                    || path
                        .strip_suffix(name.as_str())
                        .is_some_and(|p| p.ends_with('/'))
                    || name.strip_suffix(path).is_some_and(|p| p.ends_with('/'))
            } else {
                // `index.ts` says nothing when there are forty of them.
                base_name(path) == name && same_base.get(name.as_str()) == Some(&1)
            }
        })
    };
    let count = u32::try_from(changed.len()).unwrap_or(u32::MAX);
    let named: Vec<String> = changed
        .iter()
        .filter(|path| names_path(path))
        .take(MAX_NAMED)
        .map(|path| path.to_string())
        .collect();
    let verdict = if !named.is_empty() {
        NoteVerdict::NamedTheFix
    } else if all.iter().any(|path| names_path(path)) {
        NoteVerdict::NamedOtherFiles
    } else {
        NoteVerdict::NamedNoFile
    };
    (verdict, count, named)
}

fn failed_by_itself(job: &JobView) -> bool {
    matches!(job.outcome, Some(Outcome::Failed { .. })) && failures::failed(job)
}

impl Ledger {
    /// Recent failures `model` has not explained, newest first. Work that
    /// was stopped explains itself, and a failure that repeats an earlier
    /// one adds nothing.
    pub fn wanted_notes(&self, model: &str) -> Result<Vec<WantedNote>> {
        self.read(|c| {
            let since = before(c, WANTED_FOR);
            let recent = all_rows(
                c.conn,
                "SELECT f.job_id, p.name, j.spec, f.project_id, f.finished_seq
                 FROM job_failures f JOIN jobs j ON j.id = f.job_id
                 JOIN projects p ON p.id = f.project_id
                 WHERE f.finished_at >= ?1 AND f.step IS NOT NULL
                   AND json_extract(j.outcome, '$.type') = 'failed'
                   AND NOT EXISTS (SELECT 1 FROM failure_notes n
                                   WHERE n.job_id = f.job_id AND n.model = ?2)
                 ORDER BY f.finished_seq DESC LIMIT ?3",
                params![since, model, LOOKED_AT],
                |row| {
                    Ok((
                        id::<JobId, _>(row, 0)?,
                        text(row, 1)?,
                        json::<JobSpec, _>(row, 2)?,
                        text(row, 3)?,
                        uint(row, 4)?,
                    ))
                },
            )?;
            let mut wanted = Vec::new();
            for (job_id, project_name, spec, project, seq) in recent {
                let Some(found) = failures::stored(c, &job_id)? else {
                    continue;
                };
                let earlier = failures::matches(
                    c,
                    &project,
                    &Work::of(&spec)?,
                    &found.signatures,
                    seq,
                    failures::oldest_compared(c),
                )?;
                let mut covered = false;
                for one in &earlier {
                    covered |= ms(one.finished_at) >= since || noted(c, &one.job, model)?;
                }
                if covered {
                    continue;
                }
                wanted.push(WantedNote {
                    job_id,
                    project_name,
                    lan_only: spec.source_lan_only,
                });
            }
            Ok(wanted)
        })
    }

    /// Keep a model's explanation of a failed job. Fails with
    /// [`LedgerError::Invalid`], saying why, when the job's output does not
    /// support it. A second note by the same model changes nothing.
    pub fn add_note(
        &self,
        principal: &PrincipalId,
        job: &JobId,
        request: &NoteRequest,
    ) -> Result<()> {
        let view = self.read(|c| jobs::view(c, job, true))?;
        if !failed_by_itself(&view) {
            return Err(LedgerError::InvalidState(format!(
                "job {job} has no failure of its own to explain"
            )));
        }
        let evidence = self.failure_evidence(job)?;
        let shown: BTreeMap<u64, String> = evidence
            .lines
            .into_iter()
            .map(|line| (line.number, line.text))
            .collect();
        let cause = tidy(&request.cause);
        let (cause, lines) = if request.class == FailureClass::NoAnswer {
            (String::new(), Vec::new())
        } else {
            let mut known = view.spec.as_ref().map(command_text).unwrap_or_default();
            known.push('\n');
            known.push_str(&evidence.machine);
            accept(request, &cause, &shown, &known).map_err(LedgerError::Invalid)?;
            (cause, request.lines.clone())
        };
        let mut names = file_names(&cause);
        for line in &lines {
            for name in shown.get(line).map(|t| file_names(t)).unwrap_or_default() {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        names.truncate(MAX_NAMES);
        self.write(|c| {
            if failures::stored(c, job)?.is_none() {
                return Err(LedgerError::InvalidState(format!(
                    "the output of job {job} has not been searched yet; try again shortly"
                )));
            }
            exec(
                c.conn,
                "INSERT INTO failure_notes
                     (job_id, model, principal_id, at, class, cause, lines, others,
                      elapsed_ms, names)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT (job_id, model) DO NOTHING",
                params![
                    job.as_str(),
                    request.model,
                    principal.as_str(),
                    ms(c.now),
                    enum_text(&request.class)?,
                    cause,
                    to_json(&lines)?,
                    request.others,
                    request.elapsed_ms.map(clamp_int),
                    to_json(&names)?
                ],
            )?;
            Ok(())
        })
    }

    /// Recorded notes, newest first.
    pub fn notes(&self, limit: u32) -> Result<Vec<FailureNote>> {
        self.read(|c| {
            all_rows(
                c.conn,
                "SELECT n.job_id, p.name, j.recipe, n.at, n.model, n.class, n.cause, n.lines,
                        n.others, n.elapsed_ms, n.fix
                 FROM failure_notes n JOIN jobs j ON j.id = n.job_id
                 JOIN projects p ON p.id = j.project_id
                 ORDER BY n.id DESC LIMIT ?1",
                params![limit],
                |row| {
                    Ok(FailureNote {
                        job_id: id(row, 0)?,
                        project_name: text(row, 1)?,
                        recipe: text(row, 2)?,
                        at: time(row, 3)?,
                        model: text(row, 4)?,
                        class: enumeration(row, 5)?,
                        cause: text(row, 6)?,
                        lines: json(row, 7)?,
                        others: uint32(row, 8)?,
                        elapsed_ms: opt_uint(row, 9)?,
                        fix: opt_json(row, 10)?,
                    })
                },
            )
        })
    }

    /// Cheap check for whether any recent comparable failure notes exist.
    pub fn has_open_failure_notes(&self) -> Result<bool> {
        self.read_single(|c| {
            Ok(opt_row(
                c.conn,
                "SELECT 1
                 FROM failure_notes n JOIN job_failures f ON f.job_id = n.job_id
                 WHERE f.finished_at >= ?1 AND n.class <> ?2
                 LIMIT 1",
                params![before(c, COMPARED_FOR), enum_text(&FailureClass::NoAnswer)?],
                |_| Ok(()),
            )?
            .is_some())
        })
    }

    /// Passes of noted work that nobody has compared with the note yet.
    /// Each stays listed until [`Ledger::record_comparison`] is called.
    pub fn notes_to_compare(&self) -> Result<Vec<NoteComparison>> {
        self.read(|c| {
            struct Open {
                note: u64,
                names: Vec<String>,
                after: u64,
                manifest: Digest,
                project: String,
                recipe: String,
                steps: Option<String>,
                session: Option<String>,
            }
            let open = all_rows(
                c.conn,
                "SELECT n.id, n.names, MAX(n.compared_through, f.finished_seq),
                        s.manifest_digest, f.project_id, j.recipe,
                        CASE WHEN f.work_key = j.recipe THEN NULL
                             ELSE json_extract(j.spec, '$.steps') END,
                        j.session_id
                 FROM failure_notes n JOIN job_failures f ON f.job_id = n.job_id
                 JOIN jobs j ON j.id = n.job_id JOIN snapshots s ON s.id = j.snapshot_id
                 WHERE f.finished_at >= ?1 AND n.class <> ?2",
                params![before(c, COMPARED_FOR), enum_text(&FailureClass::NoAnswer)?],
                |row| {
                    Ok(Open {
                        note: uint(row, 0)?,
                        names: json(row, 1)?,
                        after: uint(row, 2)?,
                        manifest: digest(row, 3)?,
                        project: text(row, 4)?,
                        recipe: text(row, 5)?,
                        steps: opt_text(row, 6)?,
                        session: opt_text(row, 7)?,
                    })
                },
            )?;
            let mut found = Vec::new();
            for note in open {
                // Another thread's source differs in more than the fix.
                let passes = all_rows(
                    c.conn,
                    "SELECT j.id, j.finished_seq, s.manifest_digest
                     FROM jobs j JOIN snapshots s ON s.id = j.snapshot_id
                     WHERE j.project_id = ?1 AND j.recipe = ?2 AND j.phase = 'finished'
                       AND j.finished_seq > ?3 AND j.outcome = ?4
                       AND (?5 IS NULL OR json_extract(j.spec, '$.steps') = ?5)
                       AND (?6 IS NULL OR j.session_id IS NULL OR j.session_id = ?6)
                     ORDER BY j.finished_seq LIMIT ?7",
                    params![
                        note.project,
                        note.recipe,
                        int(note.after)?,
                        to_json(&Outcome::Succeeded)?,
                        note.steps,
                        note.session,
                        PASSES
                    ],
                    |row| Ok((id::<JobId, _>(row, 0)?, uint(row, 1)?, digest(row, 2)?)),
                )?;
                for (pass, pass_seq, passed) in passes {
                    found.push(NoteComparison {
                        note: note.note,
                        pass,
                        pass_seq,
                        failed: note.manifest.clone(),
                        passed,
                        names: note.names.clone(),
                    });
                }
            }
            Ok(found)
        })
    }

    /// Keep the outcome of [`compare`] if this pass is closer to the source
    /// that failed than every earlier one. `None` when the sources can no
    /// longer be read.
    pub fn record_comparison(
        &self,
        of: &NoteComparison,
        result: Option<(NoteVerdict, u32, Vec<String>)>,
    ) -> Result<()> {
        self.write(|c| {
            if let Some((verdict, changed, named)) = result {
                exec(
                    c.conn,
                    "UPDATE failure_notes SET fix = ?2
                     WHERE id = ?1
                       AND (fix IS NULL OR json_extract(fix, '$.changed') > ?3)",
                    params![
                        clamp_int(of.note),
                        to_json(&NoteFix {
                            job_id: of.pass.clone(),
                            verdict,
                            changed,
                            named,
                        })?,
                        changed
                    ],
                )?;
            }
            exec(
                c.conn,
                "UPDATE failure_notes SET compared_through = MAX(compared_through, ?2)
                 WHERE id = ?1",
                params![clamp_int(of.note), int(of.pass_seq)?],
            )?;
            Ok(())
        })
    }
}

fn noted(c: &Ctx<'_>, job: &JobId, model: &str) -> Result<bool> {
    Ok(count(
        c.conn,
        "SELECT COUNT(*) FROM failure_notes WHERE job_id = ?1 AND model = ?2",
        params![job.as_str(), model],
    )? > 0)
}

/// Manifests that must outlive their jobs, because a later pass is still to
/// be compared with them. The files they list need not.
pub(crate) fn manifests(c: &Ctx<'_>) -> Result<Vec<Digest>> {
    all_rows(
        c.conn,
        "SELECT DISTINCT s.manifest_digest
         FROM failure_notes n JOIN job_failures f ON f.job_id = n.job_id
         JOIN snapshots s ON s.id = f.snapshot_id
         WHERE f.finished_at >= ?1",
        params![before(c, COMPARED_FOR)],
        |row| digest(row, 0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(class: FailureClass, lines: &[u64]) -> NoteRequest {
        NoteRequest {
            model: "small".into(),
            class,
            cause: String::new(),
            lines: lines.to_vec(),
            others: 0,
            elapsed_ms: None,
        }
    }

    fn judge(cause: &str) -> Result<(), String> {
        let shown = BTreeMap::from([
            (
                4,
                "<job>\\src\\cart.ts(18,7): error TS2322: Type 'string'".to_string(),
            ),
            (
                9,
                "Cannot find module '@scope/pkg' from lib/index.ts".to_string(),
            ),
            (
                12,
                "CartTest > addsUpTotals FAILED, see cart.ts".to_string(),
            ),
        ]);
        accept(
            &request(FailureClass::Compile, &[4]),
            &tidy(cause),
            &shown,
            "check\nbuild node scripts/build.mjs",
        )
    }

    #[test]
    fn names_must_have_been_read() {
        for fine in [
            "src/cart.ts(18,7) assigns a string (TS2322).",
            "In `src/cart.ts:18`, a string is assigned, e.g. twice; line 4 says so.",
            "scripts/build.mjs needs @scope/pkg, but node_modules is absent.",
            // Both parts were read, apart.
            "lib/scripts names lib/index.ts, i.e. nothing",
            "CartTest.addsUpTotals fails.",
        ] {
            assert_eq!(judge(fine), Ok(()), "{fine}");
        }
        for (invented, name) in [
            ("src/basket.ts assigns a string", "src/basket.ts"),
            ("cart.tsx assigns a string", "cart.tsx"),
            ("CartTest.subtracts fails", "CartTest.subtracts"),
            ("DATABASE_URL is not set", "DATABASE_URL"),
        ] {
            let error = judge(invented).unwrap_err();
            assert!(error.contains(&format!("`{name}`")), "{error}");
        }
    }

    #[test]
    fn a_note_is_plain_text_about_lines_that_were_shown() {
        let shown = BTreeMap::from([(4, "x".to_string())]);
        let check = |request: &NoteRequest, cause: &str| accept(request, cause, &shown, "");
        let compile = request(FailureClass::Compile, &[4]);
        assert_eq!(check(&compile, "it broke"), Ok(()));
        assert!(check(&compile, "").is_err());
        assert!(check(&compile, "see https://example.com").is_err());
        assert!(check(&compile, "a\u{1b}[31mb").is_err());
        assert!(check(&compile, &"a ".repeat(MAX_CAUSE_CHARS)).is_err());
        assert!(check(&request(FailureClass::Compile, &[5]), "it broke").is_err());
        assert!(check(&request(FailureClass::Compile, &[]), "it broke").is_err());
        assert!(check(&request(FailureClass::Compile, &[4; 7]), "it broke").is_err());
        assert!(check(&request(FailureClass::Other, &[4]), "it broke").is_err());
        assert_eq!(
            check(&request(FailureClass::Unclear, &[]), "no reason is given"),
            Ok(())
        );
        let unnamed = NoteRequest {
            model: "a b".into(),
            ..compile
        };
        assert!(check(&unnamed, "it broke").is_err());
    }

    fn source(files: &[(&str, &str)]) -> Manifest {
        Manifest {
            version: bella_core::snapshot::MANIFEST_VERSION,
            roots: vec![bella_core::snapshot::RootManifest {
                mount: ".".into(),
                entries: files
                    .iter()
                    .map(|(path, content)| Entry::File {
                        path: (*path).into(),
                        digest: Digest::of_bytes(content.as_bytes()),
                        size: content.len() as u64,
                        executable: false,
                    })
                    .collect(),
            }],
        }
    }

    #[test]
    fn a_fix_is_compared_with_the_files_a_note_names() {
        let failed = source(&[("a/index.ts", "1"), ("b/index.ts", "1"), ("b/cart.ts", "1")]);
        let fixed = source(&[
            ("a/index.ts", "2"),
            ("b/index.ts", "1"),
            ("b/new.json", "1"),
        ]);
        let against = |names: &[&str]| {
            let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            let (verdict, changed, named) = compare(&failed, &fixed, &names);
            assert_eq!(changed, 3);
            (verdict, named)
        };
        let named = |path: &str| (NoteVerdict::NamedTheFix, vec![path.to_string()]);
        assert_eq!(against(&["a/index.ts"]), named("a/index.ts"));
        assert_eq!(against(&["work/x/a/index.ts"]), named("a/index.ts"));
        // A file that was missing, named by its last part only.
        assert_eq!(against(&["new.json"]), named("b/new.json"));
        assert_eq!(against(&["cart.ts"]), named("b/cart.ts"));
        assert_eq!(
            against(&["b/index.ts"]),
            (NoteVerdict::NamedOtherFiles, vec![])
        );
        // Two files have this name, so it says nothing.
        assert_eq!(against(&["index.ts"]), (NoteVerdict::NamedNoFile, vec![]));
        assert_eq!(against(&[]), (NoteVerdict::NamedNoFile, vec![]));
        assert_eq!(
            compare(&failed, &failed, &["a/index.ts".into()]),
            (NoteVerdict::PassedUnchanged, 0, vec![])
        );
    }
}
