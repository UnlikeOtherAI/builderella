//! Recognise a small set of dependency and environment failures. Never echo a log fragment,
//! package name, command, URL or purported fix supplied by the build.
const TOOLS: &[(&str, &str)] = &[
    ("pnpm", "pnpm"),
    ("node", "node"),
    ("npm", "npm"),
    ("yarn", "yarn"),
    ("bun", "bun"),
    ("cargo", "cargo"),
    ("rustc", "rust"),
    ("rustfmt", "rustfmt"),
    ("cargo-clippy", "clippy"),
    ("cmake", "cmake"),
    ("ninja", "ninja"),
    ("make", "make"),
    ("clang", "clang"),
    ("gcc", "gcc"),
    ("git", "git"),
    ("dotnet", "dotnet"),
    ("java", "jdk"),
    ("python3", "python"),
    ("python", "python"),
    ("go", "go"),
    ("swift", "swift"),
    ("xcodebuild", "xcode"),
    ("gradle", "gradle"),
    ("docker", "docker"),
    ("sccache", "sccache"),
    ("cargo-nextest", "cargo-nextest"),
];

pub(crate) fn classify(
    program: Option<&str>,
    code: Option<i32>,
    system: &str,
    child: &str,
) -> Option<(&'static str, Option<&'static str>, String)> {
    let child = child.to_ascii_lowercase();
    let system = system.to_ascii_lowercase();
    for (program, component) in [
        ("cargo-fmt", "rustfmt"),
        ("rustfmt", "rustfmt"),
        ("cargo-clippy", "clippy"),
        ("clippy-driver", "clippy"),
    ] {
        let message = format!("'{program}' is not installed for the toolchain");
        if child.lines().any(|line| {
            line.trim()
                .strip_prefix("error: ")
                .is_some_and(|s| s.starts_with(&message))
        }) {
            return Some((
                "worker_tool",
                Some(component),
                format!(
                    "The selected Rust toolchain on this worker lacks {component}. Check the active toolchain under the worker account, add {component} to that toolchain and refresh inventory. Declare {component} in requires."
                ),
            ));
        }
    }
    let launch = code.is_none()
        && system.contains("could not be started")
        && [
            "no such file or directory",
            "os error 2)",
            "program not found",
            "cannot find the file specified",
        ]
        .iter()
        .any(|s| system.contains(s));
    for &(tool, cap) in TOOLS {
        let direct = launch
            && program.is_some_and(|p| p.trim_end_matches(".exe").eq_ignore_ascii_case(tool));
        let shell = matches!(code, Some(1 | 127 | 9009))
            && child.lines().any(|line| {
                let line = line.trim();
                let tail = line
                    .rsplit_once(": ")
                    .map(|(s, _)| s.rsplit_once(": ").map_or(s, |(_, name)| name))
                    .unwrap_or("");
                ((line.ends_with(": not found") || line.ends_with(": command not found"))
                    && tail == tool)
                    || line.starts_with(&format!(
                        "'{tool}' is not recognized as an internal or external command"
                    ))
                    || line.contains(&format!("the term '{tool}' is not recognized"))
                    || line.starts_with(&format!("spawn {tool} enoent"))
            });
        if direct || shell {
            return Some((
                "worker_tool",
                Some(cap),
                format!(
                    "The worker could not find {tool}. Check its service account PATH and install the required version there if missing. Refresh the worker inventory and declare {cap} in requires before retrying."
                ),
            ));
        }
    }
    if child.lines().any(|line| {
        (line.contains("fatal error:")
            && (line.ends_with(": no such file or directory") || line.ends_with(" file not found")))
            || line.contains("fatal error c1083: cannot open include file")
            || line.contains("ld: cannot find -l")
            || line.contains("ld: library not found for -l")
            || line.contains("fatal error lnk1104: cannot open file")
            || line.contains("was not found in the pkg-config search path")
    }) {
        return Some(("native_dependency",None,"Check the captured headers, generated files, target SDK, include and library paths. If a system development package is missing, install the matching version on this worker and declare its capability before retrying.".into()));
    }
    if [
        "err_module_not_found",
        "cannot find module '",
        "cannot find package '",
        "modulenotfounderror: no module named",
        "node_modules missing",
    ]
    .iter()
    .any(|s| child.contains(s))
    {
        return Some(("workspace_dependency",None,"Check the captured source, manifests and lockfile. Install locked dependencies in this job's workspace before the failed step. A missing local file can produce the same error.".into()));
    }
    if child.contains("fatal: not a git repository") {
        return Some(("source_snapshot",Some("git"),"A command needs Git history. Bella copies the source without its .git directory. Pass the commit or version in the job's env, or make the script work without Git.".into()));
    }
    if [
        "no space left on device",
        "enospc",
        "there is not enough space on the disk",
    ]
    .iter()
    .any(|s| child.contains(s))
    {
        return Some(("disk_space",None,"A disk or the job's scratch allowance filled up. Raise `disk` in the recipe if the job writes that much, and check the free space on this worker.".into()));
    }
    if [
        "javascript heap out of memory",
        "fatal: out of memory",
        "std::bad_alloc",
        "cannot allocate memory",
        "memory allocation of ",
        "java.lang.outofmemoryerror",
    ]
    .iter()
    .any(|s| child.contains(s))
    {
        return Some(("memory",None,"A process ran out of memory. Raise `memory` in the recipe, and the tool's own limit if it has one, such as Node's --max-old-space-size or the JVM's -Xmx. Fewer parallel workers need less.".into()));
    }
    if child.contains("permission denied (publickey)")
        && (child.contains("could not read from remote repository") || child.contains("git@"))
    {
        return Some(("dependency_access",Some("git"),"Git access failed. Verify the worker's approved read-only repository access and the pinned dependency revision. Keep credentials out of the job.".into()));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a40_dependency_hints_use_fixed_text_and_distinguish_project_errors() {
        for (code, msg) in [
            (127, "sh: 1: pnpm: not found"),
            (127, "bash: pnpm: command not found"),
            (1, "pnpm : The term 'pnpm' is not recognized"),
            (
                9009,
                "'pnpm' is not recognized as an internal or external command",
            ),
        ] {
            let (_, tool, hint) =
                classify(None, Some(code), "", &format!("{msg}\nprivate-details")).unwrap();
            assert_eq!(tool, Some("pnpm"));
            assert!(!hint.contains("private-details"));
        }
        assert_eq!(
            classify(
                Some("cargo"),
                None,
                "the step could not be started: OS error 2)",
                ""
            )
            .unwrap()
            .1,
            Some("cargo")
        );
        assert_eq!(
            classify(None, Some(1), "", "Error: Cannot find module './src'")
                .unwrap()
                .0,
            "workspace_dependency"
        );
        assert_eq!(
            classify(None, Some(1), "", "git@host: Permission denied (publickey)")
                .unwrap()
                .0,
            "dependency_access"
        );
        for (missing, cap) in [("cargo-fmt", "rustfmt"), ("cargo-clippy", "clippy")] {
            let line = format!(
                "error: '{missing}' is not installed for the toolchain 'private-toolchain'."
            );
            let (_, capability, message) = classify(Some("cargo"), Some(1), "", &line).unwrap();
            assert_eq!(capability, Some(cap));
            assert!(!message.contains("private-toolchain"));
        }
        let native = classify(
            None,
            Some(1),
            "",
            "main.c:1:10: fatal error: secret.h: No such file or directory",
        )
        .unwrap();
        assert_eq!(native.0, "native_dependency");
        assert!(!native.2.contains("secret.h"));
        for (line, kind) in [
            (
                "fatal: not a git repository (or any parent up to mount point /)",
                "source_snapshot",
            ),
            ("write secret.bin: No space left on device", "disk_space"),
            (
                "FATAL ERROR: Reached heap limit - JavaScript heap out of memory",
                "memory",
            ),
        ] {
            let (found, _, message) = classify(None, Some(1), "", line).unwrap();
            assert_eq!(found, kind);
            assert!(!message.contains("secret"));
        }
        assert!(classify(None, Some(2), "", "compiler: symbol not found").is_none());
        assert!(classify(None, Some(127), "", "sh: evilpnpm: not found").is_none());
    }
}
