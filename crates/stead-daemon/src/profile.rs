//! The implicit Harness profile, the only one until profiles can be configured.

use std::path::PathBuf;

use stead_harness::AccessLevel;
use stead_harness::launch::{HeadlessLaunchRequest, HeadlessSession};

/// The slug of the implicit Claude profile, which every Thread runs under.
pub const IMPLICIT_CLAUDE: &str = "claude";

/// How the implicit Claude profile launches a Harness session in `cwd`: with `claude` from
/// PATH, Claude's own home and nothing added, at full access.
pub fn implicit_claude(cwd: PathBuf, session: HeadlessSession) -> HeadlessLaunchRequest {
    HeadlessLaunchRequest {
        session,
        access_level: AccessLevel::FullAccess,
        ..HeadlessLaunchRequest::new_session(cwd)
    }
}

#[cfg(test)]
mod tests {
    use stead_harness::{Adapter, ClaudeAdapter, NativeSessionId};

    use super::*;

    #[test]
    fn it_runs_claude_from_path_in_the_threads_cwd_with_claudes_own_home_at_full_access() {
        let session_id = NativeSessionId::new("7b7e4b5c-5a53-4c0e-9d5a-0d8f6f0a1b2c");
        let session = HeadlessSession::New {
            session_id: Some(session_id.clone()),
        };
        let spec = ClaudeAdapter::new(session_id)
            .headless_launch_spec(&implicit_claude("/repo".into(), session))
            .unwrap();
        assert_eq!(spec.binary, PathBuf::from("claude"));
        assert_eq!(spec.cwd, PathBuf::from("/repo"));
        assert!(!spec.env.contains_key("CLAUDE_CONFIG_DIR"));
        assert!(spec.args.iter().any(|arg| arg == "bypassPermissions"));
    }
}
