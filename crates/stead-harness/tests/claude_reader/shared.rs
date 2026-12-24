//! The checks every session reader has to pass, on a handwritten home that has a bit of
//! everything. `tests/readers.rs` runs them on the recorded one.

use serde_json::json;
use stead_harness::reader::SessionReader;

use crate::home::{
    Home, SESSION, after, command_output, meta, prompt, queued, subagent_record, text, tool_result,
    tool_use,
};
use crate::session_checks::{check_growth, check_home};

#[test]
fn a_handwritten_home_passes_the_checks_of_every_reader() {
    let home = Home::new();
    let mut launched = tool_result("r2", 8, "toolu_wf", "Running");
    launched["toolUseResult"] = json!({"status": "async_launched", "runId": "wf_1"});
    let mut notification = prompt(
        "n1",
        40,
        "<task-notification>\n<tool-use-id>toolu_wf</tool-use-id>\n<status>completed</status>\n</task-notification>",
    );
    notification["origin"] = json!({"kind": "task-notification"});
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Sum"),
            tool_use("a1", 1, "toolu_agent", "Agent", json!({})),
            queued("q1", "sent-1", 2, "And multiply"),
            tool_result("r1", 3, "toolu_agent", "49"),
            text("a2", 4, "msg_2", "49"),
            prompt("u2", 5, "Scout"),
            tool_use("a3", 6, "toolu_wf", "Workflow", json!({})),
            launched,
            meta("m1", 9, "Output token limit hit. Resume directly"),
            text("a4", 10, "msg_4", "Scouting."),
            prompt("u3", 11, "<command-name>/context</command-name>"),
            command_output("o1", 12, "Fine"),
            notification,
            text("a5", 41, "msg_5", "Done."),
        ],
    );
    home.subagent(
        None,
        "abc",
        &json!({"toolUseId": "toolu_agent"}),
        &[
            subagent_record("abc", prompt("s1", 2, "Add them")),
            subagent_record("abc", tool_use("s2", 2, "toolu_deep", "Agent", json!({}))),
            subagent_record("abc", tool_result("s3", 3, "toolu_deep", "1")),
        ],
    );
    home.subagent(
        None,
        "def",
        &json!({"toolUseId": "toolu_deep", "parentAgentId": "abc", "spawnDepth": 2}),
        &[subagent_record("def", text("s4", 2, "msg_d", "One"))],
    );
    home.subagent(
        Some("wf_1"),
        "w1",
        &json!({}),
        &[
            subagent_record("w1", prompt("s5", 9, "Scout around")),
            subagent_record("w1", text("s6", 20, "msg_w", "Found")),
        ],
    );
    let rewound = "22222222-2222-4222-8222-222222222222";
    home.session(
        rewound,
        &[
            after(None, prompt("v1", 0, "One")),
            after(Some("v1"), text("b1", 1, "msg_1", "First")),
            after(Some("b1"), prompt("v2", 2, "Two")),
            after(Some("b1"), prompt("v3", 3, "Three")),
        ],
    );

    check_home(&home.reader());
    for session in home.reader().discover().unwrap() {
        check_growth(&home.reader(), &session.session_id);
    }
}
