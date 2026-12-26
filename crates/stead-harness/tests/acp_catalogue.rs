//! Public-seam tests for the built-in ACP catalogue and plain `acp` entry.

use std::collections::BTreeSet;

use stead_harness::catalogue::{self, HARNESSES, HomeDir, Protocol};

type ExpectedAcp<'a> = (
    &'a str,
    &'a str,
    &'a [&'a str],
    &'a [(&'a str, &'a str)],
    Option<HomeDir>,
);

/// The 15 ACP Harnesses required by the catalogue, with launch args verified against each
/// Harness's docs or the ACP registry.
const EXPECTED_ACP_ENTRIES: &[ExpectedAcp<'_>] = &[
    ("gemini", "gemini", &["--acp"], &[], None),
    (
        "opencode",
        "opencode",
        &["acp"],
        &[],
        Some(HomeDir {
            variable: Some("XDG_DATA_HOME"),
            default: ".local/share",
        }),
    ),
    (
        "copilot",
        "copilot",
        &["--acp"],
        &[],
        Some(HomeDir {
            variable: Some("COPILOT_HOME"),
            default: ".copilot",
        }),
    ),
    ("grok", "grok", &["agent", "stdio"], &[], None),
    ("freehand", "freehand", &["acp"], &[], None),
    ("amp", "amp-acp", &[], &[], None),
    (
        "codex",
        "codex-acp",
        &[],
        &[],
        Some(HomeDir {
            variable: Some("CODEX_HOME"),
            default: ".codex",
        }),
    ),
    ("cursor", "cursor-agent", &["acp"], &[], None),
    (
        "muse",
        "muse",
        &["acp"],
        &[("MUSE_EXPERIMENTAL_ACP", "on")],
        None,
    ),
    ("kiro", "kiro-cli", &["acp"], &[], None),
    (
        "fx",
        "fx",
        &["acp"],
        &[],
        Some(HomeDir {
            variable: Some("FX_HOME"),
            default: ".fx",
        }),
    ),
    ("devin", "devin", &["acp"], &[], None),
    (
        "droid",
        "droid",
        &["exec", "--output-format", "acp-daemon"],
        &[],
        None,
    ),
    ("kimi", "kimi", &["acp"], &[], None),
    ("omp", "omp", &["acp"], &[], None),
];

#[test]
fn catalogue_defines_every_expected_acp_harness_with_distinct_id() {
    for (id, binary, args, env, home) in EXPECTED_ACP_ENTRIES {
        let entry =
            catalogue::harness(id).unwrap_or_else(|| panic!("missing catalogue entry {id}"));
        assert_eq!(entry.protocol, Protocol::Acp, "{id}");
        assert_eq!(entry.binary, Some(*binary), "{id}");
        assert_eq!(entry.args, *args, "{id}");
        assert_eq!(entry.env, *env, "{id}");
        assert_eq!(entry.home, *home, "{id}");
    }

    let ids: BTreeSet<_> = HARNESSES.iter().map(|entry| entry.id).collect();
    assert_eq!(ids.len(), HARNESSES.len());
}

#[test]
fn muse_sets_experimental_acp_env() {
    let muse = catalogue::harness("muse").expect("muse entry");
    assert_eq!(muse.env, &[("MUSE_EXPERIMENTAL_ACP", "on")]);
}

#[test]
fn plain_acp_entry_defers_binary_args_and_env_to_profile() {
    let plain = catalogue::harness("acp").expect("plain acp entry");
    assert_eq!(plain.protocol, Protocol::Acp);
    assert_eq!(plain.binary, None);
    assert!(plain.args.is_empty());
    assert!(plain.env.is_empty());
    assert_eq!(plain.home, None);
}
