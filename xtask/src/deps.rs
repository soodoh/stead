//! `cargo xtask check-deps`: the allowed edges between workspace crates (ADR 0014).

use serde_json::Value;

/// Each workspace crate and the workspace crates it may depend on.
///
/// The client side (`stead-cli`, `stead-client`) never links Steady's internals, and
/// `stead-protocol`, `stead-harness`, `stead-vt` and `stead-engine` depend on no other
/// workspace crate. Any crate may take `stead-fake-harness` as a dev-dependency, and
/// none as a normal or build dependency. Widening an edge ADR 0014 doesn't mention is a
/// reviewed change to this table.
const ALLOWED: &[(&str, &[&str])] = &[
    ("stead-protocol", &[]),
    ("stead-harness", &[]),
    ("stead-vt", &[]),
    ("stead-engine", &[]),
    ("stead-client", &["stead-protocol"]),
    ("stead-cli", &["stead-client", "stead-protocol", "stead-vt"]),
    // The PTY holder runs stead-vt; its spawn spec stays independent of stead-harness.
    ("stead-holder", &["stead-vt"]),
    // Companion macOS notification helper behind Stead Notifier.app.
    ("stead-notifier", &["stead-protocol"]),
    // Steady uses stead-client for remote notification subscriptions and its own tests.
    (
        "stead-daemon",
        &[
            "stead-client",
            "stead-engine",
            "stead-harness",
            "stead-holder",
            "stead-protocol",
        ],
    ),
    ("stead-fake-harness", &[]),
    // `cargo xtask gen-ts` generates the TypeScript types from the wire types, and
    // `cargo xtask record-harness` records through the harness adapters.
    ("xtask", &["stead-harness", "stead-protocol"]),
];

/// Returns one message per workspace dependency edge that ADR 0014 does not allow,
/// given the JSON from `cargo metadata --no-deps --format-version 1`.
pub fn violations(metadata: &Value) -> Vec<String> {
    let mut found = Vec::new();
    for package in metadata["packages"].as_array().into_iter().flatten() {
        let name = package["name"].as_str().unwrap_or_default();
        let Some((_, allowed)) = ALLOWED.iter().find(|(crate_name, _)| *crate_name == name) else {
            found.push(format!(
                "{name} has no entry in ALLOWED in xtask/src/deps.rs; add one"
            ));
            continue;
        };
        for dep in package["dependencies"].as_array().into_iter().flatten() {
            if dep["path"].is_null() {
                continue;
            }
            let dep_name = dep["name"].as_str().unwrap_or_default();
            // A crate's dev-dependency on itself, to turn on a feature for its own tests,
            // is no edge between crates.
            let on_itself_for_tests = dep_name == name && dep["kind"] == "dev";
            // Any crate may run the scriptable fake harness in its tests, never outside dev-dependencies.
            let fake_harness_for_tests = dep_name == "stead-fake-harness" && dep["kind"] == "dev";
            if !on_itself_for_tests && !fake_harness_for_tests && !allowed.contains(&dep_name) {
                found.push(format!(
                    "{name} may not depend on {dep_name} (allowed: {})",
                    describe_allowed(allowed)
                ));
            }
        }
    }
    found
}

fn describe_allowed(crates: &[&str]) -> String {
    if crates.is_empty() {
        "no workspace crates".to_owned()
    } else {
        crates.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::violations;
    use serde_json::{Value, json};

    /// A `cargo metadata --no-deps` document with the given packages. Workspace
    /// dependencies carry a `path`.
    fn metadata(packages: &[(&str, &[&str])]) -> Value {
        let packages: Vec<Value> = packages
            .iter()
            .map(|(name, deps)| {
                let deps: Vec<Value> = deps
                    .iter()
                    .map(|dep| json!({ "name": dep, "path": format!("/repo/crates/{dep}") }))
                    .collect();
                json!({ "name": name, "dependencies": deps })
            })
            .collect();
        json!({ "packages": packages })
    }

    /// A `cargo metadata --no-deps` document where every named package carries one
    /// workspace dependency of the given `kind`.
    fn metadata_with_kind(packages: &[&str], dep: &str, kind: &Value) -> Value {
        let packages: Vec<Value> = packages
            .iter()
            .map(|name| {
                json!({
                    "name": name,
                    "dependencies": [{
                        "name": dep,
                        "path": format!("/repo/crates/{dep}"),
                        "kind": kind,
                    }],
                })
            })
            .collect();
        json!({ "packages": packages })
    }

    #[test]
    fn the_client_side_may_not_link_steady() {
        let found = violations(&metadata(&[
            ("stead-cli", &["stead-daemon"]),
            ("stead-daemon", &[]),
        ]));
        assert_eq!(
            found,
            [
                "stead-cli may not depend on stead-daemon (allowed: stead-client, stead-protocol, stead-vt)"
            ]
        );
    }

    #[test]
    fn a_crate_may_depend_on_itself_for_its_tests() {
        let protocol =
            |kind: Value| metadata_with_kind(&["stead-protocol"], "stead-protocol", &kind);
        assert!(violations(&protocol(json!("dev"))).is_empty());
        assert_eq!(
            violations(&protocol(Value::Null)),
            ["stead-protocol may not depend on stead-protocol (allowed: no workspace crates)"]
        );
    }

    #[test]
    fn a_new_crate_must_declare_its_allowed_edges() {
        let found = violations(&metadata(&[("stead-new", &[])]));
        assert_eq!(
            found,
            ["stead-new has no entry in ALLOWED in xtask/src/deps.rs; add one"]
        );
    }

    #[test]
    fn stead_holder_may_depend_on_stead_vt_and_not_stead_harness() {
        assert!(
            violations(&metadata(&[
                ("stead-holder", &["stead-vt"]),
                ("stead-vt", &[]),
            ]))
            .is_empty()
        );
        assert_eq!(
            violations(&metadata(&[
                ("stead-holder", &["stead-harness"]),
                ("stead-harness", &[]),
            ])),
            ["stead-holder may not depend on stead-harness (allowed: stead-vt)"]
        );
    }

    #[test]
    fn steady_may_depend_on_stead_client_alongside_its_existing_edges() {
        assert!(
            violations(&metadata(&[(
                "stead-daemon",
                &[
                    "stead-client",
                    "stead-engine",
                    "stead-harness",
                    "stead-holder",
                    "stead-protocol",
                ],
            )]))
            .is_empty()
        );
        assert_eq!(
            violations(&metadata(&[("stead-daemon", &["stead-cli"])])),
            [
                "stead-daemon may not depend on stead-cli (allowed: stead-client, stead-engine, stead-harness, stead-holder, stead-protocol)"
            ]
        );
    }

    #[test]
    fn stead_notifier_may_depend_only_on_stead_protocol() {
        assert!(
            violations(&metadata(&[
                ("stead-notifier", &["stead-protocol"]),
                ("stead-protocol", &[]),
            ]))
            .is_empty()
        );
        assert_eq!(
            violations(&metadata(&[
                ("stead-notifier", &["stead-daemon"]),
                ("stead-daemon", &[]),
            ])),
            ["stead-notifier may not depend on stead-daemon (allowed: stead-protocol)"]
        );
    }

    #[test]
    fn any_crate_may_depend_on_stead_fake_harness_only_for_its_tests() {
        let crates = [
            "stead-protocol",
            "stead-harness",
            "stead-vt",
            "stead-engine",
            "stead-client",
            "stead-cli",
            "stead-holder",
            "stead-notifier",
            "stead-daemon",
            "stead-fake-harness",
            "xtask",
        ];
        let with_fake_harness =
            |kind: Value| metadata_with_kind(&crates, "stead-fake-harness", &kind);
        assert!(violations(&with_fake_harness(json!("dev"))).is_empty());
        let expected = [
            "stead-protocol may not depend on stead-fake-harness (allowed: no workspace crates)",
            "stead-harness may not depend on stead-fake-harness (allowed: no workspace crates)",
            "stead-vt may not depend on stead-fake-harness (allowed: no workspace crates)",
            "stead-engine may not depend on stead-fake-harness (allowed: no workspace crates)",
            "stead-client may not depend on stead-fake-harness (allowed: stead-protocol)",
            "stead-cli may not depend on stead-fake-harness (allowed: stead-client, stead-protocol, stead-vt)",
            "stead-holder may not depend on stead-fake-harness (allowed: stead-vt)",
            "stead-notifier may not depend on stead-fake-harness (allowed: stead-protocol)",
            "stead-daemon may not depend on stead-fake-harness (allowed: stead-client, stead-engine, stead-harness, stead-holder, stead-protocol)",
            "stead-fake-harness may not depend on stead-fake-harness (allowed: no workspace crates)",
            "xtask may not depend on stead-fake-harness (allowed: stead-harness, stead-protocol)",
        ];
        assert_eq!(violations(&with_fake_harness(Value::Null)), expected);
        assert_eq!(violations(&with_fake_harness(json!("build"))), expected);
    }
}
