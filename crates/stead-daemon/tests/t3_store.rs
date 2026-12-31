//! The T3 store reader on synthetic T3 stores, which `fixtures/t3` generates.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use rusqlite::Connection;
use stead_daemon::t3_store::{
    self, Harness, Location, NativeSession, Overlay, ProviderInstance, PullRequest, T3Project,
    T3Read, T3Thread, TESTED_SCHEMA_VERSIONS, Worktree,
};
use stead_harness::NativeSessionId;

/// A scratch user home with a T3 `userdata` directory in it.
struct T3Home {
    root: PathBuf,
}

impl T3Home {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "steady-t3-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".t3/userdata")).unwrap();
        Self { root }
    }

    fn location(&self) -> Location {
        Location {
            userdata: self.root.join(".t3/userdata"),
            user_home: self.root.clone(),
        }
    }

    fn database(&self) -> PathBuf {
        self.location().userdata.join("statev2.sqlite")
    }

    fn settings(&self) -> PathBuf {
        self.location().userdata.join("settings.json")
    }

    /// Generates the store at `version`, with its settings, and returns the connection that wrote it, which is
    /// T3 still running for as long as it's kept.
    fn generate(&self, version: i64) -> Connection {
        let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/t3");
        fs::copy(fixtures.join("settings.json"), self.settings()).unwrap();
        let script = fixtures.join(format!("schema-{version}.sql"));
        let script = fs::read_to_string(&script)
            .unwrap_or_else(|error| panic!("{}: {error}", script.display()));
        let connection = Connection::open(self.database()).unwrap();
        connection.execute_batch(&script).unwrap();
        connection
    }

    fn read(&self) -> T3Read {
        t3_store::read(&self.location()).unwrap()
    }

    fn overlay(&self) -> Overlay {
        match self.read() {
            T3Read::Read(overlay) => overlay,
            other => panic!("expected an overlay, got {other:?}"),
        }
    }
}

impl Drop for T3Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn without_a_store_it_reports_not_found() {
    let home = T3Home::new();
    assert_eq!(home.read(), T3Read::NotFound);
    assert!(!home.database().exists(), "looking must not create a store");
}

#[test]
fn a_schema_it_was_not_tested_on_is_unsupported_with_a_notice_and_nothing_else() {
    for version in TESTED_SCHEMA_VERSIONS {
        let home = T3Home::new();
        home.generate(*version)
            .execute_batch("INSERT INTO effect_sql_migrations VALUES (100000, 'FromTheFuture')")
            .unwrap();
        let T3Read::Unsupported(unsupported) = home.read() else {
            panic!("expected unsupported");
        };
        assert_eq!(unsupported.found, Some(100_000));
        assert_eq!(
            unsupported.to_string(),
            "T3's store has schema version 100000, and this Steady was tested on 164, 185"
        );
    }

    // An untested version between tested ones is still rejected, not accepted by a range.
    let home = T3Home::new();
    home.generate(185)
        .execute_batch("DELETE FROM effect_sql_migrations WHERE migration_id = 185")
        .unwrap();
    let T3Read::Unsupported(unsupported) = home.read() else {
        panic!("expected unsupported");
    };
    assert_eq!(unsupported.found, Some(184));
    assert_eq!(
        unsupported.to_string(),
        "T3's store has schema version 184, and this Steady was tested on 164, 185"
    );
}

#[test]
fn schema_164_and_185_are_the_tested_versions() {
    assert_eq!(TESTED_SCHEMA_VERSIONS, &[164, 185]);
}

#[test]
fn a_store_that_records_no_schema_version_is_unsupported() {
    let home = T3Home::new();
    fs::write(home.database(), "").unwrap();
    let T3Read::Unsupported(unsupported) = home.read() else {
        panic!("expected unsupported");
    };
    assert_eq!(unsupported.found, None);
}

fn thread<'a>(overlay: &'a Overlay, id: &str) -> &'a T3Thread {
    overlay
        .threads
        .iter()
        .find(|thread| thread.id == id)
        .unwrap_or_else(|| panic!("no thread {id}"))
}

fn instance(id: &str, harness: Harness, home: impl Into<PathBuf>) -> ProviderInstance {
    ProviderInstance {
        id: id.to_owned(),
        harness,
        home: home.into(),
    }
}

fn session(driver: &str, harness: Option<Harness>, native_id: &str) -> NativeSession {
    NativeSession {
        driver: driver.to_owned(),
        instance: driver.to_owned(),
        harness,
        native_id: NativeSessionId::new(native_id),
    }
}

/// Runs `check` on the overlay of the fixture at every tested version.
fn on_each_version(check: impl Fn(&Overlay)) {
    for version in TESTED_SCHEMA_VERSIONS {
        let home = T3Home::new();
        let _t3 = home.generate(*version);
        let overlay = home.overlay();
        assert_eq!(overlay.schema_version, *version);
        check(&overlay);
    }
}

#[test]
fn a_thread_has_its_title_project_worktree_pin_and_pr_links() {
    on_each_version(|overlay| {
        let multi = thread(overlay, "thread-multi");
        assert_eq!(multi.title, "Add a login page");
        assert_eq!(
            multi.project,
            Some(T3Project {
                title: "Acme Web".to_owned(),
                root: "/made-up/acme-web".into(),
            })
        );
        assert_eq!(
            multi.worktree,
            Some(Worktree {
                path: "/made-up/worktrees/login".into(),
                branch: Some("feature/login".to_owned()),
            })
        );
        assert!(multi.pinned);
        assert!(!multi.archived);
        let link = |repository: &str, number| PullRequest {
            host: "git.example.test".to_owned(),
            repository: repository.to_owned(),
            number,
            url: format!("https://git.example.test/{repository}/pull/{number}"),
        };
        assert_eq!(
            multi.pull_requests,
            [link("acme/web", 7), link("acme/api", 12)]
        );

        let typo = thread(overlay, "thread-settled");
        assert_eq!(typo.worktree, None);
        assert!(!typo.pinned);
        assert_eq!(typo.pull_requests, []);
    });
}

#[test]
fn a_thread_has_its_native_sessions_in_order_and_each_only_once() {
    on_each_version(|overlay| {
        assert_eq!(
            thread(overlay, "thread-multi").sessions,
            [
                session("claudeAgent", Some(Harness::Claude), "claude-session-first"),
                session("antigravity", Some(Harness::Agy), "agy-conversation-second"),
            ]
        );
        assert_eq!(
            thread(overlay, "thread-provider-fork").sessions,
            [session("codex", Some(Harness::Codex), "codex-thread-fork")]
        );
        assert_eq!(
            thread(overlay, "thread-cursor").sessions,
            [session("cursor", None, "cursor-session")]
        );
    });
}

#[test]
fn a_subagent_thread_names_its_parent_and_is_not_a_fork() {
    on_each_version(|overlay| {
        let subagent = thread(overlay, "thread-subagent");
        assert_eq!(subagent.subagent_of.as_deref(), Some("thread-multi"));
        assert_eq!(subagent.forked_from, None);
        assert_eq!(subagent.sessions, []);
        let own = thread(overlay, "thread-subagent-own");
        assert_eq!(own.subagent_of.as_deref(), Some("thread-multi"));
        assert_eq!(
            own.sessions,
            [session(
                "antigravity",
                Some(Harness::Agy),
                "agy-conversation-child"
            )]
        );
    });
}

#[test]
fn a_fork_names_the_thread_it_was_forked_from() {
    on_each_version(|overlay| {
        for id in ["thread-fork", "thread-provider-fork"] {
            let fork = thread(overlay, id);
            assert_eq!(fork.forked_from.as_deref(), Some("thread-multi"), "{id}");
            assert_eq!(fork.subagent_of, None, "{id}");
        }
        assert_eq!(thread(overlay, "thread-multi").forked_from, None);
    });
}

#[test]
fn a_workflow_thread_says_whether_its_run_ended() {
    on_each_version(|overlay| {
        let ended = |id| thread(overlay, id).workflow_run_ended;
        assert_eq!(ended("thread-flow-ended"), Some(true));
        assert_eq!(ended("thread-flow-live"), Some(false));
        assert_eq!(ended("thread-multi"), None);
    });
}

#[test]
fn a_settled_or_archived_thread_is_archived() {
    on_each_version(|overlay| {
        let archived: Vec<&str> = overlay
            .threads
            .iter()
            .filter(|thread| thread.archived)
            .map(|thread| thread.id.as_str())
            .collect();
        assert_eq!(archived, ["thread-settled", "thread-archived"]);
    });
}

#[test]
fn every_thread_but_a_deleted_one_is_returned_oldest_first() {
    on_each_version(|overlay| {
        let ids: Vec<&str> = overlay
            .threads
            .iter()
            .map(|thread| thread.id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                "thread-multi",
                "thread-subagent",
                "thread-subagent-own",
                "thread-fork",
                "thread-provider-fork",
                "thread-flow-ended",
                "thread-flow-live",
                "thread-settled",
                "thread-archived",
                "thread-kept-active",
                "thread-acp",
                "thread-cursor",
            ]
        );
        assert!(overlay.problems.is_empty(), "{:?}", overlay.problems);
    });
}

#[test]
fn reading_changes_nothing_and_sees_what_a_running_t3_has_committed() {
    let home = T3Home::new();
    let t3 = home.generate(TESTED_SCHEMA_VERSIONS[0]);
    let before = fs::read(home.database()).unwrap();
    t3.execute_batch(
        "UPDATE orchestration_v2_projection_threads SET title = 'Renamed'
         WHERE thread_id = 'thread-multi'",
    )
    .unwrap();
    assert_eq!(thread(&home.overlay(), "thread-multi").title, "Renamed");
    // The write is still in T3's WAL, and reading didn't move it into the database.
    assert_eq!(fs::read(home.database()).unwrap(), before);
}

#[test]
fn what_it_cannot_make_sense_of_is_counted_and_the_rest_is_read() {
    let home = T3Home::new();
    home.generate(TESTED_SCHEMA_VERSIONS[0])
        .execute_batch(
            "UPDATE orchestration_v2_projection_threads SET payload_json = 'not json'
             WHERE thread_id = 'thread-settled';
             UPDATE orchestration_v2_projection_threads SET project_id = 'project-gone'
             WHERE thread_id = 'thread-archived';
             DELETE FROM workflow_runs WHERE run_id = 'run-done';
             UPDATE orchestration_v2_projection_threads
             SET payload_json = json_set(payload_json, '$.pullRequests[1].number', 'twelve')
             WHERE thread_id = 'thread-multi';",
        )
        .unwrap();
    let overlay = home.overlay();
    assert_eq!(thread(&overlay, "thread-settled").title, "Fix a typo");
    assert_eq!(thread(&overlay, "thread-archived").project, None);
    assert_eq!(
        thread(&overlay, "thread-flow-ended").workflow_run_ended,
        Some(false)
    );
    assert_eq!(thread(&overlay, "thread-multi").pull_requests.len(), 1);
    let problems: Vec<(&str, usize)> = overlay
        .problems
        .iter()
        .map(|(problem, count)| (*problem, *count))
        .collect();
    assert_eq!(
        problems,
        [
            ("a PR link lacks a host, repository, number or URL", 1),
            ("a thread's Project is missing", 1),
            ("a thread's payload is not JSON", 1),
            ("a thread's workflow Run is missing", 1),
        ]
    );
}

#[test]
fn each_provider_instance_has_its_harness_and_home() {
    let home = T3Home::new();
    let _t3 = home.generate(TESTED_SCHEMA_VERSIONS[0]);
    let user = |path: &str| home.root.join(path);
    // Each agy instance's home is named after the SHA-256 of its id.
    let agy = |sha256: &str| user(".t3/userdata/providers/antigravity").join(sha256);
    assert_eq!(
        home.overlay().instances,
        [
            instance("agy-acp-work", Harness::Agy, "/made-up/agy-acp"),
            instance(
                "agy-work",
                Harness::Agy,
                agy("b3df330cd1c917804029b268a89ac19f4a7b8292945fd289a84d347ad74154fb")
            ),
            // T3 has a default instance of its own drivers whether or not the settings
            // list it, and a Project's settings only turn an instance on or off.
            instance(
                "antigravity",
                Harness::Agy,
                agy("ac0a3dfd6dddb20962cecff6ee5fe65e19d3923be20e52c5ab52ff877f7e4c32")
            ),
            instance("claude-acp-work", Harness::Claude, "/made-up/claude-acp"),
            instance("claude-agent-local", Harness::Claude, user("claude-agent")),
            instance("claude-env", Harness::Claude, "/made-up/claude-env"),
            instance("claude-work", Harness::Claude, user("claude-work")),
            instance("claudeAgent", Harness::Claude, user(".claude")),
            instance("codex", Harness::Codex, user(".codex")),
            instance("codex-acp-work", Harness::Codex, "/made-up/codex-acp"),
            // T3 ignores `CODEX_HOME` for a Codex it manages.
            instance("codex-managed", Harness::Codex, user(".codex")),
            // A shadow home only holds its account's credentials; sessions stay in the
            // shared one.
            instance("codex-shadow", Harness::Codex, "/made-up/codex-shared"),
            instance("codex-shadow-env", Harness::Codex, "/made-up/codex-env"),
            // T3 finds the shared home itself, so under its own user's home.
            instance("codex-shadow-user", Harness::Codex, user(".codex")),
            instance("copilot-work", Harness::Copilot, "/made-up/copilot"),
            instance(
                "gemini-work",
                Harness::GeminiCli,
                "/made-up/gemini-user/.gemini"
            ),
            instance("githubCopilot", Harness::Copilot, user(".copilot")),
            instance("opencode", Harness::Opencode, user(".local/share/opencode")),
            // `~` is not expanded in this variable, and a relative one counts for nothing.
            instance(
                "opencode-tilde",
                Harness::Opencode,
                user(".local/share/opencode")
            ),
            instance(
                "opencode-work",
                Harness::Opencode,
                "/made-up/opencode-data/opencode"
            ),
            instance("pi", Harness::Pi, user(".pi/agent")),
            instance("pi-env", Harness::Pi, user("pi-env")),
            // pi expands `~` itself, to the home its instance runs in.
            instance("pi-env-user", Harness::Pi, "/made-up/other-user/pi-env"),
        ]
    );
}

#[test]
fn a_session_of_an_acp_instance_belongs_to_the_harness_the_instance_runs() {
    on_each_version(|overlay| {
        assert_eq!(
            thread(overlay, "thread-acp").sessions,
            [NativeSession {
                driver: "acpRegistry".to_owned(),
                instance: "copilot-work".to_owned(),
                harness: Some(Harness::Copilot),
                native_id: NativeSessionId::new("copilot-session"),
            }]
        );
    });
}

#[test]
fn settings_it_cannot_use_are_counted_and_the_threads_are_still_read() {
    let home = T3Home::new();
    let _t3 = home.generate(TESTED_SCHEMA_VERSIONS[0]);
    let ids = |overlay: &Overlay| -> Vec<String> {
        overlay.instances.iter().map(|i| i.id.clone()).collect()
    };
    let defaults = [
        "antigravity",
        "claudeAgent",
        "codex",
        "githubCopilot",
        "opencode",
        "pi",
    ];

    fs::remove_file(home.settings()).unwrap();
    let overlay = home.overlay();
    assert_eq!(ids(&overlay), defaults);
    assert!(overlay.problems.is_empty(), "{:?}", overlay.problems);

    fs::write(home.settings(), "{ not json").unwrap();
    let overlay = home.overlay();
    assert_eq!(ids(&overlay), defaults);
    assert_eq!(
        overlay
            .problems
            .get("T3's settings are not in the expected shape"),
        Some(&1)
    );
    assert!(!overlay.threads.is_empty());

    // T3 keeps a secret variable's value elsewhere.
    fs::write(
        home.settings(),
        r#"{"providerInstances": {"claudeAgent": {"driver": "claudeAgent",
            "environment": [{"name": "CLAUDE_CONFIG_DIR", "value": "", "sensitive": true}]}}}"#,
    )
    .unwrap();
    let overlay = home.overlay();
    assert_eq!(
        ids(&overlay),
        ["antigravity", "codex", "githubCopilot", "opencode", "pi"]
    );
    assert_eq!(
        overlay
            .problems
            .get("a provider instance's home is stored as a secret"),
        Some(&1)
    );

    // A shadow home shares the home `CODEX_HOME` names, so that one has to be known.
    fs::write(
        home.settings(),
        r#"{"providerInstances": {"codex": {"driver": "codex",
            "config": {"shadowHomePath": "~/codex-shadow"},
            "environment": [{"name": "CODEX_HOME", "value": "", "sensitive": true}]}}}"#,
    )
    .unwrap();
    let overlay = home.overlay();
    assert_eq!(
        ids(&overlay),
        [
            "antigravity",
            "claudeAgent",
            "githubCopilot",
            "opencode",
            "pi"
        ]
    );
    assert_eq!(
        overlay
            .problems
            .get("a provider instance's home is stored as a secret"),
        Some(&1)
    );
}

#[test]
fn a_secret_user_home_hides_only_the_pi_home_under_it() {
    let home = T3Home::new();
    let _t3 = home.generate(TESTED_SCHEMA_VERSIONS[0]);
    fs::write(
        home.settings(),
        r#"{"providerInstances": {
            "pi-absolute": {"driver": "pi", "environment": [
                {"name": "HOME", "value": "", "sensitive": true},
                {"name": "PI_CODING_AGENT_DIR", "value": "/made-up/pi-env"}]},
            "pi-tilde": {"driver": "pi", "environment": [
                {"name": "HOME", "value": "", "sensitive": true},
                {"name": "PI_CODING_AGENT_DIR", "value": "~/pi-env"}]}}}"#,
    )
    .unwrap();
    let overlay = home.overlay();
    let pi: Vec<_> = overlay
        .instances
        .into_iter()
        .filter(|i| i.id.starts_with("pi-"))
        .collect();
    assert_eq!(
        pi,
        [instance("pi-absolute", Harness::Pi, "/made-up/pi-env")]
    );
    assert_eq!(
        overlay
            .problems
            .get("a provider instance's home is stored as a secret"),
        Some(&1)
    );
}

#[test]
fn an_instance_whose_home_is_not_absolute_is_counted_and_left_out() {
    let home = T3Home::new();
    let _t3 = home.generate(TESTED_SCHEMA_VERSIONS[0]);
    fs::write(
        home.settings(),
        r#"{"providerInstances": {
            "copilot-work": {"driver": "acpRegistry",
                "config": {"agentId": "github-copilot-cli"},
                "environment": [{"name": "COPILOT_HOME", "value": "~/copilot"}]},
            "pi": {"driver": "pi",
                "environment": [{"name": "PI_CODING_AGENT_DIR", "value": "pi-env"}]}}}"#,
    )
    .unwrap();
    let overlay = home.overlay();
    let ids: Vec<_> = overlay.instances.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "antigravity",
            "claudeAgent",
            "codex",
            "githubCopilot",
            "opencode"
        ]
    );
    assert_eq!(
        overlay
            .problems
            .get("a provider instance's home is not an absolute path"),
        Some(&2)
    );
}

#[test]
fn its_summary_is_counts_and_nothing_from_the_store() {
    let home = T3Home::new();
    let _t3 = home.generate(TESTED_SCHEMA_VERSIONS[0]);
    assert_eq!(
        home.read().summary(),
        "T3 store: read at schema version 164
provider instances: 23 (Claude 5, Codex 6, agy 3, pi 3, opencode 3, Gemini CLI 1, Copilot 2)
Projects: 2
threads: 12
  pinned: 1
  archived: 2
  in a Worktree: 2
  with PR links: 1 (2 links)
  Forks: 2
  Subagent threads: 2 (1 with no native session)
  workflow threads: 2 (1 with an ended Run)
native sessions: 7
  threads with more than one: 1
  of no Harness Stead has: 1
problems: none
"
    );
}

#[test]
fn its_summary_lists_schema_problems() {
    let home = T3Home::new();
    home.generate(TESTED_SCHEMA_VERSIONS[0])
        .execute_batch(
            "UPDATE orchestration_v2_projection_threads SET payload_json = 'not json'
             WHERE thread_id IN ('thread-settled', 'thread-kept-active')",
        )
        .unwrap();
    let summary = home.read().summary();
    assert!(
        summary.ends_with("problems:\n  2 × a thread's payload is not JSON\n"),
        "{summary}"
    );
    assert_eq!(T3Home::new().read().summary(), "T3 store: not found\n");
}

#[test]
fn t3s_home_is_dot_t3_unless_t3code_home_says_otherwise() {
    let resolve = |variables: &[(&str, &str)]| {
        Location::resolve(
            |name| {
                let value = variables.iter().find(|(known, _)| *known == name);
                value.map(|(_, value)| value.into())
            },
            "/work".as_ref(),
        )
    };
    let location = |userdata: &str| {
        Some(Location {
            userdata: userdata.into(),
            user_home: "/home/me".into(),
        })
    };
    let home = ("HOME", "/home/me");
    assert_eq!(resolve(&[home]), location("/home/me/.t3/userdata"));
    for (t3code_home, userdata) in [
        ("  ", "/home/me/.t3/userdata"),
        ("/srv/t3", "/srv/t3/userdata"),
        ("~/t3", "/home/me/t3/userdata"),
        ("~", "/home/me/userdata"),
        ("t3", "/work/t3/userdata"),
    ] {
        assert_eq!(
            resolve(&[home, ("T3CODE_HOME", t3code_home)]),
            location(userdata),
            "{t3code_home:?}"
        );
    }
    assert_eq!(resolve(&[("T3CODE_HOME", "/srv/t3")]), None);
}

#[test]
fn schema_164_and_185_return_the_same_metadata() {
    let home_164 = T3Home::new();
    let _t3_164 = home_164.generate(164);
    let overlay_164 = home_164.overlay();

    let home_185 = T3Home::new();
    let _t3_185 = home_185.generate(185);
    let overlay_185 = home_185.overlay();

    let rel_instances = |home: &T3Home, overlay: &Overlay| {
        overlay
            .instances
            .iter()
            .map(|inst| {
                let path = inst
                    .home
                    .strip_prefix(&home.root)
                    .map(|rel| PathBuf::from("$HOME").join(rel))
                    .unwrap_or_else(|_| inst.home.clone());
                (inst.id.clone(), inst.harness, path)
            })
            .collect::<Vec<_>>()
    };

    assert_eq!(overlay_164.schema_version, 164);
    assert_eq!(overlay_185.schema_version, 185);
    assert_eq!(
        rel_instances(&home_164, &overlay_164),
        rel_instances(&home_185, &overlay_185)
    );
    assert_eq!(overlay_164.threads, overlay_185.threads);
    assert_eq!(overlay_164.problems, overlay_185.problems);
}

#[test]
fn a_session_of_the_built_in_github_copilot_driver_belongs_to_copilot() {
    let home = T3Home::new();
    home.generate(185)
        .execute_batch(
            "INSERT INTO orchestration_v2_projection_threads VALUES
                 ('thread-copilot-default', 'project-tools', 'Built-in Copilot',
                  '2030-01-01T15:00:00.000Z', NULL, NULL, '{\"worktreePath\": null}'),
                 ('thread-copilot-custom', 'project-tools', 'Custom Copilot',
                  '2030-01-01T16:00:00.000Z', NULL, NULL, '{\"worktreePath\": null}');
             INSERT INTO orchestration_v2_projection_provider_threads VALUES
                 ('pt-copilot-default', 'thread-copilot-default', 'githubCopilot',
                  'githubCopilot', 1,
                  '{\"createdAt\": \"2030-01-01T15:00:00.000Z\",
                    \"nativeThreadRef\": {\"nativeId\": \"copilot-builtin-default\"}}'),
                 ('pt-copilot-custom', 'thread-copilot-custom', 'githubCopilot',
                  'copilot-builtin-custom', 1,
                  '{\"createdAt\": \"2030-01-01T16:00:00.000Z\",
                    \"nativeThreadRef\": {\"nativeId\": \"copilot-builtin-custom\"}}');",
        )
        .unwrap();
    fs::write(
        home.settings(),
        r#"{"providerInstances": {"copilot-builtin-custom": {"driver": "githubCopilot",
            "environment": [{"name": "COPILOT_HOME", "value": "/made-up/copilot-builtin"}]}}}"#,
    )
    .unwrap();
    let overlay = home.overlay();
    assert!(overlay.instances.contains(&instance(
        "githubCopilot",
        Harness::Copilot,
        home.root.join(".copilot")
    )));
    assert!(overlay.instances.contains(&instance(
        "copilot-builtin-custom",
        Harness::Copilot,
        "/made-up/copilot-builtin"
    )));
    assert_eq!(
        thread(&overlay, "thread-copilot-default").sessions,
        [session(
            "githubCopilot",
            Some(Harness::Copilot),
            "copilot-builtin-default"
        )]
    );
    assert_eq!(
        thread(&overlay, "thread-copilot-custom").sessions,
        [NativeSession {
            driver: "githubCopilot".to_owned(),
            instance: "copilot-builtin-custom".to_owned(),
            harness: Some(Harness::Copilot),
            native_id: NativeSessionId::new("copilot-builtin-custom"),
        }]
    );
}

#[test]
fn an_instance_whose_home_is_secret_still_names_its_sessions_harness() {
    let home = T3Home::new();
    let _t3 = home.generate(TESTED_SCHEMA_VERSIONS[0]);
    fs::write(
        home.settings(),
        r#"{"providerInstances": {"copilot-work": {"driver": "acpRegistry",
            "config": {"agentId": "github-copilot-cli"},
            "environment": [{"name": "COPILOT_HOME", "value": "", "sensitive": true}]}}}"#,
    )
    .unwrap();
    let overlay = home.overlay();
    assert!(overlay.instances.iter().all(|i| i.id != "copilot-work"));
    assert_eq!(
        thread(&overlay, "thread-acp").sessions[0].harness,
        Some(Harness::Copilot)
    );
}
