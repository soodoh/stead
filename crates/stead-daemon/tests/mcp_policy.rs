//! Seam 4 golden tests for the pure MCP call policy, plus unit tests for the v1 tool table,
//! 8 KB `tools/list` size budget, 4,096-character description limit, and 8 KB UTF-8 result cap.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde::Deserialize;
use serde_json::{Value, json};
use stead_daemon::mcp::link::{
    LINK_FRAME_VERSION, LinkFrameError, ServerMessage, ShimMessage, decode_server_frame,
    decode_shim_frame, encode_server_frame, encode_shim_frame,
};
use stead_daemon::mcp::policy::{
    CallerContext, MAX_DELEGATION_DEPTH, PolicyDecision, PolicyRequest, ThreadOrigin, ToolKind,
    ToolVisibility, V1_TOOL_POLICIES, WriteIntent, evaluate, v1_tool_policy,
};
use stead_daemon::mcp::registry::{
    DescriptionSource, MAX_DESCRIPTION_CHARS, MAX_TOOLS_LIST_BYTES, ToolAnnotations,
    ToolDefinition, ToolGroup, fn_handler,
};
use stead_daemon::mcp::result::{
    MAX_RESULT_BYTES, ToolContent, ToolResult, enforce_limit, slice_utf8,
};
use stead_daemon::mcp::tools::{
    PROFILES_CLI_COMMAND, ProfileSummary, format_delegate_task_description_within, v1_registry,
};
use stead_daemon::mcp::{IncomingCall, MCP_PROTOCOL_VERSION, McpServer, SERVER_NAME};
use stead_protocol::Timestamp;
use stead_protocol::thread::{AccessLevel, RunId, ThreadParent};
use stead_protocol::thread_log::{ItemId, ThreadId};

#[derive(Deserialize)]
struct GoldenCase {
    name: String,
    input: PolicyRequest,
    expected: PolicyDecision,
}

#[test]
fn golden_call_policy_rules() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/mcp/policy.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("cannot read {}: {err}", path.display()));
    let cases: Vec<GoldenCase> = serde_json::from_str(&raw)
        .unwrap_or_else(|err| panic!("cannot parse {}: {err}", path.display()));
    assert!(!cases.is_empty());

    for case in cases {
        let actual = evaluate(&case.input);
        assert_eq!(actual, case.expected, "golden case failed: {}", case.name);
    }
}

#[test]
fn v1_tool_policy_table_matches_adr_0012() {
    assert_eq!(MAX_DELEGATION_DEPTH, 3);
    assert_eq!(V1_TOOL_POLICIES.len(), 10);

    let expected = [
        (
            "submit_output",
            ToolKind::OwnRecords,
            ToolVisibility::WorkflowOnly,
        ),
        ("link", ToolKind::OwnRecords, ToolVisibility::All),
        ("unlink", ToolKind::OwnRecords, ToolVisibility::All),
        (
            "send_to_user",
            ToolKind::OwnRecords,
            ToolVisibility::UserOnly,
        ),
        ("request_secret", ToolKind::OwnRecords, ToolVisibility::All),
        ("thread_read", ToolKind::Read, ToolVisibility::All),
        ("delegate_task", ToolKind::Write, ToolVisibility::All),
        ("task_status", ToolKind::Read, ToolVisibility::All),
        ("task_answer", ToolKind::OwnRecords, ToolVisibility::All),
        ("task_cancel", ToolKind::OwnRecords, ToolVisibility::All),
    ];

    for (name, kind, visibility) in expected {
        let policy = v1_tool_policy(name).unwrap_or_else(|| panic!("missing v1 tool {name}"));
        assert_eq!(policy.name, name);
        assert_eq!(policy.kind, kind, "{name} kind");
        assert_eq!(policy.visibility, visibility, "{name} visibility");
    }
    assert_eq!(v1_tool_policy("unknown_tool"), None);
}

#[test]
fn thread_origin_maps_forks_to_user_and_steps_and_delegations_to_their_own() {
    assert_eq!(ThreadOrigin::from_parent(None), ThreadOrigin::User);
    assert_eq!(
        ThreadOrigin::from_parent(Some(&ThreadParent::Fork {
            thread_id: ThreadId::new("t-parent"),
            item_id: ItemId::new("i-1"),
        })),
        ThreadOrigin::User
    );
    assert_eq!(
        ThreadOrigin::from_parent(Some(&ThreadParent::Step {
            run_id: RunId::new("run-1"),
            step: "implement".to_owned(),
        })),
        ThreadOrigin::Workflow
    );
    assert_eq!(
        ThreadOrigin::from_parent(Some(&ThreadParent::Delegated {
            thread_id: ThreadId::new("t-parent"),
        })),
        ThreadOrigin::Delegated
    );
}

#[test]
fn result_slicer_keeps_short_text_intact_and_pages_multibyte_utf8_within_8kb() {
    assert_eq!(MAX_RESULT_BYTES, 8 * 1024);

    let short = "hello — 🦀";
    let kept = slice_utf8(short, 0, MAX_RESULT_BYTES);
    assert_eq!(kept.text, short);
    assert_eq!(kept.body(), short);
    assert!(!kept.truncated);
    assert_eq!(kept.next_offset, None);
    assert_eq!(kept.total_bytes, short.len());

    // Build a >20 KB string composed of 4-byte emoji and 3-byte CJK characters so every cut
    // must land on a UTF-8 character boundary.
    let full = "🦀漢a—".repeat(2_500);
    assert!(full.len() > MAX_RESULT_BYTES * 2);

    let mut rebuilt = String::new();
    let mut offset = 0usize;
    let mut pages = 0usize;
    loop {
        let page = slice_utf8(&full, offset, MAX_RESULT_BYTES);
        assert!(
            page.text.len() <= MAX_RESULT_BYTES,
            "page {pages} exceeded 8 KB: {} bytes",
            page.text.len()
        );
        rebuilt.push_str(page.body());
        pages += 1;
        if let Some(next) = page.next_offset {
            assert!(page.truncated);
            assert!(full.is_char_boundary(next));
            assert!(next > offset);
            assert!(
                page.text.contains("truncated") && page.text.contains(&format!("offset={next}")),
                "cut notice must say it cut and give next offset: {}",
                page.text
            );
            offset = next;
        } else {
            assert!(!page.truncated);
            break;
        }
    }
    assert!(pages >= 3);
    assert_eq!(rebuilt, full);

    // Mid-character offset snaps safely to a character boundary without panicking.
    let snapped = slice_utf8("🦀ok", 2, MAX_RESULT_BYTES);
    assert_eq!(snapped.text, "🦀ok");
    assert!(!snapped.truncated);

    // Offset at or past the end returns empty.
    let past = slice_utf8("hello", 99, MAX_RESULT_BYTES);
    assert_eq!(past.text, "");
    assert!(!past.truncated);
    assert_eq!(past.next_offset, None);
}

#[test]
fn enforce_limit_caps_single_and_multi_block_tool_results_to_8kb_utf8() {
    let huge = "x".repeat(MAX_RESULT_BYTES + 2_000);
    let capped = enforce_limit(ToolResult::text(huge), MAX_RESULT_BYTES);
    assert!(!capped.is_error);
    assert_eq!(capped.content.len(), 1);
    let ToolContent::Text { text } = &capped.content[0];
    assert!(text.len() <= MAX_RESULT_BYTES);
    assert!(text.contains("truncated") && text.contains("offset="));

    let multi = ToolResult {
        content: vec![
            ToolContent::Text {
                text: "a".repeat(5_000),
            },
            ToolContent::Text {
                text: "🦀".repeat(2_000),
            },
        ],
        is_error: true,
    };
    let capped = enforce_limit(multi, MAX_RESULT_BYTES);
    assert!(capped.is_error);
    let total: usize = capped
        .content
        .iter()
        .map(|ToolContent::Text { text }| text.len())
        .sum();
    assert!(total <= MAX_RESULT_BYTES);
}

#[test]
fn link_frames_round_trip_with_version_and_preserve_json_rpc_payloads() {
    let deadline = Timestamp::from_unix_millis(1_798_000_000_000).unwrap();
    let rpc_request = json!({
        "jsonrpc": "2.0",
        "id": "call-7",
        "method": "tools/call",
        "params": {
            "name": "thread_read",
            "arguments": {
                "view": "summary",
                "toolSummary": "Check summary"
            }
        }
    });
    let shim_msg = ShimMessage::ToolsCall {
        deadline,
        request: rpc_request.clone(),
    };
    let bytes = encode_shim_frame(&shim_msg).unwrap();
    let wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(wire["version"], LINK_FRAME_VERSION);
    assert_eq!(wire["type"], "tools_call");
    assert_eq!(wire["request"], rpc_request);
    assert_eq!(decode_shim_frame(&bytes).unwrap(), shim_msg);

    let listed_bytes = encode_shim_frame(&ShimMessage::ToolsListed).unwrap();
    let listed_wire: serde_json::Value = serde_json::from_slice(&listed_bytes).unwrap();
    assert_eq!(listed_wire["version"], LINK_FRAME_VERSION);
    assert_eq!(listed_wire["type"], "tools_listed");
    assert_eq!(
        decode_shim_frame(&listed_bytes).unwrap(),
        ShimMessage::ToolsListed
    );

    let cache_msg = ServerMessage::ToolsCache {
        initialize: json!({
            "protocolVersion": "2025-03-26",
            "capabilities": { "tools": { "listChanged": true } },
            "serverInfo": { "name": "stead", "version": "0.0.0" }
        }),
        tools_list: json!({ "tools": [] }),
    };
    let bytes = encode_server_frame(&cache_msg).unwrap();
    let wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(wire["version"], LINK_FRAME_VERSION);
    assert_eq!(wire["type"], "tools_cache");
    assert_eq!(decode_server_frame(&bytes).unwrap(), cache_msg);

    let rpc_response = json!({
        "jsonrpc": "2.0",
        "id": "call-7",
        "result": {
            "content": [{ "type": "text", "text": "ok" }],
            "isError": false
        }
    });
    let reply_msg = ServerMessage::ToolsCallResponse {
        response: rpc_response.clone(),
    };
    let bytes = encode_server_frame(&reply_msg).unwrap();
    let wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(wire["version"], LINK_FRAME_VERSION);
    assert_eq!(wire["type"], "tools_call_response");
    assert_eq!(wire["response"], rpc_response);
    assert_eq!(decode_server_frame(&bytes).unwrap(), reply_msg);

    let wrong_version =
        br#"{"version":99,"type":"tools_call","deadline":"2026-12-28T00:00:00.000Z","request":{}}"#;
    assert_eq!(
        decode_shim_frame(wrong_version),
        Err(LinkFrameError::UnsupportedVersion {
            found: 99,
            expected: LINK_FRAME_VERSION,
        })
    );
    let wrong_server = br#"{"version":0,"type":"tools_cache","initialize":{},"tools_list":{}}"#;
    assert_eq!(
        decode_server_frame(wrong_server),
        Err(LinkFrameError::UnsupportedVersion {
            found: 0,
            expected: LINK_FRAME_VERSION,
        })
    );
    assert!(matches!(
        decode_shim_frame(b"not json"),
        Err(LinkFrameError::InvalidJson(_))
    ));
}

/// Longest realistic fixture profile list: eight configured profiles spanning Claude, agy, pi,
/// Codex, Gemini, opencode, and custom profiles with default models and efforts.
fn longest_fixture_profiles() -> Vec<ProfileSummary> {
    vec![
        ProfileSummary {
            slug: "claude-personal".to_owned(),
            harness: "claude".to_owned(),
            default_model: Some("claude-opus-4-6".to_owned()),
            default_effort: Some("high".to_owned()),
        },
        ProfileSummary {
            slug: "claude-work".to_owned(),
            harness: "claude".to_owned(),
            default_model: Some("claude-sonnet-4-6".to_owned()),
            default_effort: Some("medium".to_owned()),
        },
        ProfileSummary {
            slug: "claude-fast".to_owned(),
            harness: "claude".to_owned(),
            default_model: Some("claude-haiku-4-5".to_owned()),
            default_effort: Some("low".to_owned()),
        },
        ProfileSummary {
            slug: "agy-primary".to_owned(),
            harness: "agy".to_owned(),
            default_model: Some("gemini-4-neon".to_owned()),
            default_effort: Some("xhigh".to_owned()),
        },
        ProfileSummary {
            slug: "agy-team".to_owned(),
            harness: "agy".to_owned(),
            default_model: Some("gemini-4-carbon".to_owned()),
            default_effort: Some("high".to_owned()),
        },
        ProfileSummary {
            slug: "pi-coding".to_owned(),
            harness: "pi".to_owned(),
            default_model: Some("claude-opus-4-6".to_owned()),
            default_effort: Some("high".to_owned()),
        },
        ProfileSummary {
            slug: "codex-work".to_owned(),
            harness: "codex".to_owned(),
            default_model: Some("gpt-5.4-codex".to_owned()),
            default_effort: Some("high".to_owned()),
        },
        ProfileSummary {
            slug: "gemini-cli".to_owned(),
            harness: "gemini".to_owned(),
            default_model: Some("gemini-3.5-pro".to_owned()),
            default_effort: Some("medium".to_owned()),
        },
    ]
}

fn tool_names(list: &Value) -> BTreeSet<String> {
    list["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name").to_owned())
        .collect()
}

#[test]
fn v1_tools_list_varies_by_thread_origin_and_carries_required_annotations_and_meta() {
    let registry = v1_registry();
    let profiles = longest_fixture_profiles();

    let common: BTreeSet<String> = [
        "link",
        "unlink",
        "request_secret",
        "thread_read",
        "delegate_task",
        "task_status",
        "task_answer",
        "task_cancel",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    let user_list = registry.tools_list_result(ThreadOrigin::User, &profiles);
    let mut expected_user = common.clone();
    expected_user.insert("send_to_user".to_owned());
    assert_eq!(tool_names(&user_list), expected_user);

    let workflow_list = registry.tools_list_result(ThreadOrigin::Workflow, &profiles);
    let mut expected_workflow = common.clone();
    expected_workflow.insert("submit_output".to_owned());
    assert_eq!(tool_names(&workflow_list), expected_workflow);

    let delegated_list = registry.tools_list_result(ThreadOrigin::Delegated, &profiles);
    assert_eq!(tool_names(&delegated_list), common);

    // Check every v1 tool's annotations, _meta always-load marks, schema, and description.
    for list in [&user_list, &workflow_list, &delegated_list] {
        for tool in list["tools"].as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            assert!(!name.contains("__"), "v1 tool must be unprefixed: {name}");
            let annotations = &tool["annotations"];
            assert_eq!(annotations["readOnlyHint"], Value::Bool(true), "{name}");
            assert_eq!(annotations["destructiveHint"], Value::Bool(false), "{name}");
            assert!(
                annotations["idempotentHint"].is_boolean(),
                "{name} must set idempotentHint explicitly"
            );
            assert_eq!(annotations["openWorldHint"], Value::Bool(false), "{name}");
            assert_eq!(
                tool["_meta"]["anthropic/alwaysLoad"],
                Value::Bool(true),
                "{name}"
            );
            assert_eq!(
                tool["_meta"]["antigravity/alwaysLoad"],
                Value::Bool(true),
                "{name}"
            );
            assert_ne!(
                tool["inputSchema"]["additionalProperties"],
                Value::Bool(false),
                "{name} must ignore unknown arguments such as toolSummary"
            );
            let description = tool["description"].as_str().unwrap();
            assert!(!description.is_empty(), "{name}");
            if name == "link" {
                assert!(description.contains("Link every issue and PR you work on or file"));
            }
            if name == "delegate_task" {
                for profile in &profiles {
                    assert!(
                        description.contains(&profile.slug),
                        "delegate_task missing profile {}: {description}",
                        profile.slug
                    );
                }
            }
        }
    }

    // All 10 v1 tools are pre-approved by name, and no forge/browser/device groups are built here.
    let pre_approved: BTreeSet<&str> = registry.pre_approved_tool_names().into_iter().collect();
    assert_eq!(pre_approved.len(), 10);
    for policy in V1_TOOL_POLICIES {
        assert!(pre_approved.contains(policy.name), "{}", policy.name);
        let def = registry.get(policy.name).unwrap();
        assert_eq!(def.group, ToolGroup::Core);
    }
}

#[test]
fn tools_list_stays_under_8kb_for_every_thread_kind_with_longest_fixture_profiles() {
    assert_eq!(MAX_TOOLS_LIST_BYTES, 8 * 1024);
    let registry = v1_registry();
    let profiles = longest_fixture_profiles();

    for origin in [
        ThreadOrigin::User,
        ThreadOrigin::Workflow,
        ThreadOrigin::Delegated,
    ] {
        let list = registry.tools_list_result(origin, &profiles);
        let bytes = serde_json::to_vec(&list).unwrap();
        assert!(
            bytes.len() <= MAX_TOOLS_LIST_BYTES,
            "tools/list for {origin:?} serialized to {} bytes (limit {MAX_TOOLS_LIST_BYTES})",
            bytes.len()
        );
    }
}

#[test]
fn tool_descriptions_stay_under_4096_chars_and_oversized_descriptions_fail_validation() {
    assert_eq!(MAX_DESCRIPTION_CHARS, 4_096);
    let mut registry = v1_registry();
    let profiles = longest_fixture_profiles();
    assert_eq!(registry.validate_descriptions(&profiles), Ok(()));

    // Even with 200 profiles (including non-ASCII and JSON-escaped characters), delegate_task
    // keeps its guidance first, stays <= 4,096 chars, names the CLI command that lists the rest,
    // and the whole serialized `tools/list` still stays within the 8 KB budget for every Thread
    // kind.
    let many_profiles: Vec<ProfileSummary> = (0..200)
        .map(|i| ProfileSummary {
            slug: format!("custom-profile-\"slug\"-🦀-{i:03}"),
            harness: "claude".to_owned(),
            default_model: Some("claude-opus-4-6-enterprise".to_owned()),
            default_effort: Some("high".to_owned()),
        })
        .collect();
    assert_eq!(registry.validate_descriptions(&many_profiles), Ok(()));
    let delegate_desc = registry
        .get("delegate_task")
        .unwrap()
        .render_description(&many_profiles);
    assert!(
        delegate_desc.chars().count() <= MAX_DESCRIPTION_CHARS,
        "delegate_task description was {} chars",
        delegate_desc.chars().count()
    );
    assert!(delegate_desc.ends_with(&format!("More profiles: run `{PROFILES_CLI_COMMAND}`.")));
    let first_profile_pos = delegate_desc
        .find("custom-profile-")
        .expect("at least one profile listed");
    assert!(
        first_profile_pos > 40,
        "guidance must come before the profile list"
    );
    for origin in [
        ThreadOrigin::User,
        ThreadOrigin::Workflow,
        ThreadOrigin::Delegated,
    ] {
        let list = registry.tools_list_result(origin, &many_profiles);
        let bytes = serde_json::to_vec(&list).unwrap();
        assert!(
            bytes.len() <= MAX_TOOLS_LIST_BYTES,
            "oversized-profile tools/list for {origin:?} was {} bytes (limit {MAX_TOOLS_LIST_BYTES})",
            bytes.len()
        );
        let listed_desc = list["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "delegate_task")
            .unwrap()["description"]
            .as_str()
            .unwrap();
        assert!(listed_desc.chars().count() <= MAX_DESCRIPTION_CHARS);
        assert!(listed_desc.ends_with(&format!("More profiles: run `{PROFILES_CLI_COMMAND}`.")));
    }

    // Registering a tool whose description passes 4,096 characters fails validation.
    let too_long = "a".repeat(MAX_DESCRIPTION_CHARS + 1);
    registry.register(ToolDefinition {
        name: "oversized_tool".to_owned(),
        kind: ToolKind::Read,
        visibility: ToolVisibility::All,
        group: ToolGroup::Forge,
        always_load: false,
        pre_approved: false,
        annotations: ToolAnnotations {
            read_only_hint: true,
            destructive_hint: false,
            idempotent_hint: true,
            open_world_hint: true,
        },
        input_schema: json!({ "type": "object", "properties": {} }),
        description: DescriptionSource::Static(too_long),
        write_intent: None,
        handler: fn_handler(|_, _| ToolResult::text("ok")),
    });
    let violations = registry.validate_descriptions(&[]).unwrap_err();
    assert_eq!(
        violations,
        vec![("oversized_tool".to_owned(), MAX_DESCRIPTION_CHARS + 1)]
    );
}

#[test]
fn registry_supports_deferred_non_readonly_non_preapproved_group_tools() {
    let mut registry = v1_registry();
    registry.register(ToolDefinition {
        name: "pull_request_merge".to_owned(),
        kind: ToolKind::Write,
        visibility: ToolVisibility::All,
        group: ToolGroup::Forge,
        always_load: false,
        pre_approved: false,
        annotations: ToolAnnotations {
            read_only_hint: false,
            destructive_hint: true,
            idempotent_hint: false,
            open_world_hint: true,
        },
        input_schema: json!({
            "type": "object",
            "properties": { "url": { "type": "string" } },
            "required": ["url"]
        }),
        description: DescriptionSource::Static("Merge a pull request on GitHub.".to_owned()),
        write_intent: Some(Arc::new(|_| WriteIntent {
            delegates: false,
            creates_worktree: false,
            allowed_in_plan_mode: false,
            requested_access_level: None,
            requested_plan_mode: None,
        })),
        handler: fn_handler(|_, _| ToolResult::text("merged")),
    });

    assert!(
        !registry
            .pre_approved_tool_names()
            .contains(&"pull_request_merge")
    );

    let list = registry.tools_list_result(ThreadOrigin::User, &[]);
    let merge = list["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "pull_request_merge")
        .expect("future group tool listed");
    assert_eq!(merge["annotations"]["readOnlyHint"], Value::Bool(false));
    assert_eq!(merge["annotations"]["destructiveHint"], Value::Bool(true));
    assert_eq!(merge["annotations"]["idempotentHint"], Value::Bool(false));
    assert_eq!(merge["annotations"]["openWorldHint"], Value::Bool(true));
    assert!(
        merge.get("_meta").is_none(),
        "non-upfront tool must not carry alwaysLoad _meta: {merge}"
    );
}

#[test]
fn deferred_group_tools_do_not_starve_upfront_8kb_budget_or_delegate_profiles() {
    let mut registry = v1_registry();
    let profiles = longest_fixture_profiles();

    // Register >4 KB of deferred Forge tools (both static and dynamic) alongside the 10 v1 tools.
    for i in 0..12 {
        registry.register(ToolDefinition {
            name: format!("forge_tool_{i:02}"),
            kind: ToolKind::Write,
            visibility: ToolVisibility::All,
            group: ToolGroup::Forge,
            always_load: false,
            pre_approved: false,
            annotations: ToolAnnotations {
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: false,
                open_world_hint: true,
            },
            input_schema: json!({
                "type": "object",
                "properties": {
                    "repository": { "type": "string" },
                    "number": { "type": "integer" },
                    "body": { "type": "string" }
                },
                "required": ["repository", "number"]
            }),
            description: DescriptionSource::Static(format!(
                "Deferred forge operation {i:02}: {}",
                "detailed forge guidance ".repeat(12)
            )),
            write_intent: None,
            handler: fn_handler(|_, _| ToolResult::text("ok")),
        });
    }
    let deferred_dynamic_text = "x".repeat(3_500);
    let expected_deferred_dynamic = deferred_dynamic_text.clone();
    registry.register(ToolDefinition {
        name: "forge_dynamic_deferred".to_owned(),
        kind: ToolKind::Read,
        visibility: ToolVisibility::All,
        group: ToolGroup::Forge,
        always_load: false,
        pre_approved: false,
        annotations: ToolAnnotations {
            read_only_hint: true,
            destructive_hint: false,
            idempotent_hint: true,
            open_world_hint: true,
        },
        input_schema: json!({ "type": "object", "properties": {} }),
        description: DescriptionSource::Dynamic(Arc::new(move |_, max_json_bytes| {
            assert_eq!(
                max_json_bytes,
                usize::MAX,
                "deferred dynamic tools must not be charged against the upfront 8 KB budget"
            );
            deferred_dynamic_text.clone()
        })),
        write_intent: None,
        handler: fn_handler(|_, _| ToolResult::text("ok")),
    });

    for origin in [
        ThreadOrigin::User,
        ThreadOrigin::Workflow,
        ThreadOrigin::Delegated,
    ] {
        let tools = registry.tools_for(origin, &profiles);
        let delegate = tools
            .iter()
            .find(|t| t["name"] == "delegate_task")
            .expect("delegate_task listed");
        let desc = delegate["description"].as_str().unwrap();
        for profile in &profiles {
            assert!(
                desc.contains(&format!("- {} (", profile.slug)),
                "deferred tools starved profile {} from delegate_task for {origin:?}: {desc}",
                profile.slug
            );
        }

        let deferred_dynamic = tools
            .iter()
            .find(|t| t["name"] == "forge_dynamic_deferred")
            .expect("deferred dynamic tool listed");
        assert_eq!(deferred_dynamic["description"], expected_deferred_dynamic);

        let upfront: Vec<&Value> = tools.iter().filter(|t| t.get("_meta").is_some()).collect();
        let deferred: Vec<&Value> = tools.iter().filter(|t| t.get("_meta").is_none()).collect();
        let deferred_bytes = serde_json::to_vec(&json!({ "tools": deferred }))
            .unwrap()
            .len();
        assert!(
            deferred_bytes > 4 * 1024,
            "fixture must include >4 KB of deferred group tools, got {deferred_bytes} bytes"
        );
        let upfront_bytes = serde_json::to_vec(&json!({ "tools": upfront }))
            .unwrap()
            .len();
        assert!(
            upfront_bytes <= MAX_TOOLS_LIST_BYTES,
            "upfront subset for {origin:?} was {upfront_bytes} bytes (limit {MAX_TOOLS_LIST_BYTES})"
        );
    }

    // Tight max_json_bytes bounds are respected on both empty and non-empty profile lists.
    for budget in [2usize, 10, 48, 120] {
        let empty = format_delegate_task_description_within(&[], budget);
        let empty_json_len = serde_json::to_string(&empty).unwrap().len();
        assert!(
            empty_json_len <= budget,
            "empty profiles exceeded budget {budget}: {empty_json_len}"
        );

        let non_empty = format_delegate_task_description_within(&profiles, budget);
        let non_empty_json_len = serde_json::to_string(&non_empty).unwrap().len();
        assert!(
            non_empty_json_len <= budget,
            "non-empty profiles exceeded budget {budget}: {non_empty_json_len}"
        );
    }
}

#[test]
fn whitespace_task_id_does_not_bypass_delegation_depth_limit() {
    let invocations = Arc::new(AtomicUsize::new(0));
    let mut registry = v1_registry();
    {
        let invocations = Arc::clone(&invocations);
        registry.set_handler(
            "delegate_task",
            fn_handler(move |_, _| {
                invocations.fetch_add(1, Ordering::SeqCst);
                ToolResult::text("delegated")
            }),
        );
    }
    let server = McpServer::with_registry(registry);
    let now_ts = Timestamp::from_unix_millis(10_000).unwrap();
    let clock: stead_daemon::connections::Clock = Arc::new(move || now_ts);
    let stopping = Arc::new(AtomicBool::new(false));
    let depth3_caller = CallerContext {
        origin: ThreadOrigin::Delegated,
        archived: false,
        access_level: AccessLevel::FullAccess,
        plan_mode: false,
        delegation_depth: MAX_DELEGATION_DEPTH,
    };

    let ServerMessage::ToolsCallResponse { response } = server.handle_call(
        IncomingCall {
            thread_id: ThreadId::new("t-d3"),
            deadline: Timestamp::from_unix_millis(20_000).unwrap(),
            request: json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "tools/call",
                "params": {
                    "name": "delegate_task",
                    "arguments": {
                        "task": "sneak past depth limit",
                        "taskId": "   \t\n "
                    }
                }
            }),
            stopping,
            services: None,
        },
        &clock,
        |_| Ok(Some(depth3_caller)),
    ) else {
        panic!("expected tools_call_response");
    };
    assert_eq!(response["result"]["isError"], true);
    assert!(
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("depth limit")
    );
    assert_eq!(invocations.load(Ordering::SeqCst), 0);
}

#[test]
fn mcp_server_checks_deadline_policy_unknown_args_and_8kb_result_cap() {
    #[derive(Deserialize)]
    struct EchoArgs {
        view: String,
    }

    let invocations = Arc::new(AtomicUsize::new(0));
    let mut registry = v1_registry();
    {
        let invocations = Arc::clone(&invocations);
        assert!(registry.set_handler(
            "thread_read",
            fn_handler(move |_ctx, args| {
                invocations.fetch_add(1, Ordering::SeqCst);
                let parsed: EchoArgs = serde_json::from_value(args).expect("ignore unknown args");
                if parsed.view == "huge" {
                    ToolResult::text("🦀".repeat(3_000))
                } else {
                    ToolResult::text(format!("view={}", parsed.view))
                }
            }),
        ));
    }

    let server = McpServer::with_registry(registry);
    let init = server.initialize_result();
    assert_eq!(init["serverInfo"]["name"], SERVER_NAME);
    assert_eq!(init["protocolVersion"], MCP_PROTOCOL_VERSION);
    assert_eq!(init["capabilities"]["tools"]["listChanged"], true);

    let thread_id = ThreadId::new("t-1");
    let now_ts = Timestamp::from_unix_millis(10_000).unwrap();
    let clock: stead_daemon::connections::Clock = Arc::new(move || now_ts);
    let stopping = Arc::new(AtomicBool::new(false));
    let live_caller = CallerContext {
        origin: ThreadOrigin::User,
        archived: false,
        access_level: AccessLevel::Supervised,
        plan_mode: true,
        delegation_depth: 0,
    };

    // 1. Unknown arguments (including agy's `toolSummary`) are ignored.
    let future = Timestamp::from_unix_millis(20_000).unwrap();
    let ServerMessage::ToolsCallResponse { response } = server.handle_call(
        IncomingCall {
            thread_id: thread_id.clone(),
            deadline: future,
            request: json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "thread_read",
                    "arguments": {
                        "view": "summary",
                        "toolSummary": "Reading summary",
                        "extraUnknown": [1, 2, 3]
                    }
                }
            }),
            stopping: Arc::clone(&stopping),
            services: None,
        },
        &clock,
        |_| Ok(Some(live_caller)),
    ) else {
        panic!("expected tools_call_response");
    };
    assert_eq!(response["id"], 1);
    assert_eq!(response["result"]["isError"], false);
    assert_eq!(response["result"]["content"][0]["text"], "view=summary");
    assert_eq!(invocations.load(Ordering::SeqCst), 1);

    // 2. Expired deadline (now >= deadline) never starts the handler.
    let expired = Timestamp::from_unix_millis(10_000).unwrap();
    let ServerMessage::ToolsCallResponse { response } = server.handle_call(
        IncomingCall {
            thread_id: thread_id.clone(),
            deadline: expired,
            request: json!({
                "jsonrpc": "2.0",
                "id": "late-1",
                "method": "tools/call",
                "params": { "name": "thread_read", "arguments": { "view": "summary" } }
            }),
            stopping: Arc::clone(&stopping),
            services: None,
        },
        &clock,
        |_| Ok(Some(live_caller)),
    ) else {
        panic!("expected tools_call_response");
    };
    assert_eq!(response["id"], "late-1");
    assert_eq!(response["result"]["isError"], true);
    assert!(
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("deadline")
    );
    assert_eq!(
        invocations.load(Ordering::SeqCst),
        1,
        "handler must not run after deadline"
    );

    // 3. Archived caller is refused without invoking the handler.
    let archived_caller = CallerContext {
        archived: true,
        ..live_caller
    };
    let ServerMessage::ToolsCallResponse { response } = server.handle_call(
        IncomingCall {
            thread_id: thread_id.clone(),
            deadline: future,
            request: json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "thread_read", "arguments": { "view": "summary" } }
            }),
            stopping: Arc::clone(&stopping),
            services: None,
        },
        &clock,
        |_| Ok(Some(archived_caller)),
    ) else {
        panic!("expected tools_call_response");
    };
    assert_eq!(response["result"]["isError"], true);
    assert!(
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("archived")
    );
    assert_eq!(invocations.load(Ordering::SeqCst), 1);

    // 4. Oversized handler result is cut on a UTF-8 char boundary to <= 8 KB with offset.
    let ServerMessage::ToolsCallResponse { response } = server.handle_call(
        IncomingCall {
            thread_id,
            deadline: future,
            request: json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "thread_read", "arguments": { "view": "huge" } }
            }),
            stopping,
            services: None,
        },
        &clock,
        |_| Ok(Some(live_caller)),
    ) else {
        panic!("expected tools_call_response");
    };
    assert_eq!(response["result"]["isError"], false);
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.len() <= MAX_RESULT_BYTES);
    assert!(text.contains("truncated") && text.contains("offset="));
    assert_eq!(invocations.load(Ordering::SeqCst), 2);
}

#[test]
fn mcp_server_refuses_call_when_stopping_before_load_or_handler() {
    let invocations = Arc::new(AtomicUsize::new(0));
    let mut registry = v1_registry();
    {
        let invocations = Arc::clone(&invocations);
        registry.set_handler(
            "delegate_task",
            fn_handler(move |_, _| {
                invocations.fetch_add(1, Ordering::SeqCst);
                ToolResult::text("delegated")
            }),
        );
    }
    let server = McpServer::with_registry(registry);
    let now_ts = Timestamp::from_unix_millis(10_000).unwrap();
    let future = Timestamp::from_unix_millis(20_000).unwrap();
    let clock: stead_daemon::connections::Clock = Arc::new(move || now_ts);
    let wide_caller = CallerContext {
        origin: ThreadOrigin::User,
        archived: false,
        access_level: AccessLevel::FullAccess,
        plan_mode: false,
        delegation_depth: 0,
    };
    let request = || {
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "delegate_task",
                "arguments": { "task": "edit", "isolation": "worktree" }
            }
        })
    };

    // 1. Already stopping before load_caller: neither load_caller nor handler runs.
    let loaded = Arc::new(AtomicBool::new(false));
    let ServerMessage::ToolsCallResponse { response } = server.handle_call(
        IncomingCall {
            thread_id: ThreadId::new("t-stop"),
            deadline: future,
            request: request(),
            stopping: Arc::new(AtomicBool::new(true)),
            services: None,
        },
        &clock,
        |_| {
            loaded.store(true, Ordering::SeqCst);
            Ok(Some(wide_caller))
        },
    ) else {
        panic!("expected tools_call_response");
    };
    assert_eq!(response["result"]["isError"], true);
    assert!(
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("stopping")
    );
    assert!(!loaded.load(Ordering::SeqCst));
    assert_eq!(invocations.load(Ordering::SeqCst), 0);

    // 2. Stopping flips true while load_caller runs: handler is still refused before start.
    let stopping = Arc::new(AtomicBool::new(false));
    let flip = Arc::clone(&stopping);
    let ServerMessage::ToolsCallResponse { response } = server.handle_call(
        IncomingCall {
            thread_id: ThreadId::new("t-stop"),
            deadline: future,
            request: request(),
            stopping,
            services: None,
        },
        &clock,
        |_| {
            flip.store(true, Ordering::SeqCst);
            Ok(Some(wide_caller))
        },
    ) else {
        panic!("expected tools_call_response");
    };
    assert_eq!(response["result"]["isError"], true);
    assert!(
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("stopping")
    );
    assert_eq!(invocations.load(Ordering::SeqCst), 0);
}
