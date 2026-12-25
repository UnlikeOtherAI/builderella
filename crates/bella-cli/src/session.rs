//! Which conversation a submission comes from.

use bella_core::SessionId;
use bella_core::api::SessionInfo;

/// T3 Code sets this for the agents, shells and MCP servers of a thread.
const T3_THREAD: &str = "T3CODE_THREAD_ID";

/// The T3 Code thread this process runs in, if any. Every process of a
/// thread gets the same session, however often its MCP server restarts.
pub fn of_thread(agent: &str) -> Option<SessionInfo> {
    let thread = std::env::var(T3_THREAD).ok()?;
    named(&thread, bella_probe::hostname(), agent)
}

fn named(thread: &str, host: String, agent: &str) -> Option<SessionInfo> {
    let plain = (8..=128).contains(&thread.len())
        && thread
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'));
    if !plain {
        return None;
    }
    let thread_ref = format!("t3:{thread}");
    Some(SessionInfo {
        // Thread ids are only unique on the machine that made them.
        id: SessionId::derive(format!("{host}/{thread_ref}").as_bytes()),
        label: None,
        agent: Some(agent.into()),
        origin_machine: Some(host),
        thread_ref: Some(thread_ref),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_is_one_session_whatever_submits() {
        let thread = "4aaa0940-a3e2-42ec-b049-1bba72970282";
        let cli = named(thread, "mini".into(), "cli").unwrap();
        let mcp = named(thread, "mini".into(), "mcp").unwrap();
        assert_eq!(cli.id, mcp.id);
        assert_eq!(
            cli.thread_ref.as_deref(),
            Some("t3:4aaa0940-a3e2-42ec-b049-1bba72970282")
        );
        assert_ne!(cli.id, named(thread, "other".into(), "cli").unwrap().id);
        for odd in ["", "short", "has a space in it", "line\nbreak-line"] {
            assert_eq!(named(odd, "mini".into(), "cli"), None, "{odd:?}");
        }
        assert_eq!(named(&"a".repeat(129), "mini".into(), "cli"), None);
    }
}
