//! Find the lines of a failed step's output that look like errors.
//!
//! Pure text matching over lines the log store supplies. The result is a
//! numbered extract for a reader, and hashes of the distinct errors so two
//! runs can be compared without keeping or repeating what they printed. The
//! text is untrusted build output: it is only ever quoted, never obeyed.

use bella_core::ids::Digest;
use bella_core::protocol::LogStream;
use std::collections::HashSet;

/// Characters of one line that are searched and quoted.
const MAX_LINE_CHARS: usize = 300;
/// Characters of quoted text in one extract.
const MAX_EXTRACT_CHARS: usize = 14_000;
/// Lines from the end of the output that are always quoted.
const TAIL_LINES: usize = 20;
/// Context around a quoted error.
const BEFORE: usize = 2;
const AFTER: usize = 4;
/// Distinct errors compared between runs, in order of appearance.
const MAX_SIGNATURES: usize = 64;

/// One line of output, cleaned of terminal control sequences.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Line {
    /// Where the log store finds the start of this line (`(chunk_id, byte_skip)`).
    pub cursor: (u64, u64),
    pub stream: LogStream,
    pub text: String,
}

impl Line {
    pub(crate) fn cursor_string(&self) -> String {
        format!("{}.{}", self.cursor.0, self.cursor.1)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Evidence {
    /// Indexes of the quoted lines, ascending.
    pub quoted: Vec<usize>,
    /// Index of the first line that states an error.
    pub first: Option<usize>,
    /// Indexes of the first line of every distinct error.
    pub errors: Vec<usize>,
    /// Hashes of the distinct errors. Empty when no line states one.
    pub signatures: Vec<String>,
}

pub(crate) fn search(lines: &[Line]) -> Evidence {
    let mut seen = HashSet::new();
    let (mut strong, mut hits) = (Vec::new(), Vec::new());
    let mut signatures = Vec::new();
    let mut first = None;
    for (index, line) in lines.iter().enumerate() {
        let is_strong = strong_match(&line.text);
        if !(is_strong || weak_match(&line.text)) || is_noise(&line.text) {
            continue;
        }
        let key = normalise(&with_location(lines, index));
        if key.is_empty() || !seen.insert(key.clone()) {
            continue;
        }
        hits.push(index);
        if !is_strong {
            continue;
        }
        strong.push(index);
        // "3 errors found" and "exited (1)" follow every failure alike.
        if !is_summary(&line.text) {
            first.get_or_insert(index);
            if signatures.len() < MAX_SIGNATURES {
                signatures.push(hash(&key));
            }
        }
    }
    let mut chosen: Vec<usize> = Vec::new();
    for (from, head, tail) in [(&strong, 14, 8), (&hits, 6, 8)] {
        chosen.extend(from.iter().take(head));
        chosen.extend(from.iter().rev().take(tail));
    }
    Evidence {
        quoted: quote(lines, &chosen),
        first: first
            .or_else(|| strong.first().copied())
            .or_else(|| hits.first().copied()),
        errors: if strong.is_empty() { hits } else { strong },
        signatures,
    }
}

/// The chosen lines with context, and the end of the output. When that is
/// too much, the end stays and later errors go first.
fn quote(lines: &[Line], chosen: &[usize]) -> Vec<usize> {
    let mut kept = HashSet::new();
    let mut used = 0;
    let mut keep = |range: std::ops::Range<usize>| {
        for index in range {
            if kept.contains(&index) {
                continue;
            }
            let size = lines[index].text.chars().count() + 1;
            if used + size > MAX_EXTRACT_CHARS {
                return;
            }
            used += size;
            kept.insert(index);
        }
    };
    // Half of the room at most: twenty very long lines must not push the
    // errors out.
    let mut start = lines.len();
    let mut room = MAX_EXTRACT_CHARS / 2;
    while start > lines.len().saturating_sub(TAIL_LINES) {
        let size = lines[start - 1].text.chars().count() + 1;
        if size > room {
            break;
        }
        room -= size;
        start -= 1;
    }
    keep(start..lines.len());
    for &index in chosen {
        keep(index..index + 1);
    }
    for &index in chosen {
        keep(index.saturating_sub(BEFORE)..(index + AFTER + 1).min(lines.len()));
    }
    let mut kept: Vec<usize> = kept.into_iter().collect();
    kept.sort_unstable();
    kept
}

/// Rust prints what went wrong on one line and where on the next.
fn with_location(lines: &[Line], index: usize) -> String {
    let text = &lines[index].text;
    match lines.get(index + 1).map(|next| next.text.trim_start()) {
        Some(next) if next.starts_with("-->") || text.contains("panicked at ") => {
            format!("{text}\n{next}")
        }
        _ => text.clone(),
    }
}

fn hash(text: &str) -> String {
    Digest::of_bytes(text.as_bytes()).to_string()
}

// ------------------------------------------------------------------ cleaning

/// A stored line as a reader sees it: no terminal control sequences, only
/// what a progress bar left on the line, `<job>/` for the job's own
/// directory, and a bounded length.
pub(crate) fn clean(raw: &str) -> String {
    let raw = raw.trim_end_matches(['\r', '\n']);
    let shown = if raw.contains('\r') {
        raw.rsplit('\r').find(|s| !s.is_empty()).unwrap_or("")
    } else {
        raw
    };
    let clean_ascii = shown
        .as_bytes()
        .iter()
        .all(|&b| b == b'\t' || (0x20..0x7f).contains(&b));
    let stripped: std::borrow::Cow<'_, str> = if clean_ascii {
        std::borrow::Cow::Borrowed(shown)
    } else {
        let mut text = String::with_capacity(shown.len().min(4 * MAX_LINE_CHARS));
        let mut chars = shown.chars();
        while let Some(c) = chars.next() {
            match c {
                '\u{1b}' => match chars.next() {
                    Some('[') => {
                        for c in chars.by_ref() {
                            if ('\u{40}'..='\u{7e}').contains(&c) {
                                break;
                            }
                        }
                    }
                    // A title or a link runs to BEL or ESC \.
                    Some(']') => {
                        while let Some(c) = chars.next() {
                            if c == '\u{7}' {
                                break;
                            }
                            if c == '\u{1b}' {
                                chars.next();
                                break;
                            }
                        }
                    }
                    _ => {}
                },
                '\t' => text.push('\t'),
                c if c.is_control() => {}
                c => text.push(c),
            }
        }
        std::borrow::Cow::Owned(text)
    };
    let text = without_job_root(&stripped);
    if text.is_ascii() {
        return if text.len() > MAX_LINE_CHARS {
            format!("{}…", &text[..MAX_LINE_CHARS])
        } else {
            text.into_owned()
        };
    }
    match text.char_indices().nth(MAX_LINE_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.into_owned(),
    }
}

fn is_separator(b: u8) -> bool {
    b == b'/' || b == b'\\'
}

/// Every job runs in `<work root>/<12 hex digits>/src`, so the same file has
/// another absolute path in every run.
fn without_job_root(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains("src") {
        return std::borrow::Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        let Some(end) = job_root_end(bytes, at) else {
            at += 1;
            continue;
        };
        let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
        let start = path_start(&text[copied..at]) + copied;
        buf.push_str(&text[copied..start]);
        buf.push_str("<job>/");
        copied = end;
        at = end;
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied..]);
            std::borrow::Cow::Owned(buf)
        }
        None => std::borrow::Cow::Borrowed(text),
    }
}

/// The end of `/<12 hex digits>/src/` when it starts at `at`. Separators may
/// be doubled, as in an escaped Windows path.
fn job_root_end(bytes: &[u8], at: usize) -> Option<usize> {
    if !is_separator(bytes[at]) {
        return None;
    }
    let id = bytes.get(at + 1..at + 13)?;
    if !id.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let skip = |mut i: usize| {
        let from = i;
        while bytes.get(i).is_some_and(|b| is_separator(*b)) {
            i += 1;
        }
        (i > from).then_some(i)
    };
    let name = skip(at + 13)?;
    if bytes.get(name..name + 3)? != b"src" {
        return None;
    }
    match bytes.get(name + 3) {
        Some(b) if is_separator(*b) => skip(name + 3),
        Some(b) if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.') => None,
        _ => Some(name + 3),
    }
}

/// Where the path that ends `before` starts. A home directory may contain
/// spaces further down, so look for its root before falling back to the
/// last delimiter.
fn path_start(before: &str) -> usize {
    let bytes = before.as_bytes();
    let drive = |i: usize| {
        bytes[i].is_ascii_alphabetic()
            && bytes.get(i + 1) == Some(&b':')
            && bytes.get(i + 2).is_some_and(|b| is_separator(*b))
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
    };
    let mut start = ["/Users/", "/home/", "/root/", "/var/", "/private/", "/mnt/"]
        .iter()
        .filter_map(|root| before.rfind(root))
        .max();
    // `C:/Users/…` contains `/Users/`, and `/private/var/…` contains `/var/`.
    if let Some(at) = start {
        if at >= 2 && drive(at - 2) {
            start = Some(at - 2);
        } else if before[..at].ends_with("/private") {
            start = Some(at - "/private".len());
        }
    }
    let start = start
        .max((0..bytes.len()).rev().find(|i| drive(*i)))
        .unwrap_or_else(|| {
            before
                .rfind(|c: char| c.is_whitespace() || "'\"`(<[=,".contains(c))
                .map_or(0, |i| {
                    i + before[i..].chars().next().map_or(1, char::len_utf8)
                })
        });
    let rest = before[..start].trim_end_matches('/');
    match rest.strip_suffix("file:") {
        Some(rest) => rest.len(),
        None => start,
    }
}

/// What two runs of the same error have in common: numbers, identifiers and
/// temporary paths become `#`. A number that belongs to a name (`TS2345`)
/// stays.
fn normalise(text: &str) -> String {
    let text = without_temporary_names(text.trim());
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if !c.is_ascii() {
            let len = text[i..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&text[i..i + len]);
            i += len;
            continue;
        }
        let token = c.is_ascii_hexdigit() && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric());
        if token {
            let end = i + bytes[i..]
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || **b == b'-')
                .count();
            let word = &bytes[i..end];
            let digits = word.iter().filter(|b| b.is_ascii_digit()).count();
            if word.len() >= 8
                && digits > 0
                && word.iter().all(|b| b.is_ascii_hexdigit() || *b == b'-')
            {
                push_mark(&mut out);
                i = end;
                continue;
            }
        }
        if c.is_ascii_digit() && !belongs_to_name(&bytes[..i]) {
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
            push_mark(&mut out);
            continue;
        }
        if c.is_ascii_digit() {
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                out.push(char::from(bytes[i]));
                i += 1;
            }
            continue;
        }
        out.push(char::from(c));
        i += 1;
    }
    out.truncate(out.trim_end().len());
    for unit in ["ms", "s", "m"] {
        // A run time at the end, as in `(1.2s)` or `12 ms`.
        let bare = out.trim_end_matches([')', ']']);
        if let Some(rest) = bare.strip_suffix(unit)
            && let Some(rest) = rest.trim_end().strip_suffix('#')
        {
            let end = rest.trim_end_matches(['(', '[', ' ', '#']).len();
            out.truncate(end);
            break;
        }
    }
    out
}

/// `1.23` and `45` are both one `#`.
fn push_mark(out: &mut String) {
    if out.ends_with("#.") {
        out.pop();
    } else if !out.ends_with('#') {
        out.push('#');
    }
}

/// Whether a digit after `before` continues a name such as `TS2345`. The
/// `T` of a timestamp follows a digit and does not start one.
fn belongs_to_name(before: &[u8]) -> bool {
    let letters = before
        .iter()
        .rev()
        .take_while(|b| b.is_ascii_alphabetic() || **b == b'_')
        .count();
    letters > 0
        && !before[..before.len() - letters]
            .last()
            .is_some_and(u8::is_ascii_digit)
}

fn without_temporary_names(text: &str) -> String {
    const PLACES: [&str; 5] = ["/tmp/", "/T/", "\\Temp\\", "/Temp/", "\\temp\\"];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((at, place)) = PLACES
        .iter()
        .filter_map(|place| rest.find(place).map(|at| (at, *place)))
        .min()
    {
        let (before, after) = rest.split_at(at + place.len());
        // macOS keeps temporary files under a per-user random directory.
        match before.rfind("/var/folders/") {
            Some(folders) => {
                out.push_str(&before[..folders]);
                out.push_str("/tmp/");
            }
            None => out.push_str(before),
        }
        out.push('#');
        let end = after
            .find(|c: char| matches!(c, '/' | '\\') || c.is_whitespace() || "'\"`:)]".contains(c))
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

// ------------------------------------------------------------------ matching

fn contains_any(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| text.contains(needle))
}

fn boundary(byte: Option<&u8>) -> bool {
    !byte.is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

/// Every place `word` stands on its own on the left, and what follows it.
fn after_word<'a>(text: &'a str, word: &'a str) -> impl Iterator<Item = &'a str> {
    text.match_indices(word).filter_map(move |(at, _)| {
        let before = at.checked_sub(1).and_then(|i| text.as_bytes().get(i));
        boundary(before).then(|| &text[at + word.len()..])
    })
}

/// `error: `, `error[E0308]: `, `error TS2345`, `error C2065:`.
fn error_label(text: &str) -> bool {
    after_word(text, "error").any(|rest| {
        if rest.starts_with(": ") {
            return true;
        }
        if let Some(code) = rest.strip_prefix('[') {
            return code
                .split_once(']')
                .is_some_and(|(code, rest)| code.len() < 24 && rest.starts_with(": "));
        }
        let Some(code) = rest.strip_prefix(' ') else {
            return false;
        };
        let letters = code.bytes().take_while(|b| b.is_ascii_uppercase()).count();
        let digits = code
            .bytes()
            .skip(letters)
            .take_while(u8::is_ascii_digit)
            .count();
        (1..=4).contains(&letters) && digits >= 3
    })
}

/// `12:5  error  message`, as ESLint and others print under a file name.
fn listed_error(text: &str) -> bool {
    let trimmed = text.trim_start();
    if trimmed.len() == text.len() {
        return false;
    }
    let mut words = trimmed.split_whitespace();
    let position = words.next().is_some_and(|word| {
        word.split_once(':').is_some_and(|(line, column)| {
            !line.is_empty()
                && !column.is_empty()
                && line
                    .bytes()
                    .chain(column.bytes())
                    .all(|b| b.is_ascii_digit())
        })
    });
    position && words.next() == Some("error")
}

/// `TypeError: …`, `java.io.IOException: …` at the start of a line.
fn exception(text: &str) -> bool {
    let Some((name, _)) = text.split_once(':') else {
        return false;
    };
    let name = name.split(" [").next().unwrap_or(name);
    (name.ends_with("Error") || name.ends_with("Exception"))
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'$'))
}

/// Lines that nearly always state what went wrong.
fn strong_match(text: &str) -> bool {
    let trimmed = text.trim();
    contains_any(
        text,
        &[
            "AssertionError",
            ": not found",
            ": command not found",
            "not recognized as",
            "ENOENT",
            "Caused by: ",
            "Error: ",
            "ERROR: ",
            "[ERROR] ",
            "FATAL",
            "Killed",
            "heap out of memory",
            "No space left",
            "is required",
            "expected:<",
            "lint failed",
            "panicked at ",
            "could not be started",
            "What went wrong:",
            "doesn't exist",
        ],
    ) || error_label(text)
        || listed_error(text)
        || exception(text)
        || text.starts_with("e: ")
        || text.starts_with("failed: ")
        || text.starts_with("E   ")
        || trimmed
            .strip_prefix("✖ ")
            .is_some_and(|rest| !rest.starts_with("failing"))
        || after_word(text, "not ok ").any(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        || after_word(text, "fatal: ").next().is_some()
        || contains_any(text, &["FAIL ", "FAIL:", "FAILED ", "FAILED:"])
        || trimmed.ends_with("FAILED")
        || after_word(text, "ERR_").any(|rest| rest.starts_with(|c: char| c.is_ascii_uppercase()))
}

/// Lines that may explain a failure nothing above matched.
fn weak_match(text: &str) -> bool {
    contains_any(
        text,
        &[
            " error  ",
            " Error  ",
            "Unknown arg",
            "Precondition failed",
            "Fatal error",
            "not set",
            "not found",
            "not exist",
            "out of date",
            "does not match",
            "did not match",
            "cannot ",
            "Cannot ",
            "invalid",
            "Invalid",
            "INVALID",
            "must be",
            "violates",
            "refused",
            "denied",
            "timed out",
            "✗",
            "failures:",
        ],
    ) || constant(text)
        || http_error(text)
}

/// An upper-case code such as `CONFIG_MISSING`.
fn constant(text: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_uppercase() || c == '_'))
        .any(|word| {
            word.split_once('_')
                .is_some_and(|(head, rest)| head.len() >= 3 && rest.len() >= 4)
        })
}

/// A 4xx or 5xx status followed by a body or the word error.
fn http_error(text: &str) -> bool {
    let bytes = text.as_bytes();
    (0..bytes.len().saturating_sub(2)).any(|i| {
        matches!(bytes[i], b'4' | b'5')
            && bytes[i + 1].is_ascii_digit()
            && bytes[i + 2].is_ascii_digit()
            && boundary(i.checked_sub(1).and_then(|i| bytes.get(i)))
            && boundary(bytes.get(i + 3))
            && contains_any(&text[i + 3..], &["{", "error"])
    })
}

/// Lines that mention errors without reporting one.
fn is_noise(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let trimmed = lower.trim_start();
    after_word(&lower, "warning").any(|rest| boundary(rest.as_bytes().first()))
        || contains_any(
            &lower,
            &[
                "deprecat",
                "elifecycle",
                "node:internal",
                "didcompletewitherror",
                "skipped",
                "up-to-date",
                "no-source",
                "cache miss",
                "cache hit",
            ],
        )
        || lower.starts_with("w: ")
        || trimmed.starts_with(['ℹ', '✔'])
        || trimmed.starts_with("ok ")
        || (trimmed.len() < lower.len() && trimmed.starts_with("at "))
}

/// Lines that report that something failed, not what.
fn is_summary(text: &str) -> bool {
    contains_any(
        text,
        &[
            "Command failed",
            "command failed",
            "exited (",
            "exited with ",
            "exit code",
            "BUILD FAILED",
            "could not compile",
            "aborting due to",
            "make: ***",
            "make[",
            "to rerun pass",
            "test result: FAILED",
            "Failed tasks",
            "Tests failed",
            "Test Files ",
            "Test Suites:",
            "Tests:",
            "recursive run failed",
            "What went wrong:",
            "target failed",
            "targets failed",
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<Line> {
        text.lines()
            .enumerate()
            .map(|(i, line)| Line {
                cursor: (i as u64, 0),
                stream: LogStream::Stdout,
                text: clean(line),
            })
            .collect()
    }

    fn found(text: &str) -> (Vec<Line>, Evidence) {
        let lines = lines(text);
        let evidence = search(&lines);
        (lines, evidence)
    }

    #[test]
    fn cleaning_removes_control_sequences_and_overwritten_progress() {
        assert_eq!(clean("\u{1b}[31merror\u{1b}[0m: x\r\n"), "error: x");
        assert_eq!(clean("10%\r50%\rerror: x\r"), "error: x");
        assert_eq!(
            clean("\u{1b}]8;;http://x\u{7}link\u{1b}]8;;\u{1b}\\!"),
            "link!"
        );
        assert_eq!(clean("a\u{0}b\tc"), "ab\tc");
        assert_eq!(clean(&"é".repeat(400)).chars().count(), MAX_LINE_CHARS + 1);
    }

    #[test]
    fn the_jobs_own_directory_is_shortened_on_every_platform() {
        for (raw, short) in [
            (
                "in /home/server/.local/share/builderella/worker/work/e33c0d87b9f1/src/a.rs:1",
                "in <job>/a.rs:1",
            ),
            (
                "at file:///Users/me/Library/Application Support/Builderella/work/0123456789ab/src/a.mjs",
                "at <job>/a.mjs",
            ),
            (r"D:\bw\0123456789ab\src\a\b.ts(1,2)", r"<job>/a\b.ts(1,2)"),
            (
                r#""C:\\bw\\0123456789ab\\src\\a.ts" is missing"#,
                r#""<job>/a.ts" is missing"#,
            ),
            (
                "C:/Users/me/work/0123456789ab/src/a.c: /opt/x/0123456789ab/src/b.h",
                "<job>/a.c: <job>/b.h",
            ),
            ("cd /srv/w/0123456789ab/src", "cd <job>/"),
            ("/x/0123456789ab/srcs/a", "/x/0123456789ab/srcs/a"),
            ("/x/0123456789AB/src/a", "/x/0123456789AB/src/a"),
            ("/private/var/f/0123456789ab/src/a", "<job>/a"),
        ] {
            assert_eq!(clean(raw), short);
        }
    }

    #[test]
    fn normalising_keeps_names_and_drops_what_changes_between_runs() {
        for (a, b) in [
            (
                "src/a.ts(12,5): error TS2345: bad",
                "src/a.ts(14,9): error TS2345: bad",
            ),
            ("✖ saves a file (12.3ms)", "✖ saves a file (1ms)"),
            ("FAIL a.test.ts 1.20s", "FAIL a.test.ts 34 ms"),
            (
                "error: 2026-12-25T11:33:22.123Z failed",
                "error: 2026-01-02T01:02:03.9Z failed",
            ),
            (
                "Error: ENOENT /tmp/bella-aXb9/out.json",
                "Error: ENOENT /tmp/bella-QQ10/out.json",
            ),
            (
                "Error: open '/var/folders/kf/x1/T/abc/out'",
                "Error: open '/var/folders/zz/y2/T/def/out'",
            ),
            (
                "error: job 0b7e4c1a-99aa-4bcd-8eef-001122334455 lost",
                "error: job 1b7e4c1a-11aa-4bcd-8eef-aa1122334455 lost",
            ),
        ] {
            assert_eq!(normalise(a), normalise(b), "{a}");
        }
        for (a, b) in [
            ("error TS2345: bad", "error TS2322: bad"),
            ("error[E0308]: x", "error[E0425]: x"),
            ("FAIL a.test.ts", "FAIL b.test.ts"),
        ] {
            assert_ne!(normalise(a), normalise(b), "{a}");
        }
    }

    #[test]
    fn errors_are_found_across_toolchains() {
        for line in [
            "error[E0308]: mismatched types",
            "error: cannot find macro",
            "src/a.ts(1,2): error TS2345: Argument of type",
            "main.cpp(3): error C2065: 'x': undeclared identifier",
            "  12:5  error  'x' is defined but never used  no-unused-vars",
            "TypeError: x is not a function",
            "java.lang.IllegalStateException: closed",
            "not ok 3 - saves",
            "✖ saves a file",
            "sh: 1: pnpm: not found",
            "--- FAIL: TestSave (0.00s)",
            "test save ... FAILED",
            "thread 'save' panicked at src/a.rs:1:2:",
            "FAILED tests/test_a.py::test_save",
            "E   assert 1 == 2",
            "e: file:///a.kt:1:2 Unresolved reference",
            "fatal: not a git repository",
            "code: 'ERR_MODULE_NOT_FOUND'",
            "[ERROR] COMPILATION ERROR",
            "  - Type 'Exec' property '$2' specifies file 'a.mjs' which doesn't exist.",
        ] {
            assert!(strong_match(line) && !is_noise(line), "{line}");
        }
        for line in [
            "warning: unused variable: `x`",
            "0 errors",
            "Compiling error v1.0.0",
            "    at Object.<anonymous> (a.js:1:2)",
            "✔ reports an Error: x",
            "npm warn deprecated x: not found",
            "stderr: terror: x",
        ] {
            assert!(
                !(strong_match(line) || weak_match(line)) || is_noise(line),
                "{line}"
            );
        }
        assert!(weak_match("DATABASE_URL_MISSING") && weak_match("got 503 {\"a\":1}"));
        assert!(weak_match("The screenshot catalogue is out of date (105):"));
        assert!(!weak_match("took 503 ms") && !weak_match("a_b"));
    }

    #[test]
    fn an_error_far_before_the_end_is_found_and_quoted() {
        let mut log = String::from("start\nsetup\nerror TS2345: early\nsource line\n");
        for i in 0..5000 {
            log.push_str(&format!("compiling unit {i}\n"));
        }
        log.push_str("Command failed with exit code 1\n");
        let (lines, evidence) = found(&log);
        assert_eq!(evidence.first, Some(2));
        assert!(evidence.quoted.starts_with(&[0, 1, 2, 3, 4, 5, 6]));
        assert_eq!(evidence.quoted.last(), Some(&(lines.len() - 1)));
        assert_eq!(evidence.quoted.len(), 7 + TAIL_LINES);
        assert_eq!(evidence.signatures.len(), 1);
    }

    #[test]
    fn repeats_count_once_and_different_places_count_apart() {
        let (_, evidence) = found(
            "error[E0308]: mismatched types\n  --> src/a.rs:1:2\n\
             error[E0308]: mismatched types\n  --> src/a.rs:9:4\n\
             error[E0308]: mismatched types\n  --> src/b.rs:1:2\n\
             error: could not compile `x` due to 3 previous errors\n",
        );
        assert_eq!(evidence.signatures.len(), 2);
        assert_eq!(evidence.first, Some(0));
        let (_, clean) = found("compiled\nall good\n");
        assert_eq!((clean.first, clean.signatures.len()), (None, 0));
    }

    #[test]
    fn a_flood_of_errors_stays_within_the_extract() {
        let mut log = String::new();
        for i in 0..20_000 {
            let name: String = format!("{i}").bytes().map(|b| char::from(b + 49)).collect();
            log.push_str(&format!("error: {name} {}\n", "x".repeat(280)));
        }
        let (lines, evidence) = found(&log);
        let size: usize = evidence
            .quoted
            .iter()
            .map(|i| lines[*i].text.chars().count() + 1)
            .sum();
        assert!(size <= MAX_EXTRACT_CHARS, "{size}");
        assert!(evidence.quoted.contains(&0) && evidence.quoted.contains(&(lines.len() - 1)));
        assert_eq!(evidence.signatures.len(), MAX_SIGNATURES);
        assert_eq!(evidence.errors.len(), lines.len());
    }
}
