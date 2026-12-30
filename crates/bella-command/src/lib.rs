//! Recognize literal executable names without running commands, inspecting
//! the host, expanding variables or reading scripts. This is a compatibility
//! fallback for old declarations, never proof of what a script will run.
#![forbid(unsafe_code)]

/// Inspect an argv vector, including transparent launchers and explicit
/// shell command arguments. Names are lowercase, without paths or `.exe`.
pub fn invokes(argv: &[String], names: &[&str]) -> bool {
    invocation(argv, names, 0)
}

/// Inspect the command positions in an inline script. Ordinary arguments,
/// comments and quoted data are not evidence of an invocation.
pub fn script_invokes(script: &str, names: &[&str]) -> bool {
    scan(script, names, 0)
}

fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(key, _)| {
        !key.is_empty()
            && !key.starts_with(|c: char| c.is_ascii_digit())
            && key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    })
}

/// Stop at a script path or `--`. A `-c` after either is data passed
/// to that script. Options like `bash -euo pipefail` consume an argument.
fn shell_command(args: &[String]) -> Option<&str> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let flags = arg.strip_prefix('-')?;
        if flags.is_empty() || flags == "-" {
            return None;
        }
        if flags.bytes().all(|b| b.is_ascii_alphabetic()) && flags.contains('c') {
            return args.next().map(String::as_str);
        }
        if flags.ends_with(['o', 'O']) || matches!(arg.as_str(), "--rcfile" | "--init-file") {
            args.next()?;
        }
    }
    None
}

fn invocation(mut words: &[String], names: &[&str], depth: u8) -> bool {
    while let Some((program, args)) = words.split_first() {
        let name = program
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(program)
            .to_ascii_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        match name {
            "env" | "sudo" | "nohup" | "exec" | "command" | "time" => {
                words = args;
                while let Some((arg, rest)) = words.split_first() {
                    words = match arg.as_str() {
                        "--" => {
                            words = rest;
                            break;
                        }
                        "-v" | "-V" if name == "command" => return false,
                        "-u" | "-g" | "-C" | "--user" | "--group" | "--unset" => {
                            rest.get(1..).unwrap_or_default()
                        }
                        _ if arg.starts_with('-') || assignment(arg) => rest,
                        _ => break,
                    };
                }
            }
            "eval" => return scan(&args.join(" "), names, depth + 1),
            "sh" | "bash" | "dash" | "ash" | "ksh" | "zsh" => {
                return shell_command(args).is_some_and(|script| scan(script, names, depth + 1));
            }
            "powershell" | "pwsh" | "cmd" => {
                return args
                    .iter()
                    .position(|arg| {
                        matches!(
                            arg.to_ascii_lowercase().as_str(),
                            "-command" | "-c" | "/c" | "/k"
                        )
                    })
                    .is_some_and(|i| scan(&args[i + 1..].join(" "), names, depth + 1));
            }
            _ => return names.contains(&name),
        }
    }
    false
}

// Split only at unquoted command boundaries. A substitution has its own
// quoting context. On return it is data in the enclosing word.
fn scan(script: &str, names: &[&str], depth: u8) -> bool {
    // Bound recursion through nested literal sh -c arguments.
    if depth > 8 {
        return false;
    }
    let mut chars = script.chars().chain(['\n']).peekable();
    let mut quote = None;
    let mut words = Vec::<String>::new();
    let mut word = String::new();
    struct Substitution {
        end: char,
        quote: Option<char>,
        words: Vec<String>,
        word: String,
    }
    let mut substitutions = Vec::<Substitution>::new();
    while let Some(c) = chars.next() {
        if quote == Some(c) {
            quote = None;
        } else if quote != Some('\'')
            && c == '\\'
            && chars
                .peek()
                .is_some_and(|c| c.is_whitespace() || "|;&'\"".contains(*c))
        {
            if let Some(escaped) = chars.next().filter(|c| *c != '\n') {
                word.push(escaped);
            }
        } else if quote != Some('\'')
            && ((c == '$' && chars.next_if_eq(&'(').is_some())
                || (c == '`'
                    && (quote.is_some() || substitutions.last().is_none_or(|s| s.end != '`'))))
        {
            substitutions.push(Substitution {
                end: if c == '$' { ')' } else { '`' },
                quote: quote.take(),
                words: std::mem::take(&mut words),
                word: std::mem::take(&mut word),
            });
        } else if quote.is_some() {
            word.push(c);
        } else if matches!(c, '\'' | '"') {
            quote = Some(c);
        } else if c == '#' && word.is_empty() {
            if invocation(&words, names, depth) {
                return true;
            }
            words.clear();
            for ch in chars.by_ref() {
                if ch == '\n' {
                    break;
                }
            }
        } else if c.is_whitespace() || ";|&()`".contains(c) {
            if !word.is_empty() {
                if words.is_empty()
                    && (assignment(&word)
                        || matches!(
                            word.as_str(),
                            "then" | "do" | "else" | "elif" | "if" | "while" | "until" | "!" | "{"
                        ))
                {
                    word.clear();
                } else {
                    words.push(std::mem::take(&mut word));
                }
            }
            if "\n\r;|&()`".contains(c) {
                if invocation(&words, names, depth) {
                    return true;
                }
                words.clear();
                if let Some(outer) = substitutions.pop_if(|s| s.end == c) {
                    quote = outer.quote;
                    words = outer.words;
                    word = outer.word;
                    // Keep the position, without treating a substitution's
                    // unknown value as part of a literal name.
                    word.push('$');
                }
            }
        } else {
            word.push(c);
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    fn script(text: &str) -> bool {
        script_invokes(text, &["docker", "docker-compose", "podman"])
    }

    #[test]
    fn literal_programs_are_distinct_from_arguments_and_comments() {
        for command in [
            "env FOO='value' docker build .",
            "set -e; sudo -n podman run image",
            "sudo -u developer env X=1 docker run test",
            "sh -c 'docker build .'",
            "bash -euo pipefail -c 'docker build .'",
            "bash --noprofile -lc 'podman build .'",
            "docker run $(printf image)",
            "TAG=$(git describe) docker build .",
            "eval 'podman run image'",
            "echo \"$(printf x)\" && podman build .",
            "echo \"`docker version`\"",
            "echo \"`printf x`\"; docker build .",
            "printf 'x' | /bin/docker-compose up",
            "value=\"$(docker images)\"",
            "echo x && 'C:\\Program Files\\Docker\\DOCKER.EXE' build .",
        ] {
            assert!(script(command), "{command}");
        }
        for command in [
            "printf '%s' 'x | docker build .'",
            "echo docker; cat Dockerfile # podman",
            "command -v docker",
            "printf 'data' \"$(echo x) | docker version\"",
            "echo \"`printf x` | docker version\"",
            "sh -c 'printf docker'",
            "sh script.sh -c 'docker build .'",
            "sh -- -c 'docker build .'",
            "git add docker/docker-compose.yaml",
            "echo '$(docker build .)'",
        ] {
            assert!(!script(command), "{command}");
        }
    }
}
