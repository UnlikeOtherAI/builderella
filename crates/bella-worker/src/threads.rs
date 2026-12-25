//! Hands the controller's messages to T3 Code conversations on this
//! machine, through the `t3` command.
//!
//! A message is only given to a thread that has finished its turn: one that
//! is working gets the message later, when the controller has checked that
//! it still holds, and one that waits for its user would take the message
//! for the user's answer.

use bella_core::machine::Inventory;
use bella_core::platform::CapabilityState;
use bella_core::protocol::{T3_CAPABILITY, ThreadDelivery};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const T3: &str = "t3:";
/// For one run of the command.
const PATIENCE: Duration = Duration::from_secs(60);
/// The latest messages of a thread that are searched for the one to send.
const RECENT: &str = "30";
/// Subagents of subagents.
const DEPTH: usize = 8;
const MAX_REASON: usize = 200;
/// A worker run by hand must not flash a console.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Deserialize)]
struct Shown {
    thread: Thread,
    #[serde(default)]
    messages: Vec<Message>,
}

/// What `t3 thread show --json` says about a thread. Unknown fields and
/// statuses of later versions are left alone.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Thread {
    status: String,
    #[serde(default)]
    pending_request_count: u64,
    parent_thread_id: Option<String>,
    relationship_to_parent: Option<String>,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    settled: bool,
    #[serde(default)]
    snoozed: bool,
}

#[derive(Deserialize)]
struct Message {
    #[serde(default)]
    text: String,
}

/// The `t3` command the machine's inventory names.
pub(crate) fn program(inventory: &Inventory) -> Option<PathBuf> {
    inventory
        .capabilities
        .iter()
        .find(|c| c.name == T3_CAPABILITY && c.state == CapabilityState::Installed)
        .and_then(|c| c.attributes.get("path"))
        .map(PathBuf::from)
}

fn later(reason: impl Into<String>) -> ThreadDelivery {
    ThreadDelivery::Later {
        reason: reason.into(),
    }
}

fn gone(reason: impl Into<String>) -> ThreadDelivery {
    ThreadDelivery::Gone {
        reason: reason.into(),
    }
}

/// Ids become arguments of a command, so nothing else may pass for one.
fn valid(thread: &str) -> bool {
    thread.len() <= 128
        && thread
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && thread
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

/// Run the command with `input` on its standard input and return what it
/// printed, or why it failed.
async fn run(program: &Path, args: &[&str], input: &str) -> Result<Vec<u8>, String> {
    let mut command = Command::new(program);
    command
        .args(args)
        // The worker may itself have been started from a thread.
        .env_remove("T3CODE_THREAD_ID")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    let work = async {
        let mut child = command.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            // A command that ends without reading says why in its output.
            let _ = stdin.write_all(input.as_bytes()).await;
        }
        child.wait_with_output().await
    };
    let output = tokio::time::timeout(PATIENCE, work)
        .await
        .map_err(|_| "T3 Code did not answer in time".to_string())?
        .map_err(|error| format!("could not run {}: {error}", program.display()))?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let printed = if output.stderr.trim_ascii().is_empty() {
        &output.stdout
    } else {
        &output.stderr
    };
    let printed = String::from_utf8_lossy(printed);
    let line = printed.lines().find(|line| !line.trim().is_empty());
    Err(line
        .unwrap_or("t3 failed without a message")
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_REASON)
        .collect())
}

/// Give a message to a thread, unless the thread has it already.
pub(crate) async fn deliver(
    program: Option<PathBuf>,
    thread_ref: &str,
    text: &str,
    marker: &str,
) -> ThreadDelivery {
    let Some(program) = program else {
        return later("T3 Code is not installed on this machine");
    };
    let mut id = match thread_ref.strip_prefix(T3) {
        Some(id) if valid(id) => id.to_string(),
        _ => return gone("not a T3 Code thread"),
    };
    for _ in 0..DEPTH {
        let args = ["thread", "show", &id, "--messages", RECENT, "--json"];
        let shown = match run(&program, &args, "").await {
            Ok(shown) => shown,
            Err(reason) if reason.contains("no longer available") => {
                return gone("the thread does not exist any more");
            }
            Err(reason) => return later(reason),
        };
        let shown: Shown = match serde_json::from_slice(&shown) {
            Ok(shown) => shown,
            Err(error) => return later(format!("T3 Code's answer was not understood: {error}")),
        };
        let thread = shown.thread;
        if shown.messages.iter().any(|m| m.text.contains(marker)) {
            return ThreadDelivery::Sent;
        }
        if thread.pending_request_count > 0 {
            return later("the thread waits for its user");
        }
        match thread.status.as_str() {
            "idle" | "completed" => {}
            // The user stopped it, or it ran into an error or a usage
            // limit. A message would start it again.
            "interrupted" | "cancelled" | "failed" | "rolled_back" => {
                return later(format!("the thread stopped ({})", thread.status));
            }
            _ => return later("the thread is working"),
        }
        // A subagent that has reported back is over; whoever asked for its
        // work is told instead.
        if let (Some("subagent"), Some(parent)) = (
            thread.relationship_to_parent.as_deref(),
            thread.parent_thread_id,
        ) {
            if !valid(&parent) {
                return later("T3 Code named a parent thread that cannot be used");
            }
            id = parent;
            continue;
        }
        if thread.archived || thread.settled {
            return gone("the thread is closed");
        }
        if thread.snoozed {
            return later("the thread is snoozed");
        }
        return match run(&program, &["thread", "send", &id, "-"], text).await {
            Ok(_) => ThreadDelivery::Sent,
            Err(reason) => later(reason),
        };
    }
    later("the thread has too many parents")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// A `t3` that shows what `<thread>.json` holds and keeps what it is
    /// sent in `<thread>.sent`.
    #[cfg(unix)]
    fn fake(dir: &Path) -> Option<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("t3");
        let script = format!(
            "#!/bin/sh\ncd '{}' || exit 9\n\
             case \"$2\" in\n\
             show) [ -f \"$3.json\" ] || {{ echo \"Thread $3 is no longer available.\" >&2; exit 1; }}\n\
             cat \"$3.json\" ;;\n\
             send) [ \"$4\" = - ] && cat > \"$3.sent\" ;;\n\
             esac\n",
            dir.display()
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A child that another test starts right now can hold the script
        // open for writing, and Linux runs no such file.
        let busy = || {
            std::process::Command::new(&path)
                .status()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::ExecutableFileBusy)
        };
        while busy() {
            std::thread::sleep(Duration::from_millis(5));
        }
        Some(path)
    }

    #[cfg(windows)]
    fn fake(dir: &Path) -> Option<PathBuf> {
        let path = dir.join("t3.cmd");
        let script = format!(
            "@echo off\r\ncd /d \"{}\"\r\n\
             if \"%2\"==\"send\" goto send\r\n\
             if not exist \"%3.json\" (echo Thread %3 is no longer available. 1>&2 & exit /b 1)\r\n\
             type \"%3.json\"\r\n\
             exit /b 0\r\n\
             :send\r\n\
             findstr \"^\" > \"%3.sent\"\r\n\
             exit /b 0\r\n",
            dir.display()
        );
        std::fs::write(&path, script).unwrap();
        Some(path)
    }

    fn thread(dir: &Path, id: &str, thread: Value, message: &str) {
        let shown = json!({
            "thread": thread,
            "messages": [{ "role": "user", "runId": null, "text": message }],
        });
        std::fs::write(dir.join(format!("{id}.json")), shown.to_string()).unwrap();
    }

    fn sent(dir: &Path, id: &str) -> Option<String> {
        std::fs::read_to_string(dir.join(format!("{id}.sent")))
            .ok()
            .map(|text| text.replace("\r\n", "\n").trim_end().to_string())
    }

    const TEXT: &str = "line one\n\n(Bella note 7)";
    const MARKER: &str = "(Bella note 7)";

    async fn to(dir: &Path, id: &str) -> ThreadDelivery {
        deliver(fake(dir), &format!("t3:{id}"), TEXT, MARKER).await
    }

    #[tokio::test]
    async fn an_idle_thread_gets_the_message_once() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let idle = json!({
            "status": "completed", "pendingRequestCount": 0, "parentThreadId": null,
            "relationshipToParent": null, "archived": false, "settled": false,
            "snoozed": false, "title": "x",
        });
        thread(dir, "thread-a", idle, "hello");
        assert_eq!(to(dir, "thread-a").await, ThreadDelivery::Sent);
        assert_eq!(sent(dir, "thread-a").as_deref(), Some(TEXT));

        // The answer got lost and the controller asks again.
        std::fs::remove_file(dir.join("thread-a.sent")).unwrap();
        thread(dir, "thread-a", json!({ "status": "running" }), TEXT);
        assert_eq!(to(dir, "thread-a").await, ThreadDelivery::Sent);
        assert_eq!(sent(dir, "thread-a"), None);
    }

    #[tokio::test]
    async fn a_thread_that_is_busy_or_waits_for_its_user_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        for state in [
            json!({ "status": "running" }),
            json!({ "status": "waiting" }),
            json!({ "status": "interrupted" }),
            json!({ "status": "failed" }),
            json!({ "status": "something new" }),
            json!({ "status": "completed", "pendingRequestCount": 1 }),
            json!({ "status": "completed", "snoozed": true }),
        ] {
            thread(dir, "thread-b", state.clone(), "hello");
            let result = to(dir, "thread-b").await;
            assert!(
                matches!(result, ThreadDelivery::Later { .. }),
                "{state}: {result:?}"
            );
        }
        assert_eq!(sent(dir, "thread-b"), None);
    }

    #[tokio::test]
    async fn a_closed_or_unknown_thread_is_given_up() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let settled = json!({ "status": "completed", "settled": true });
        thread(dir, "thread-c", settled, "hello");
        for id in ["thread-c", "thread-unknown"] {
            let result = to(dir, id).await;
            assert!(matches!(result, ThreadDelivery::Gone { .. }), "{result:?}");
        }
        for odd in ["t3:--help", "t3:a b", "t3:", "slack:C123", "t3:../x"] {
            let result = deliver(fake(dir), odd, TEXT, MARKER).await;
            assert!(matches!(result, ThreadDelivery::Gone { .. }), "{odd}");
        }
        for program in [None, Some(dir.join("no-such-program"))] {
            let result = deliver(program, "t3:thread-c", TEXT, MARKER).await;
            assert!(matches!(result, ThreadDelivery::Later { .. }), "{result:?}");
        }
    }

    #[tokio::test]
    async fn the_parent_hears_about_a_finished_subagent() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let child = json!({
            "status": "completed", "settled": true, "archived": true,
            "relationshipToParent": "subagent", "parentThreadId": "parent",
        });
        thread(dir, "child", child, "hello");
        thread(dir, "parent", json!({ "status": "idle" }), "hello");
        assert_eq!(to(dir, "child").await, ThreadDelivery::Sent);
        assert_eq!(sent(dir, "parent").as_deref(), Some(TEXT));
        assert_eq!(sent(dir, "child"), None);

        // A fork is a conversation of its own.
        let fork = json!({
            "status": "completed", "relationshipToParent": "fork", "parentThreadId": "parent",
        });
        thread(dir, "fork", fork, "hello");
        assert_eq!(to(dir, "fork").await, ThreadDelivery::Sent);
        assert_eq!(sent(dir, "fork").as_deref(), Some(TEXT));
    }
}
