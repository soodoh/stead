use stead_daemon::prices::{ModelPrice, lookup};

#[test]
fn exact_match_returns_all_four_per_token_prices() {
    assert_eq!(
        lookup("claude-haiku-5-5"),
        Some(ModelPrice {
            input: 1e-7,
            cache_read: Some(1e-8),
            cache_write: Some(1.25e-7),
            output: 5e-7,
        })
    );
    assert_eq!(
        lookup("gpt-4o"),
        Some(ModelPrice {
            input: 2.5e-6,
            cache_read: Some(1.25e-6),
            cache_write: None,
            output: 1e-5,
        })
    );
}

#[test]
fn strips_provider_prefixes_when_no_exact_match_exists() {
    assert_eq!(
        lookup("anthropic/claude-haiku-5-5"),
        lookup("claude-haiku-5-5")
    );
    assert_eq!(lookup("openrouter/openai/gpt-6-luna"), lookup("gpt-6-luna"));
    assert_eq!(
        lookup("bedrock/anthropic.claude-sonnet-4-5-20250929-v1:0"),
        lookup("anthropic.claude-sonnet-4-5-20250929-v1:0")
    );
    // An exact provider-prefixed entry takes precedence over stripping.
    assert_eq!(
        lookup("aihubmix/command-a-plus-05-2026"),
        Some(ModelPrice {
            input: 2.5e-6,
            cache_read: None,
            cache_write: None,
            output: 1e-5,
        })
    );
    assert_ne!(
        lookup("aihubmix/command-a-plus-05-2026"),
        lookup("command-a-plus-05-2026")
    );
    // Degenerate leading or trailing slashes do not match.
    assert_eq!(lookup("/claude-haiku-5-5"), None);
    assert_eq!(lookup("claude-haiku-5-5/"), None);
}

#[test]
fn strips_date_suffixes_and_prefers_provider_match_over_bare_fallback() {
    assert_eq!(lookup("gpt-4o-2026-01-15"), lookup("gpt-4o"));
    assert_eq!(
        lookup("claude-haiku-5-5-20260115"),
        lookup("claude-haiku-5-5")
    );
    assert_eq!(
        lookup("claude-sonnet-4-5@20260115"),
        lookup("claude-sonnet-4-5")
    );
    assert_eq!(
        lookup("anthropic/claude-sonnet-4-5-20260115"),
        lookup("claude-sonnet-4-5")
    );
    assert_eq!(
        lookup("openrouter/openai/gpt-4o-2026-01-15"),
        lookup("gpt-4o")
    );
    // Preserving the provider prefix when stripping a date suffix beats dropping both,
    // even when a dated bare entry exists.
    assert_eq!(
        lookup("aihubmix/claude-haiku-4-5-20251001"),
        lookup("aihubmix/claude-haiku-4-5")
    );
    assert_ne!(
        lookup("aihubmix/claude-haiku-4-5-20251001"),
        lookup("claude-haiku-4-5-20251001")
    );
    assert_eq!(
        lookup("aihubmix/command-a-plus-05-2026-20260115"),
        lookup("aihubmix/command-a-plus-05-2026")
    );
    // Invalid dates and bare date strings do not strip.
    assert_eq!(lookup("gpt-4o-2026-13-01"), None);
    assert_eq!(lookup("gpt-4o-2026-00-10"), None);
    assert_eq!(lookup("gpt-4o-2026-01-32"), None);
    assert_eq!(lookup("gpt-4o-20261301"), None);
    assert_eq!(lookup("-20260115"), None);
}

#[test]
fn unknown_model_returns_no_price() {
    assert_eq!(lookup(""), None);
    assert_eq!(lookup("no-such-model"), None);
    assert_eq!(
        lookup("openrouter/no-such-org/no-such-model-2026-01-15"),
        None
    );
    assert_eq!(lookup("modèle-inconnu-20260115"), None);
    assert_eq!(lookup("sample_spec"), None);
}
