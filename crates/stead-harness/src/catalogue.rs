//! The Harnesses that Stead knows, and how each is launched unless a Harness profile says
//! otherwise.
//!
//! Every entry is a Harness of its own, also where several are driven over the same protocol: two
//! agents that speak ACP can't continue each other's sessions.
//!
//! The arguments of the agents that speak ACP are the ones they have in the
//! [ACP registry](https://agentclientprotocol.com/registry), as of 2026-12-24, verified against
//! each agent's docs on 2026-12-25. FreeHand, fx, and omp aren't in the registry; their
//! arguments come from their own docs (`microsoft/FreeHand` `docs/acp.md`,
//! `https://fx.sh/docs/using-fx/acp.md`, and `can1357/oh-my-pi`). fx's `FX_HOME` comes from
//! `https://fx.sh/docs/configure-fx/configuration.md`.

/// How Stead talks to a Harness, which is the adapter that drives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Protocol {
    /// Claude Code's stream-json, with [`ClaudeAdapter`](crate::claude::ClaudeAdapter).
    Claude,
    /// pi's RPC mode, with [`PiAdapter`](crate::pi::PiAdapter).
    Pi,
    /// The Agent Client Protocol, with [`AcpAdapter`](crate::acp::AcpAdapter).
    Acp,
}

/// A Harness that Stead knows.
#[derive(Debug, PartialEq, Eq)]
pub struct Harness {
    /// What settings call it. It is also the slug of its default profile.
    pub id: &'static str,
    /// What people call it.
    pub name: &'static str,
    /// How Stead talks to it.
    pub protocol: Protocol,
    /// Its binary, or `None` when only a profile can say.
    pub binary: Option<&'static str>,
    /// Arguments that come before the profile's own.
    pub args: &'static [&'static str],
    /// Environment variables to set, unless the profile sets them.
    pub env: &'static [(&'static str, &'static str)],
    /// Where it keeps its home directory, or `None` when Stead doesn't know. A profile can't set
    /// one then.
    pub home: Option<HomeDir>,
}

/// Where a Harness keeps its home directory.
#[derive(Debug, PartialEq, Eq)]
pub struct HomeDir {
    /// The environment variable that names it, when the Harness honors one.
    pub variable: Option<&'static str>,
    /// Where it is without the variable, from the user's home directory.
    pub default: &'static str,
}

/// The Harness with this id, if Stead knows it.
pub fn harness(id: &str) -> Option<&'static Harness> {
    let mut known = HARNESSES.iter();
    let found = known.find(|harness| harness.id == id);
    #[cfg(feature = "test-support")]
    let found = found.or_else(|| crate::fake::HARNESSES.iter().find(|fake| fake.id == id));
    found
}

/// Every Harness that Stead knows: the ones with an adapter of their own, then the agents that
/// speak ACP, and last any other agent that does.
pub const HARNESSES: &[Harness] = &[
    Harness {
        id: "claude",
        name: "Claude Code",
        protocol: Protocol::Claude,
        binary: Some("claude"),
        args: &[],
        env: &[],
        home: Some(HomeDir {
            variable: Some("CLAUDE_CONFIG_DIR"),
            default: ".claude",
        }),
    },
    Harness {
        id: "pi",
        name: "pi",
        protocol: Protocol::Pi,
        binary: Some("pi"),
        args: &[],
        env: &[],
        home: Some(HomeDir {
            variable: Some("PI_CODING_AGENT_DIR"),
            default: ".pi/agent",
        }),
    },
    Harness {
        // AgyAdapter supplies `acp --process-per-session` and `--gemini-dir` itself so one-shot
        // (`agy -p`) and probe (`agy usage`) launches don't inherit ACP flags. `agy` ignores
        // `GEMINI_HOME` and always defaults to `$HOME/.gemini`.
        home: Some(HomeDir {
            variable: None,
            default: ".gemini",
        }),
        ..acp("agy", "Antigravity", "agy", &[])
    },
    acp("gemini", "Gemini CLI", "gemini", &["--acp"]),
    Harness {
        // It keeps its sessions in `opencode` there.
        home: Some(HomeDir {
            variable: Some("XDG_DATA_HOME"),
            default: ".local/share",
        }),
        ..acp("opencode", "opencode", "opencode", &["acp"])
    },
    Harness {
        home: Some(HomeDir {
            variable: Some("COPILOT_HOME"),
            default: ".copilot",
        }),
        ..acp("copilot", "Copilot CLI", "copilot", &["--acp"])
    },
    acp("grok", "Grok Build", "grok", &["agent", "stdio"]),
    acp("freehand", "FreeHand", "freehand", &["acp"]),
    acp("amp", "Amp", "amp-acp", &[]),
    Harness {
        home: Some(HomeDir {
            variable: Some("CODEX_HOME"),
            default: ".codex",
        }),
        ..acp("codex", "Codex", "codex-acp", &[])
    },
    acp("cursor", "Cursor", "cursor-agent", &["acp"]),
    Harness {
        env: &[("MUSE_EXPERIMENTAL_ACP", "on")],
        ..acp("muse", "Muse", "muse", &["acp"])
    },
    acp("kiro", "Kiro", "kiro-cli", &["acp"]),
    Harness {
        home: Some(HomeDir {
            variable: Some("FX_HOME"),
            default: ".fx",
        }),
        ..acp("fx", "fx", "fx", &["acp"])
    },
    acp("devin", "Devin", "devin", &["acp"]),
    acp(
        "droid",
        "Droid",
        "droid",
        &["exec", "--output-format", "acp-daemon"],
    ),
    acp("kimi", "Kimi CLI", "kimi", &["acp"]),
    acp("omp", "omp", "omp", &["acp"]),
    Harness {
        binary: None,
        ..acp("acp", "the ACP Harness", "", &[])
    },
];

/// An agent that speaks ACP.
const fn acp(
    id: &'static str,
    name: &'static str,
    binary: &'static str,
    args: &'static [&'static str],
) -> Harness {
    Harness {
        id,
        name,
        protocol: Protocol::Acp,
        binary: Some(binary),
        args,
        env: &[],
        home: None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn every_harness_has_an_id_of_its_own() {
        let ids: BTreeSet<_> = HARNESSES.iter().map(|harness| harness.id).collect();
        assert_eq!(ids.len(), HARNESSES.len());
        assert_eq!(harness("pi").unwrap().binary, Some("pi"));
        assert_eq!(harness("nobody"), None);
    }
}
