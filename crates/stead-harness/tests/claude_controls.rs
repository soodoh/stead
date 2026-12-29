//! Public-seam tests for how a user stays in control of the Claude Code adapter: approvals,
//! questions, access levels, plan mode, the model, steering, commands and attachments.
//!
//! The wire lines are trimmed copies of what `claude -p` 2.1.348 writes.

#[path = "common/claude.rs"]
mod common;

use common::{
    adapter, assistant, events, feed, ready, restart, success, tool_result, unrecognized, written,
};
use serde_json::{Value, json};
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream};
use stead_harness::capabilities::{AccessLevel, Capability};
use stead_harness::claude::ClaudeAdapter;
use stead_harness::command::{Attachment, Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{
    Anchor, Event, EventKind, HarnessCommand, HarnessCommandKind, NoticeLevel, PlanContent,
    SubagentScope, ToolCallId, TurnCause,
};
use stead_harness::request::{
    ApprovalOption, ApprovalOptionKind, OptionId, Question, QuestionAnswer, QuestionId,
    QuestionOption, RequestId,
};

fn command(id: &str, body: CommandBody) -> Command {
    Command::new(CommandId::new(id), body)
}

/// Drains one warning or error notice and returns its text.
fn notice(adapter: &mut ClaudeAdapter) -> String {
    let mut events = events(adapter);
    match events.pop().map(|event| event.kind) {
        Some(EventKind::Notice {
            level: NoticeLevel::Warning | NoticeLevel::Error,
            text,
        }) if events.is_empty() => text,
        other => panic!("expected one notice, got {events:?} and {other:?}"),
    }
}

// --- Approvals ------------------------------------------------------------------------------

/// Claude's request ids are UUIDs that it makes up itself.
const REQUEST: &str = "fbf6810c-cdcc-4c30-aa75-0946bb4403a8";

fn can_use_tool(tool: &str, input: Value, more: Value) -> Value {
    let mut request = json!({"subtype": "can_use_tool", "tool_name": tool, "display_name": tool,
        "input": input, "tool_use_id": "toolu_1"});
    let more = more.as_object().unwrap().clone();
    request.as_object_mut().unwrap().extend(more);
    json!({"type": "control_request", "request_id": REQUEST, "request": request})
}

/// `line` as a request with another id.
fn with_id(mut line: Value, id: &str) -> Value {
    line["request_id"] = json!(id);
    line
}

fn touch() -> Value {
    json!({"command": "touch made.txt", "description": "Create made.txt"})
}

/// What Claude suggests for a command that writes to the working directory.
fn touch_suggestions() -> [Value; 3] {
    [
        json!({"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "touch made.txt"}],
            "behavior": "allow", "destination": "localSettings"}),
        json!({"type": "addDirectories", "directories": ["/work"], "destination": "session"}),
        json!({"type": "setMode", "mode": "acceptEdits", "destination": "session"}),
    ]
}

fn touch_request() -> Value {
    can_use_tool(
        "Bash",
        touch(),
        json!({"permission_suggestions": touch_suggestions()}),
    )
}

fn option(id: &str, kind: ApprovalOptionKind, label: &str) -> ApprovalOption {
    ApprovalOption {
        id: OptionId::new(id),
        kind,
        label: label.to_owned(),
    }
}

/// The options of the approval request that `line` opens.
fn options(line: Value) -> Vec<ApprovalOption> {
    let mut adapter = ready();
    feed(&mut adapter, &[line]);
    match events(&mut adapter).pop().unwrap().kind {
        EventKind::ApprovalRequested { options, .. } => options,
        other => panic!("expected an approval request, got {other:?}"),
    }
}

fn answer_approval(option: &str, message: Option<&str>) -> Command {
    command(
        "cmd-1",
        CommandBody::AnswerApproval {
            request_id: RequestId::new(REQUEST),
            option_id: OptionId::new(option),
            message: message.map(str::to_owned),
        },
    )
}

/// What goes back to Claude for the request in `line` when the user chooses `option`.
fn approval_answer(line: Value, option: &str, message: Option<&str>) -> Value {
    let mut adapter = ready();
    feed(&mut adapter, &[line]);
    adapter.drain_outputs();
    adapter.handle_command(answer_approval(option, message));
    let (command_id, mut answer) = written(&mut adapter);
    assert_eq!(command_id, Some(CommandId::new("cmd-1")));
    assert_eq!(answer["type"], "control_response");
    assert_eq!(answer["response"]["subtype"], "success");
    assert_eq!(answer["response"]["request_id"], REQUEST);
    answer["response"]["response"].take()
}

#[test]
fn a_permission_request_becomes_an_approval_request_under_claudes_own_id() {
    let mut adapter = ready();
    let call = json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": touch()});
    feed(&mut adapter, &[assistant("msg_1", "a-1", call)]);
    adapter.drain_outputs();
    let mut request = touch_request();
    request["request"]["decision_reason"] =
        json!("\u{1b}[31mtouch\u{1b}[0m writes a file\u{7}\nin /work");
    feed(&mut adapter, &[request]);
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::ApprovalRequested {
            request_id: RequestId::new(REQUEST),
            call_id: Some(ToolCallId::new("toolu_1")),
            title: "Create made.txt".to_owned(),
            reason: Some("touch writes a file\nin /work".to_owned()),
            input: touch(),
            options: vec![
                option("allow", ApprovalOptionKind::AllowOnce, "Allow once"),
                option(
                    "allow_always",
                    ApprovalOptionKind::AllowAlways,
                    "Always allow Bash(touch made.txt) in this project, and work in /work in \
                     this session"
                ),
                option(
                    "allow_mode",
                    ApprovalOptionKind::AllowAlways,
                    "Allow, and stop asking about edits, also in /work"
                ),
                option("deny", ApprovalOptionKind::DenyOnce, "Deny"),
            ],
        })]
    );
}

#[test]
fn an_approval_is_answered_with_the_option_the_user_chose() {
    assert_eq!(
        approval_answer(touch_request(), "allow", None),
        json!({"behavior": "allow", "decisionClassification": "user_temporary"})
    );
    // The access level only rises when the user picks the option that says so.
    let [rule, directory, mode] = touch_suggestions();
    assert_eq!(
        approval_answer(touch_request(), "allow_always", None),
        json!({"behavior": "allow", "decisionClassification": "user_permanent",
            "updatedPermissions": [rule, directory]})
    );
    assert_eq!(
        approval_answer(touch_request(), "allow_mode", None),
        json!({"behavior": "allow", "decisionClassification": "user_permanent",
            "updatedPermissions": [directory, mode]})
    );
    let denied = approval_answer(touch_request(), "deny", None);
    assert_eq!(denied["behavior"], "deny");
    assert_eq!(denied["decisionClassification"], "user_reject");
    assert!(!denied["message"].as_str().unwrap().is_empty());
}

#[test]
fn a_message_with_a_denial_reaches_claude_as_the_users_words() {
    let denied = approval_answer(touch_request(), "deny", Some("Use mktemp instead."));
    let message = denied["message"].as_str().unwrap();
    assert!(
        message.ends_with("the user said:\nUse mktemp instead."),
        "{message}"
    );
}

#[test]
fn always_allow_is_offered_only_where_claude_offers_it() {
    let ids = |line| -> Vec<String> {
        let options = options(line).into_iter();
        options.map(|option| option.id.to_string()).collect()
    };
    assert_eq!(
        ids(can_use_tool("Bash", touch(), json!({}))),
        ["allow", "deny"]
    );
    // An edit has no rule to save, only the mode that allows them all.
    let [_, directory, mode] = touch_suggestions();
    assert_eq!(
        ids(can_use_tool(
            "Write",
            json!({"file_path": "/work/a"}),
            json!({"permission_suggestions": [mode]})
        )),
        ["allow", "allow_mode", "deny"]
    );
    assert_eq!(
        ids(can_use_tool(
            "Read",
            json!({"file_path": "/work/a"}),
            json!({"permission_suggestions": [directory]})
        )),
        ["allow", "allow_always", "deny"]
    );
    let restricted = |field: &str| {
        let mut request = touch_request();
        request["request"][field] = json!(true);
        ids(request)
    };
    assert_eq!(
        restricted("suppress_always_allow_rule"),
        ["allow", "allow_mode", "deny"]
    );
    assert_eq!(restricted("auto_mode_unchecked"), ["allow", "deny"]);
}

#[test]
fn an_always_allow_option_says_what_it_allows_and_for_how_long() {
    let label = |suggestions: Value| {
        let request = can_use_tool(
            "Bash",
            touch(),
            json!({"permission_suggestions": suggestions}),
        );
        options(request)[1].label.clone()
    };
    let rule = |rules: Value, destination: &str| {
        label(
            json!([{"type": "addRules", "rules": rules, "behavior": "allow",
            "destination": destination}]),
        )
    };
    assert_eq!(
        rule(json!([{"toolName": "WebFetch"}]), "session"),
        "Always allow WebFetch in this session"
    );
    assert_eq!(
        rule(
            json!([{"toolName": "Bash", "ruleContent": "ls"}, {"toolName": "Read"}]),
            "userSettings"
        ),
        "Always allow Bash(ls), Read everywhere"
    );
    let long = "x".repeat(200);
    let cut = rule(
        json!([{"toolName": "Bash", "ruleContent": format!("a\nb {long}")}]),
        "projectSettings",
    );
    assert!(cut.starts_with("Always allow Bash(a b xxx"), "{cut}");
    assert!(cut.ends_with("…) in this project"), "{cut}");
    assert!(cut.chars().count() < 120, "{cut}");
    assert_eq!(
        label(
            json!([{"type": "addDirectories", "directories": ["/etc", "/opt"],
            "destination": "session"}])
        ),
        "Always allow work in /etc, /opt in this session"
    );
}

#[test]
fn what_the_user_reads_has_no_terminal_escapes() {
    let red = |text: &str| format!("\u{1b}[31m{text}\u{1b}[0m");
    let mut adapter = ready();
    let input = json!({"command": "ls", "description": red("List files")});
    feed(&mut adapter, &[can_use_tool("Bash", input, json!({}))]);
    let asked = events(&mut adapter).pop().unwrap().kind;
    assert!(
        matches!(&asked, EventKind::ApprovalRequested { title, .. } if title == "List files"),
        "{asked:?}"
    );

    let title = |description: &str| {
        let mut adapter = ready();
        let input = json!({"command": "ls", "description": description});
        feed(&mut adapter, &[can_use_tool("Bash", input, json!({}))]);
        match events(&mut adapter).pop().unwrap().kind {
            EventKind::ApprovalRequested { title, .. } => title,
            other => panic!("expected an approval request, got {other:?}"),
        }
    };
    // Strings end at BEL or ESC \, not at a backslash of their own.
    for string in [']', 'P', '^', '_'] {
        for end in ["\u{7}", "\u{1b}\\"] {
            let hidden = format!("List\u{1b}{string}C:\\payload{end} files");
            assert_eq!(title(&hidden), "List files", "{string:?} to {end:?}");
        }
    }
    assert_eq!(title("\u{1b}(BList files"), "List files");

    let questions = json!([{"question": red("Which?"), "header": red("Pick"),
        "options": [{"label": red("A"), "description": red("first"), "preview": red("a\nb")}]}]);
    let mut adapter = ready();
    let input = json!({"questions": questions});
    feed(
        &mut adapter,
        &[can_use_tool("AskUserQuestion", input, json!({}))],
    );
    let asked = events(&mut adapter).pop().unwrap().kind;
    let EventKind::QuestionAsked { questions, .. } = &asked else {
        panic!("expected a question, got {asked:?}");
    };
    let [question] = questions.as_slice() else {
        panic!("expected one question, got {questions:?}");
    };
    assert_eq!(question.text, "Which?");
    assert_eq!(question.header.as_deref(), Some("Pick"));
    assert_eq!(question.options[0].label, "A");
    assert_eq!(question.options[0].description.as_deref(), Some("first"));
    assert_eq!(question.options[0].preview.as_deref(), Some("a\nb"));
    // Claude finds the answer by the text it wrote itself.
    let input = answered_input(
        &mut adapter,
        answer_question(vec![choose("1", &["1"], None)]),
    );
    assert_eq!(input["answers"][red("Which?")], red("A"));
}

#[test]
fn a_subagents_approval_request_carries_its_scope() {
    let mut adapter = ready();
    let call = json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": touch()});
    let mut line = assistant("msg_s", "s-1", call);
    line["parent_tool_use_id"] = json!("toolu_agent");
    feed(&mut adapter, &[line, touch_request()]);
    let asked = events(&mut adapter).pop().unwrap();
    assert!(matches!(asked.kind, EventKind::ApprovalRequested { .. }));
    assert_eq!(asked.scope, Some(SubagentScope::new("toolu_agent")));
}

#[test]
fn claudes_echo_of_an_answer_is_not_reported() {
    let mut adapter = ready();
    feed(&mut adapter, &[touch_request()]);
    adapter.drain_outputs();
    adapter.handle_command(answer_approval("allow", None));
    let (_, answer) = written(&mut adapter);
    feed(&mut adapter, std::slice::from_ref(&answer));
    assert_eq!(events(&mut adapter), []);
    // Only the one echo is expected.
    feed(&mut adapter, std::slice::from_ref(&answer));
    assert_eq!(
        events(&mut adapter),
        [unrecognized("control_response", answer)]
    );
}

#[test]
fn a_request_claude_takes_back_is_withdrawn_and_can_not_be_answered_any_more() {
    let mut adapter = ready();
    feed(&mut adapter, &[touch_request()]);
    adapter.drain_outputs();
    let cancel = json!({"type": "control_cancel_request", "request_id": REQUEST});
    feed(&mut adapter, std::slice::from_ref(&cancel));
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::RequestWithdrawn {
            request_id: RequestId::new(REQUEST),
        })]
    );
    adapter.handle_command(answer_approval("allow", None));
    notice(&mut adapter);

    // One that was already answered has nothing left to withdraw.
    feed(&mut adapter, &[cancel]);
    assert_eq!(events(&mut adapter), []);
}

#[test]
fn requests_still_open_when_the_output_ends_are_withdrawn() {
    let mut adapter = ready();
    feed(&mut adapter, &[touch_request()]);
    adapter.drain_outputs();
    adapter.finish_output(OutputStream::Stdout);
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::RequestWithdrawn {
            request_id: RequestId::new(REQUEST),
        })]
    );
}

#[test]
fn an_unknown_option_leaves_the_request_open() {
    let mut adapter = ready();
    feed(&mut adapter, &[touch_request()]);
    adapter.drain_outputs();
    adapter.handle_command(answer_approval("yes", None));
    notice(&mut adapter);
    adapter.handle_command(answer_approval("allow", None));
    let (_, answer) = written(&mut adapter);
    assert_eq!(answer["response"]["response"]["behavior"], "allow");
}

#[test]
fn an_open_approval_survives_a_restart_under_the_same_id() {
    let mut adapter = ready();
    feed(&mut adapter, &[touch_request()]);
    adapter.drain_outputs();

    let mut restored = restart(&adapter);
    restored.handle_command(answer_approval("allow_always", None));
    let (_, answer) = written(&mut restored);
    adapter.handle_command(answer_approval("allow_always", None));
    assert_eq!(written(&mut adapter).1, answer);

    // The answer is outstanding now, so its echo has to be known after another restart.
    let mut restored = restart(&restored);
    feed(&mut restored, &[answer]);
    assert_eq!(events(&mut restored), []);
}

#[test]
fn a_request_that_is_not_understood_is_refused_so_claude_never_waits() {
    let unknown = [
        json!({"type": "control_request", "request_id": "r-9",
            "request": {"subtype": "hologram"}}),
        json!({"type": "control_request", "request_id": "r-9",
            "request": {"subtype": "can_use_tool", "tool_name": 7}}),
        json!({"type": "control_request", "request_id": "r-9"}),
    ];
    for request in unknown {
        let mut adapter = ready();
        feed(&mut adapter, std::slice::from_ref(&request));
        let outputs = adapter.drain_outputs();
        let [
            AdapterOutput::WriteBytes(write),
            AdapterOutput::Event { event },
        ] = outputs.as_slice()
        else {
            panic!("expected a refusal and an event, got {outputs:?}");
        };
        assert_eq!(*event, unrecognized("control_request", request));
        assert_eq!(write.command_id, None);
        let refusal: Value = serde_json::from_slice(&write.bytes).unwrap();
        assert_eq!(refusal["type"], "control_response");
        assert_eq!(refusal["response"]["subtype"], "error");
        assert_eq!(refusal["response"]["request_id"], "r-9");
        // Claude echoes refusals like any other answer.
        feed(&mut adapter, &[refusal]);
        assert_eq!(events(&mut adapter), []);
    }
}

#[test]
fn a_turn_goes_on_after_an_approval() {
    let mut adapter = ready();
    let call = json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": touch()});
    feed(
        &mut adapter,
        &[assistant("msg_1", "a-1", call), touch_request()],
    );
    adapter.drain_outputs();
    adapter.handle_command(answer_approval("deny", None));
    adapter.drain_outputs();
    feed(
        &mut adapter,
        &[
            tool_result("u-1", "toolu_1", json!("rejected"), true),
            success(),
        ],
    );
    let kinds: Vec<EventKind> = events(&mut adapter).into_iter().map(|e| e.kind).collect();
    assert!(
        matches!(
            kinds.as_slice(),
            [
                EventKind::ToolOutputDelta { .. },
                EventKind::ToolCallFinished { .. },
                EventKind::TurnFinished { .. }
            ]
        ),
        "{kinds:?}"
    );
}

#[test]
fn a_fresh_adapter_has_nothing_to_answer() {
    let mut adapter = adapter();
    adapter.drain_outputs();
    adapter.handle_command(answer_approval("allow", None));
    notice(&mut adapter);
}

// --- Questions ------------------------------------------------------------------------------

fn color_and_fruits() -> Value {
    json!([
        {"question": "Which color?", "header": "Color", "multiSelect": false, "options": [
            {"label": "Red", "description": "Choose red", "preview": "# Red\n\n`#f00`"},
            {"label": "Blue", "description": "", "preview": ""}]},
        {"question": "Which fruits?", "header": "Fruits", "multiSelect": true, "options": [
            {"label": "Apple", "description": "a"}, {"label": "Pear", "description": "b"},
            {"label": "Fig", "description": "c"}]},
    ])
}

fn ask() -> Value {
    can_use_tool(
        "AskUserQuestion",
        json!({"questions": color_and_fruits()}),
        json!({"requires_user_interaction": true}),
    )
}

/// The `init` that starts a Turn of a Claude with the optional parts of the protocol named.
fn init_with(capabilities: &[&str]) -> Value {
    json!({"type": "system", "subtype": "init", "claude_code_version": "2.1.348",
        "permissionMode": "bypassPermissions", "skills": [], "capabilities": capabilities})
}

/// An adapter whose Claude waits for the answers to [`ask`].
fn asked(capabilities: &[&str]) -> ClaudeAdapter {
    let mut adapter = ready();
    feed(&mut adapter, &[init_with(capabilities), ask()]);
    adapter.drain_outputs();
    adapter
}

const UNANSWERED: &str = "ask_user_question_unanswered_v1";

fn choose(question: &str, selected: &[&str], text: Option<&str>) -> QuestionAnswer {
    QuestionAnswer {
        question_id: QuestionId::new(question),
        selected: selected.iter().copied().map(OptionId::new).collect(),
        text: text.map(str::to_owned),
    }
}

fn answer_question(answers: Vec<QuestionAnswer>) -> Command {
    let request_id = RequestId::new(REQUEST);
    command(
        "cmd-1",
        CommandBody::AnswerQuestion {
            request_id,
            answers,
        },
    )
}

fn dismiss() -> Command {
    let request_id = RequestId::new(REQUEST);
    command("cmd-1", CommandBody::DismissQuestion { request_id })
}

/// The input Claude's ask tool runs with after `answer`.
fn answered_input(adapter: &mut ClaudeAdapter, answer: Command) -> Value {
    adapter.handle_command(answer);
    let (command_id, mut answer) = written(adapter);
    assert_eq!(command_id, Some(CommandId::new("cmd-1")));
    assert_eq!(answer["response"]["request_id"], REQUEST);
    assert_eq!(answer["response"]["response"]["behavior"], "allow");
    answer["response"]["response"]["updatedInput"].take()
}

#[test]
fn claudes_ask_tool_becomes_a_question() {
    let mut adapter = ready();
    feed(&mut adapter, &[ask()]);
    let option = |id: &str, label: &str, description: Option<&str>| QuestionOption {
        id: OptionId::new(id),
        label: label.to_owned(),
        description: description.map(str::to_owned),
        preview: None,
    };
    let red = QuestionOption {
        preview: Some("# Red\n\n`#f00`".to_owned()),
        ..option("1", "Red", Some("Choose red"))
    };
    let asked = |id: &str, header: &str, text: &str, options, multi_select| Question {
        id: QuestionId::new(id),
        header: Some(header.to_owned()),
        text: text.to_owned(),
        options,
        multi_select,
        // Claude always takes text, and an answer that leaves a question out.
        free_text: true,
        required: false,
        default: None,
        min_selected: None,
        max_selected: None,
    };
    let colors = vec![red, option("2", "Blue", None)];
    let fruits = vec![
        option("1", "Apple", Some("a")),
        option("2", "Pear", Some("b")),
        option("3", "Fig", Some("c")),
    ];
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::QuestionAsked {
            request_id: RequestId::new(REQUEST),
            call_id: Some(ToolCallId::new("toolu_1")),
            questions: vec![
                asked("1", "Color", "Which color?", colors, false),
                asked("2", "Fruits", "Which fruits?", fruits, true),
            ],
            blocking: true,
        })]
    );
}

#[test]
fn answers_go_back_to_claude_by_question_text() {
    let mut adapter = asked(&[UNANSWERED]);
    assert_eq!(
        answered_input(
            &mut adapter,
            answer_question(vec![
                choose("2", &["1", "3"], Some("kumquat")),
                choose("1", &["2"], None),
            ])
        ),
        json!({
            "questions": color_and_fruits(),
            "answers": {"Which color?": "Blue", "Which fruits?": "Apple, Fig, kumquat"},
        })
    );
}

#[test]
fn a_question_answered_with_nothing_or_blank_text_counts_as_skipped() {
    let mut adapter = asked(&[UNANSWERED]);
    assert_eq!(
        answered_input(
            &mut adapter,
            answer_question(vec![choose("1", &[], None), choose("2", &[], Some(" "))])
        ),
        json!({
            "questions": color_and_fruits(),
            "answers": {},
            "annotations": {
                "Which color?": {"unanswered": "skipped"},
                "Which fruits?": {"unanswered": "skipped"},
            },
        })
    );
}

#[test]
fn a_dismissed_question_tells_claude_the_user_replied_in_chat() {
    let note = json!({"unanswered": "replied_in_chat"});
    assert_eq!(
        answered_input(&mut asked(&[UNANSWERED]), dismiss()),
        json!({
            "questions": color_and_fruits(),
            "answers": {},
            "annotations": {"Which color?": note, "Which fruits?": note},
        })
    );
    // A Claude that doesn't know the note could refuse the whole answer for it.
    assert_eq!(
        answered_input(&mut asked(&[]), dismiss()),
        json!({"questions": color_and_fruits(), "answers": {}})
    );
}

#[test]
fn an_answer_that_does_not_fit_leaves_the_question_open() {
    let mut adapter = asked(&[UNANSWERED]);
    let fruits = || choose("2", &["1"], None);
    let wrong = [
        answer_question(vec![choose("3", &["1"], None)]),
        answer_question(vec![choose("1", &["9"], None), fruits()]),
        answer_question(vec![choose("1", &["1", "2"], None), fruits()]),
        answer_question(vec![fruits()]),
        answer_approval("allow", None),
    ];
    for answer in wrong {
        adapter.handle_command(answer);
        notice(&mut adapter);
    }
    answered_input(&mut adapter, dismiss());
    adapter.handle_command(dismiss());
    notice(&mut adapter);
}

#[test]
fn an_open_question_survives_a_restart() {
    let mut adapter = asked(&[UNANSWERED]);
    let mut restored = restart(&adapter);
    let answers = || vec![choose("1", &["1"], None), choose("2", &[], None)];
    let answer = || answer_question(answers());
    assert_eq!(
        answered_input(&mut restored, answer()),
        answered_input(&mut adapter, answer())
    );
}

#[test]
fn an_ask_without_questions_can_still_be_answered() {
    let line = can_use_tool("AskUserQuestion", json!({"questions": "?"}), json!({}));
    assert_eq!(options(line).len(), 2);
}

// --- Asking again after a restart -------------------------------------------------------------

/// The events in which Claude asks the user something.
fn requests_in(events: Vec<Event>) -> Vec<Event> {
    let asks = |event: &Event| {
        matches!(
            event.kind,
            EventKind::ApprovalRequested { .. } | EventKind::QuestionAsked { .. }
        )
    };
    events.into_iter().filter(asks).collect()
}

#[test]
fn an_open_request_can_be_shown_again_after_a_restart_until_it_is_settled() {
    let call = json!({"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": touch()});
    let mut subagents_call = assistant("msg_s", "s-1", call);
    subagents_call["parent_tool_use_id"] = json!("toolu_agent");
    let cases = [
        (vec![touch_request()], answer_approval("deny", None)),
        (plan_lines().to_vec(), answer_approval("allow", None)),
        (vec![ask()], dismiss()),
        (
            vec![subagents_call, touch_request()],
            answer_approval("allow", None),
        ),
    ];
    for (lines, answer) in cases {
        let mut adapter = ready();
        assert_eq!(adapter.open_requests(), []);
        feed(&mut adapter, &lines);
        let asked = requests_in(events(&mut adapter));
        assert_eq!(asked.len(), 1);
        let restored = restart(&adapter);
        assert_eq!(restored.open_requests(), asked);

        let mut answered = restored.clone();
        answered.handle_command(answer);
        assert_eq!(answered.open_requests(), []);

        let mut withdrawn = restored.clone();
        let cancel = json!({"type": "control_cancel_request", "request_id": REQUEST});
        feed(&mut withdrawn, &[cancel]);
        assert_eq!(withdrawn.open_requests(), []);

        let mut ended = restored;
        ended.finish_output(OutputStream::Stdout);
        assert_eq!(ended.open_requests(), []);
    }
}

#[test]
fn open_requests_stay_in_the_order_they_came_in() {
    let mut adapter = ready();
    feed(
        &mut adapter,
        &[
            with_id(touch_request(), "r-9"),
            with_id(ask(), "r-10"),
            with_id(touch_request(), "a-1"),
        ],
    );
    let mut asked = requests_in(events(&mut adapter));
    assert_eq!(asked.len(), 3);
    let mut adapter = restart(&adapter);
    assert_eq!(adapter.open_requests(), asked);

    let cancel = json!({"type": "control_cancel_request", "request_id": "r-10"});
    feed(&mut adapter, &[cancel]);
    asked.remove(1);
    assert_eq!(restart(&adapter).open_requests(), asked);
}

// --- Access levels and plan mode --------------------------------------------------------------

/// Drains the outputs, asserting that the first ones are control requests, and returns those
/// with the events after them.
fn requested(adapter: &mut ClaudeAdapter) -> (Vec<Value>, Vec<Event>) {
    let mut requests = Vec::new();
    let mut events = Vec::new();
    for output in adapter.drain_outputs() {
        match output {
            AdapterOutput::WriteBytes(write) => {
                requests.push(serde_json::from_slice(&write.bytes).unwrap());
            }
            AdapterOutput::Event { event } => events.push(event),
            other => panic!("unexpected {other:?}"),
        }
    }
    (requests, events)
}

fn set_level(level: AccessLevel) -> Command {
    command("cmd-1", CommandBody::SetAccessLevel { level })
}

fn set_plan(enabled: bool) -> Command {
    command("cmd-2", CommandBody::SetPlanMode { enabled })
}

fn accepted(request: &Value, response: Value) -> Value {
    json!({"type": "control_response", "response": {"subtype": "success",
        "request_id": request["request_id"], "response": response}})
}

fn refused(request: &Value, error: &str) -> Value {
    json!({"type": "control_response", "response": {"subtype": "error",
        "request_id": request["request_id"], "error": error}})
}

fn status(mode: &str) -> Value {
    json!({"type": "system", "subtype": "status", "status": null, "permissionMode": mode})
}

fn mode_changed(access_level: Option<AccessLevel>, plan_mode: bool) -> Event {
    Event::new(EventKind::ModeChanged {
        access_level,
        plan_mode,
    })
}

/// Sends `command`, asserts that it asks Claude for `mode`, and lets Claude switch to it.
fn switch(adapter: &mut ClaudeAdapter, command: Command, mode: &str) -> Vec<Event> {
    let id = command.id.clone();
    adapter.handle_command(command);
    let (command_id, request) = written(adapter);
    assert_eq!(command_id, Some(id));
    assert_eq!(
        request["request"],
        json!({"subtype": "set_permission_mode", "mode": mode})
    );
    feed(
        adapter,
        &[accepted(&request, json!({"mode": mode})), status(mode)],
    );
    events(adapter)
}

#[test]
fn each_access_level_is_one_of_claudes_permission_modes() {
    let mut adapter = ready();
    for (level, mode) in [
        (AccessLevel::Supervised, "default"),
        (AccessLevel::AutoAcceptEdits, "acceptEdits"),
        (AccessLevel::Auto, "auto"),
        (AccessLevel::FullAccess, "bypassPermissions"),
    ] {
        assert_eq!(
            switch(&mut adapter, set_level(level), mode),
            [mode_changed(Some(level), false)]
        );
    }
}

#[test]
fn the_mode_is_what_claude_says_it_is() {
    // Claude starts in another mode than it was launched with where settings turn that off.
    let mut adapter = adapter();
    let [request, ..] = common::startup(&mut adapter);
    let mut response = common::initialize_response(&request["request_id"]);
    response["response"]["response"]["current_permission_mode"] = json!("default");
    feed(&mut adapter, &[response]);
    assert_eq!(
        events(&mut adapter)[2..],
        [mode_changed(Some(AccessLevel::Supervised), false)]
    );

    // It also changes on its own, for example when the user picks that in an approval.
    feed(&mut adapter, &[status("acceptEdits")]);
    assert_eq!(
        events(&mut adapter),
        [mode_changed(Some(AccessLevel::AutoAcceptEdits), false)]
    );
    // Nothing is reported twice, and other statuses say nothing about the mode.
    let requesting = json!({"type": "system", "subtype": "status", "status": "requesting"});
    feed(&mut adapter, &[status("acceptEdits"), requesting]);
    assert_eq!(events(&mut adapter), []);
    feed(&mut adapter, &[status("dontAsk")]);
    assert_eq!(events(&mut adapter), [mode_changed(None, false)]);
}

#[test]
fn a_refused_access_level_is_reported_with_the_one_that_still_holds() {
    let mut adapter = ready();
    adapter.handle_command(set_level(AccessLevel::Auto));
    let (_, request) = written(&mut adapter);
    let error = "Cannot set permission mode to auto: auto mode disabled by settings";
    feed(&mut adapter, &[refused(&request, error)]);
    let reported = events(&mut adapter);
    let EventKind::Notice { text, .. } = &reported[0].kind else {
        panic!("expected a notice, got {reported:?}");
    };
    assert!(text.contains(error), "{text}");
    assert_eq!(
        reported[1..],
        [mode_changed(Some(AccessLevel::FullAccess), false)]
    );
}

#[test]
fn the_mode_in_claudes_answer_counts_without_a_status() {
    let mut adapter = ready();
    adapter.handle_command(set_level(AccessLevel::AutoAcceptEdits));
    let (_, request) = written(&mut adapter);
    // Claude can settle for another mode than the one it was asked for.
    feed(
        &mut adapter,
        &[accepted(&request, json!({"mode": "default"}))],
    );
    let supervised = mode_changed(Some(AccessLevel::Supervised), false);
    assert_eq!(events(&mut adapter), [supervised]);
    feed(&mut adapter, &[status("default")]);
    assert_eq!(events(&mut adapter), []);
}

#[test]
fn plan_mode_keeps_the_access_level_beside_it() {
    let mut adapter = ready();
    assert_eq!(
        switch(&mut adapter, set_plan(true), "plan"),
        [mode_changed(Some(AccessLevel::FullAccess), true)]
    );
    assert_eq!(
        switch(&mut adapter, set_plan(false), "bypassPermissions"),
        [mode_changed(Some(AccessLevel::FullAccess), false)]
    );
}

#[test]
fn an_access_level_set_in_plan_mode_waits_until_plan_mode_ends() {
    let mut adapter = ready();
    switch(&mut adapter, set_plan(true), "plan");
    // Asking Claude for it now would end plan mode.
    adapter.handle_command(set_level(AccessLevel::Supervised));
    assert_eq!(
        events(&mut adapter),
        [mode_changed(Some(AccessLevel::Supervised), true)]
    );
    let mut adapter = restart(&adapter);
    assert_eq!(
        switch(&mut adapter, set_plan(false), "default"),
        [mode_changed(Some(AccessLevel::Supervised), false)]
    );
}

#[test]
fn an_access_level_set_right_after_plan_mode_does_not_end_it() {
    let mut adapter = ready();
    adapter.handle_command(set_level(AccessLevel::AutoAcceptEdits));
    adapter.handle_command(set_plan(true));
    adapter.handle_command(set_level(AccessLevel::Supervised));
    let (requests, reported) = requested(&mut adapter);
    let [edits, plan] = requests.as_slice() else {
        panic!("expected two requests, got {requests:?}");
    };
    assert_eq!(reported, []);
    feed(
        &mut adapter,
        &[
            accepted(edits, json!({"mode": "acceptEdits"})),
            status("acceptEdits"),
            accepted(plan, json!({"mode": "plan"})),
            status("plan"),
        ],
    );
    assert_eq!(
        events(&mut adapter),
        [
            mode_changed(Some(AccessLevel::AutoAcceptEdits), false),
            mode_changed(Some(AccessLevel::Supervised), true),
        ]
    );
}

/// The modes that `commands` ask for in turn, before Claude answers any of them.
fn modes_asked(adapter: &mut ClaudeAdapter, commands: Vec<Command>) -> Vec<Value> {
    for command in commands {
        adapter.handle_command(command);
    }
    let (requests, _) = requested(adapter);
    let requests = requests.iter();
    requests.map(|r| r["request"]["mode"].clone()).collect()
}

#[test]
fn turning_plan_mode_off_never_undoes_a_level_claude_has_yet_to_report() {
    let lower = || set_level(AccessLevel::Supervised);
    // Plan mode is off already, so there is nothing to ask for.
    assert_eq!(
        modes_asked(&mut ready(), vec![lower(), set_plan(false)]),
        ["default"]
    );
    assert_eq!(
        modes_asked(&mut ready(), vec![lower(), set_plan(true), set_plan(false)]),
        ["default", "plan", "default"]
    );
    let mut starting = adapter();
    starting.drain_outputs();
    assert_eq!(
        modes_asked(&mut starting, vec![set_plan(false)]),
        Vec::<Value>::new()
    );
}

#[test]
fn a_level_that_waited_for_a_refused_plan_mode_is_asked_for() {
    let mut adapter = ready();
    adapter.handle_command(set_plan(true));
    let (_, plan) = written(&mut adapter);
    adapter.handle_command(set_level(AccessLevel::Supervised));
    assert_eq!(adapter.drain_outputs(), []);
    feed(&mut adapter, &[refused(&plan, "no plan mode here")]);
    let (requests, reported) = requested(&mut adapter);
    assert!(matches!(reported[0].kind, EventKind::Notice { .. }));
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["request"]["mode"], "default");
}

const PLAN: &str = "1. Run `touch made.txt`.\n";

/// What Claude writes when it hands over its plan.
fn plan_lines() -> [Value; 2] {
    let input = json!({"plan": PLAN, "planFilePath": "/home/user/.claude/plans/p.md"});
    let call = json!({"type": "tool_use", "id": "toolu_1", "name": "ExitPlanMode", "input": input});
    [
        assistant("msg_1", "a-1", call),
        can_use_tool(
            "ExitPlanMode",
            input,
            json!({"requires_user_interaction": true}),
        ),
    ]
}

/// An adapter in plan mode that waits for the plan's approval, after `level` was set there.
fn planned(level: Option<AccessLevel>) -> ClaudeAdapter {
    let mut adapter = ready();
    switch(&mut adapter, set_plan(true), "plan");
    if let Some(level) = level {
        adapter.handle_command(set_level(level));
    }
    feed(&mut adapter, &plan_lines());
    adapter.drain_outputs();
    adapter
}

/// Answers the plan's approval, and returns what goes back to Claude.
fn answer_plan(adapter: &mut ClaudeAdapter, option: &str, message: Option<&str>) -> Value {
    adapter.handle_command(answer_approval(option, message));
    let (_, mut answer) = written(adapter);
    answer["response"]["response"].take()
}

#[test]
fn a_plan_is_reported_and_waits_for_approval() {
    let mut adapter = ready();
    switch(&mut adapter, set_plan(true), "plan");
    feed(&mut adapter, &plan_lines());
    let events = events(&mut adapter);
    let [turn, call, plan, approval] = events.as_slice() else {
        panic!("expected four events, got {events:?}");
    };
    assert_eq!(
        turn.kind,
        EventKind::TurnStarted {
            cause: TurnCause::Harness
        }
    );
    assert!(matches!(call.kind, EventKind::ToolCallStarted { .. }));
    assert_eq!(
        *plan,
        Event::new(EventKind::PlanUpdated {
            plan: PlanContent::Markdown {
                text: PLAN.to_owned()
            },
        })
        .with_anchor(Anchor::claude_uuid("a-1"))
    );
    let EventKind::ApprovalRequested { title, options, .. } = &approval.kind else {
        panic!("expected an approval request, got {approval:?}");
    };
    assert_eq!(title, "Approve the plan");
    assert_eq!(
        *options,
        [
            option("allow", ApprovalOptionKind::AllowOnce, "Approve the plan"),
            option("deny", ApprovalOptionKind::DenyOnce, "Keep planning"),
        ]
    );
}

#[test]
fn approving_a_plan_lets_claude_return_to_the_level_from_before() {
    let mut adapter = planned(None);
    assert_eq!(
        answer_plan(&mut adapter, "allow", None),
        json!({"behavior": "allow", "decisionClassification": "user_temporary"})
    );
    feed(&mut adapter, &[status("bypassPermissions")]);
    assert_eq!(
        events(&mut adapter),
        [mode_changed(Some(AccessLevel::FullAccess), false)]
    );
}

#[test]
fn approving_a_plan_applies_the_level_set_meanwhile() {
    let mut adapter = planned(Some(AccessLevel::Supervised));
    let answer = answer_plan(&mut adapter, "allow", None);
    assert_eq!(
        answer["updatedPermissions"],
        json!([{"type": "setMode", "mode": "default", "destination": "session"}])
    );
    feed(&mut adapter, &[status("default")]);
    assert_eq!(
        events(&mut adapter),
        [mode_changed(Some(AccessLevel::Supervised), false)]
    );
}

/// Claude checks whether a mode is turned off only when it is asked for, not when it comes
/// with an approval.
#[test]
fn a_level_that_can_be_turned_off_is_asked_for_after_the_plan() {
    let mut adapter = planned(Some(AccessLevel::Auto));
    let answer = answer_plan(&mut adapter, "allow", None);
    assert_eq!(answer["updatedPermissions"][0]["mode"], "default");

    let mut adapter = restart(&adapter);
    feed(&mut adapter, &[status("default")]);
    let (requests, reported) = requested(&mut adapter);
    assert_eq!(
        reported,
        [mode_changed(Some(AccessLevel::Supervised), false)]
    );
    let [request] = requests.as_slice() else {
        panic!("expected one request, got {requests:?}");
    };
    assert_eq!(request["request"]["mode"], "auto");
    feed(&mut adapter, &[refused(request, "auto mode disabled")]);
    let reported = events(&mut adapter);
    assert!(matches!(reported[0].kind, EventKind::Notice { .. }));
    assert_eq!(
        reported[1..],
        [mode_changed(Some(AccessLevel::Supervised), false)]
    );
    feed(&mut adapter, &[status("default")]);
    assert_eq!(events(&mut adapter), []);
}

#[test]
fn a_rejected_plan_stays_in_plan_mode() {
    let mut adapter = planned(None);
    let answer = answer_plan(&mut adapter, "deny", Some("Use made2.txt."));
    assert_eq!(answer["behavior"], "deny");
    assert!(
        answer["message"]
            .as_str()
            .unwrap()
            .ends_with("Use made2.txt.")
    );
    // Still in plan mode, so a level still waits.
    adapter.handle_command(set_level(AccessLevel::AutoAcceptEdits));
    assert_eq!(
        events(&mut adapter),
        [mode_changed(Some(AccessLevel::AutoAcceptEdits), true)]
    );
}

/// Claude suggests a mode that ends plan mode even while it plans.
#[test]
fn no_option_of_an_approval_ends_plan_mode() {
    for level in [None, Some(AccessLevel::FullAccess)] {
        let mut adapter = ready();
        switch(&mut adapter, set_plan(true), "plan");
        if let Some(level) = level {
            adapter.handle_command(set_level(level));
        }
        feed(&mut adapter, &[touch_request()]);
        let asked = events(&mut adapter).pop().unwrap();
        let EventKind::ApprovalRequested { options, .. } = asked.kind else {
            panic!("expected an approval request, got {asked:?}");
        };
        let ids: Vec<&str> = options.iter().map(|option| option.id.as_str()).collect();
        assert_eq!(ids, ["allow", "allow_always", "deny"], "{level:?}");

        adapter.handle_command(answer_approval("allow_always", None));
        let (_, answer) = written(&mut adapter);
        let [rule, directory, _] = touch_suggestions();
        assert_eq!(
            answer["response"]["response"]["updatedPermissions"],
            json!([rule, directory]),
            "{level:?}"
        );
        // Still planning, so no other mode is asked for.
        feed(&mut adapter, &[answer, status("plan")]);
        assert_eq!(adapter.drain_outputs(), [], "{level:?}");
    }
}

#[test]
fn folders_suggested_with_a_mode_can_still_be_allowed_in_plan_mode() {
    let [_, directory, mode] = touch_suggestions();
    let mut adapter = ready();
    switch(&mut adapter, set_plan(true), "plan");
    let suggestions = json!({"permission_suggestions": [mode, directory]});
    let input = json!({"file_path": "/work/a"});
    feed(&mut adapter, &[can_use_tool("Write", input, suggestions)]);
    let asked = events(&mut adapter).pop().unwrap();
    let EventKind::ApprovalRequested { options, .. } = asked.kind else {
        panic!("expected an approval request, got {asked:?}");
    };
    assert_eq!(
        options[1],
        option(
            "allow_always",
            ApprovalOptionKind::AllowAlways,
            "Always allow work in /work in this session"
        )
    );
    assert_eq!(options.len(), 3);
}

#[test]
fn an_option_from_before_plan_mode_does_not_end_it() {
    let [_, directory, _] = touch_suggestions();
    // Claude may not have carried out the switch to plan mode yet.
    for reported in [true, false] {
        let mut adapter = ready();
        feed(&mut adapter, &[touch_request()]);
        adapter.drain_outputs();
        if reported {
            switch(&mut adapter, set_plan(true), "plan");
        } else {
            adapter.handle_command(set_plan(true));
        }
        adapter.handle_command(set_level(AccessLevel::FullAccess));
        adapter.drain_outputs();

        let mut adapter = restart(&adapter);
        adapter.handle_command(answer_approval("allow_mode", None));
        let (answers, told) = requested(&mut adapter);
        let [answer] = answers.as_slice() else {
            panic!("expected one answer, got {answers:?}");
        };
        assert_eq!(answer["response"]["response"]["behavior"], "allow");
        assert_eq!(
            answer["response"]["response"]["updatedPermissions"],
            json!([directory])
        );
        // The option promised more than that.
        assert!(
            matches!(told.as_slice(), [event] if matches!(event.kind, EventKind::Notice { .. })),
            "{told:?}"
        );
    }
}

#[test]
fn a_refusal_to_leave_plan_mode_keeps_it_on() {
    let mut adapter = ready();
    switch(&mut adapter, set_plan(true), "plan");
    adapter.handle_command(set_level(AccessLevel::Auto));
    adapter.handle_command(set_plan(false));
    let (requests, _) = requested(&mut adapter);
    feed(&mut adapter, &[refused(&requests[0], "no")]);
    let reported = events(&mut adapter);
    assert!(matches!(reported[0].kind, EventKind::Notice { .. }));
    assert_eq!(
        reported[1..],
        [mode_changed(Some(AccessLevel::FullAccess), true)]
    );
    assert_eq!(
        switch(&mut adapter, set_plan(false), "bypassPermissions"),
        [mode_changed(Some(AccessLevel::FullAccess), false)]
    );
}

// --- Model and effort -------------------------------------------------------------------------

fn model_changed(model: &str, effort: Option<&str>) -> Event {
    Event::new(EventKind::ModelChanged {
        model: model.to_owned(),
        effort: effort.map(str::to_owned),
    })
}

/// Drains the one control request the adapter sends on its own, asserting its subtype.
fn own_request(adapter: &mut ClaudeAdapter, subtype: &str) -> Value {
    let (command_id, request) = written(adapter);
    assert_eq!(command_id, None);
    assert_eq!(request["request"], json!({"subtype": subtype}));
    request
}

#[test]
fn model_and_effort_go_through_the_flag_settings_and_report_what_applies() {
    let changes = [
        (
            CommandBody::SetModel {
                model: "haiku".to_owned(),
            },
            json!({"model": "haiku"}),
            vec![
                model_changed("claude-haiku-5-5", Some("high")),
                no_options(),
            ],
        ),
        (
            CommandBody::SetEffort {
                effort: "high".to_owned(),
            },
            json!({"effortLevel": "high"}),
            vec![model_changed("claude-haiku-5-5", Some("high"))],
        ),
    ];
    for (body, settings, expected) in changes {
        let mut adapter = ready();
        adapter.handle_command(command("cmd-1", body));
        let (command_id, request) = written(&mut adapter);
        assert_eq!(command_id, Some(CommandId::new("cmd-1")));
        assert_eq!(
            request["request"],
            json!({"subtype": "apply_flag_settings", "settings": settings})
        );

        // Claude says only that it took the settings, and ignores an effort it doesn't know.
        let mut applied = accepted(&request, json!(null));
        applied["response"]
            .as_object_mut()
            .unwrap()
            .remove("response");
        feed(&mut adapter, &[applied]);
        let mut adapter = restart(&adapter);
        let request = own_request(&mut adapter, "get_settings");
        let answer = json!({"effective": {"env": {"KEY": "secret"}}, "sources": [],
            "applied": {"model": "claude-haiku-5-5", "effort": "high", "advisor": null}});
        feed(&mut adapter, &[accepted(&request, answer)]);
        assert_eq!(events(&mut adapter), expected);
    }
}

#[test]
fn a_model_without_effort_levels_reports_none() {
    let mut adapter = ready();
    let model = "small".to_owned();
    adapter.handle_command(command("cmd-1", CommandBody::SetModel { model }));
    let (_, request) = written(&mut adapter);
    feed(&mut adapter, &[accepted(&request, json!({}))]);
    let request = own_request(&mut adapter, "get_settings");
    let answer = json!({"applied": {"model": "small", "effort": null}});
    feed(&mut adapter, &[accepted(&request, answer)]);
    assert_eq!(
        events(&mut adapter),
        [model_changed("small", None), no_options()]
    );
}

#[test]
fn a_refused_model_is_reported() {
    let mut adapter = ready();
    let model = "opus".to_owned();
    adapter.handle_command(command("cmd-1", CommandBody::SetModel { model }));
    let (_, request) = written(&mut adapter);
    feed(
        &mut adapter,
        &[refused(&request, "Your organization blocks opus")],
    );
    let (requests, reported) = requested(&mut adapter);
    assert!(matches!(
        &reported[0].kind,
        EventKind::Notice { level: NoticeLevel::Error, text }
            if text.contains("Your organization blocks opus")
    ));
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["request"], json!({"subtype": "get_settings"}));
    let answer = json!({"applied": {"model": "claude-haiku-5-5", "effort": "high"}});
    feed(&mut adapter, &[accepted(&requests[0], answer)]);
    assert_eq!(
        events(&mut adapter),
        [
            model_changed("claude-haiku-5-5", Some("high")),
            no_options()
        ]
    );
}

#[test]
fn settings_that_can_not_be_read_stay_out_of_the_log() {
    let mut adapter = ready();
    let model = "opus".to_owned();
    adapter.handle_command(command("cmd-1", CommandBody::SetModel { model }));
    let (_, request) = written(&mut adapter);
    feed(&mut adapter, &[accepted(&request, json!({}))]);
    let request = own_request(&mut adapter, "get_settings");
    let answer = json!({"effective": {"env": {"KEY": "hunter2"}}});
    feed(&mut adapter, &[accepted(&request, answer)]);
    let reported = events(&mut adapter);
    let EventKind::Notice { text, .. } = &reported[0].kind else {
        panic!("expected warning notice, got {reported:?}");
    };
    assert!(!text.contains("hunter2"), "{text}");
    assert_eq!(
        reported[1..],
        [
            model_changed("claude-haiku-5-5", Some("high")),
            no_options()
        ]
    );
}

#[test]
fn a_model_or_effort_the_user_types_is_reported_too() {
    for name in ["model", "effort"] {
        let mut adapter = ready();
        let typed = format!(
            "<command-name>/{name}</command-name>\n<command-message>{name}</command-message>"
        );
        feed(&mut adapter, &[common::replay("u-1", json!(typed))]);
        let (requests, echoed) = requested(&mut adapter);
        assert!(matches!(echoed[1].kind, EventKind::UserMessage { .. }));
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["request"], json!({"subtype": "get_settings"}));
    }
}

// --- Steering, commands and attachments -------------------------------------------------------

#[test]
fn a_steer_asks_claude_to_take_the_message_at_the_next_step() {
    let mut adapter = ready();
    let content = vec![ContentBlock::text("Also check the docs")];
    adapter.handle_command(command("cmd-1", CommandBody::Steer { content }));
    let (command_id, message) = written(&mut adapter);
    assert_eq!(command_id, Some(CommandId::new("cmd-1")));
    assert_eq!(message["type"], "user");
    assert_eq!(message["priority"], "next");
    assert_eq!(
        message["message"]["content"],
        json!([{"type": "text", "text": "Also check the docs"}])
    );

    // Its echo names the command, as a prompt's does.
    let uuid = message["uuid"].as_str().unwrap();
    let content = message["message"]["content"].clone();
    let mut adapter = restart(&adapter);
    feed(&mut adapter, &[common::replay(uuid, content)]);
    assert!(matches!(
        &events(&mut adapter)[1].kind,
        EventKind::UserMessage { command_id: Some(id), .. } if id.as_str() == "cmd-1"
    ));
}

#[test]
fn a_slash_command_reaches_claude_as_it_was_typed() {
    for typed in ["/compact keep the API notes", "/goal all tests pass"] {
        let mut adapter = ready();
        adapter.handle_command(Command::prompt_text(CommandId::new("cmd-1"), typed));
        let (_, message) = written(&mut adapter);
        assert_eq!(
            message["message"]["content"],
            json!([{"type": "text", "text": typed}])
        );
        assert_eq!(message.get("priority"), None);
    }
}

#[test]
fn what_a_slash_command_printed_is_not_a_user_message() {
    let mut adapter = ready();
    let mut summary = common::replay("u-1", json!("This session is being continued…"));
    summary["isReplay"] = json!(false);
    summary["isSynthetic"] = json!(true);
    let mut printed = common::replay(
        "u-2",
        json!("<local-command-stdout>Compacted </local-command-stdout>"),
    );
    printed["local_command_run"] = json!({"command": "compact", "args": ""});
    let echo = "<command-name>/compact</command-name>";
    feed(
        &mut adapter,
        &[summary, printed, common::replay("u-3", json!(echo))],
    );
    let events = events(&mut adapter);
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[1].anchor, Some(Anchor::claude_uuid("u-3")));
}

fn advertised() -> Value {
    json!([
        {"name": "compact", "description": "Free up context",
            "argumentHint": "<instructions>", "builtin": true},
        {"name": "review", "description": "", "argumentHint": ""},
    ])
}

fn harness_command(name: &str, kind: HarnessCommandKind) -> HarnessCommand {
    HarnessCommand {
        name: name.to_owned(),
        kind,
        description: None,
        argument_hint: None,
    }
}

fn compact_command() -> HarnessCommand {
    HarnessCommand {
        description: Some("Free up context".to_owned()),
        argument_hint: Some("<instructions>".to_owned()),
        ..harness_command("compact", HarnessCommandKind::Command)
    }
}

fn commands_changed(commands: Vec<HarnessCommand>) -> Event {
    Event::new(EventKind::CommandsChanged { commands })
}

#[test]
fn advertised_commands_are_published_at_the_start_and_when_they_change() {
    let mut adapter = adapter();
    let [request, ..] = common::startup(&mut adapter);
    let mut response = common::initialize_response(&request["request_id"]);
    response["response"]["response"]["commands"] = advertised();
    feed(&mut adapter, &[response]);
    // Until the first Turn, Claude doesn't say which of them are skills.
    assert_eq!(
        events(&mut adapter)[3..],
        [commands_changed(vec![
            compact_command(),
            harness_command("review", HarnessCommandKind::Command),
        ])]
    );

    let mut adapter = restart(&adapter);
    let mut init = init_with(&[]);
    init["skills"] = json!(["review", "deploy"]);
    feed(&mut adapter, &[init.clone(), init.clone()]);
    assert_eq!(
        events(&mut adapter),
        [commands_changed(vec![
            compact_command(),
            harness_command("review", HarnessCommandKind::Skill),
        ])]
    );

    let added = json!([{"name": "review"}, {"name": "ship"}]);
    let changed = json!({"type": "system", "subtype": "commands_changed", "commands": added});
    feed(&mut adapter, &[changed, init]);
    assert_eq!(
        events(&mut adapter),
        [commands_changed(vec![
            harness_command("review", HarnessCommandKind::Skill),
            harness_command("ship", HarnessCommandKind::Command),
        ])]
    );
}

#[test]
fn images_and_pdfs_become_claudes_own_content_blocks() {
    let adapter = ready();
    let image = adapter
        .native_attachment("image/png", b"\x89PNG\xff")
        .unwrap();
    assert_eq!(
        image,
        Attachment::native_with_media_type(
            "image/png",
            json!({"type": "image", "source": {
                "type": "base64", "media_type": "image/png", "data": "iVBOR/8="}})
        )
    );
    let pdf = adapter
        .native_attachment("application/pdf", b"%PDF")
        .unwrap();
    assert_eq!(
        pdf,
        Attachment::native_with_media_type(
            "application/pdf",
            json!({"type": "document", "source": {
                "type": "base64", "media_type": "application/pdf", "data": "JVBERg=="}})
        )
    );
    // Claude reads anything else from its path.
    for media_type in ["text/plain", "image/svg+xml", "application/zip"] {
        assert_eq!(adapter.native_attachment(media_type, b"x"), None);
    }
}

// --- What the live session supports -------------------------------------------------------------

#[test]
fn auto_mode_and_effort_are_dropped_when_no_model_has_them() {
    let capabilities = |models: Value| {
        let mut adapter = adapter();
        let [request, ..] = common::startup(&mut adapter);
        let mut response = common::initialize_response(&request["request_id"]);
        response["response"]["response"]["models"] = models;
        feed(&mut adapter, &[response]);
        match events(&mut adapter).remove(0).kind {
            EventKind::SessionStarted { capabilities, .. } => capabilities,
            other => panic!("expected the session, got {other:?}"),
        }
    };
    let all = capabilities(json!([
        {"value": "a", "supportsEffort": true},
        {"value": "b", "supportsAutoMode": true},
    ]));
    assert!(all.supports(Capability::SetEffort) && all.supports(Capability::AutoAccess));
    let neither = capabilities(json!([{"value": "a"}]));
    assert!(!neither.supports(Capability::SetEffort));
    assert!(!neither.supports(Capability::AutoAccess));
    assert!(neither.supports(Capability::SupervisedAccess));
}

// --- Every record boundary ------------------------------------------------------------------------

/// One step of a session: a line from Claude or a command from Steady.
enum Step {
    Line(Value),
    Command(Command),
}

/// A session that uses every control, with an approval, a question and a plan each left open
/// over several records.
fn controlled_session() -> Vec<Step> {
    let request_of = |number: u32| json!({"request_id": format!("stead-{number}")});
    let answer_to = |mut command: Command, id: &str| {
        match &mut command.body {
            CommandBody::AnswerApproval { request_id, .. }
            | CommandBody::AnswerQuestion { request_id, .. }
            | CommandBody::DismissQuestion { request_id } => *request_id = RequestId::new(id),
            other => panic!("not an answer: {other:?}"),
        }
        command
    };
    let mut init = init_with(&[UNANSWERED]);
    init["skills"] = json!(["review"]);
    init["permissionMode"] = json!("default");
    let echo = |id: &str| {
        json!({"type": "control_response", "response": {
        "subtype": "success", "request_id": id, "response": {"behavior": "allow"}}})
    };
    let [plan_call, plan_request] = plan_lines();
    let mut started = common::initialize_response(&json!("stead-1"));
    started["response"]["response"]["commands"] = advertised();
    vec![
        Step::Line(started),
        Step::Line(common::settings_response(
            &json!("stead-4"),
            json!({"model": "m", "effort": "high", "ultracode": false,
                "ultracodeRequested": false, "ultracodeAvailable": true}),
        )),
        Step::Command(set_level(AccessLevel::Supervised)),
        Step::Line(accepted(&request_of(5), json!({"mode": "default"}))),
        Step::Line(status("default")),
        Step::Line(init),
        Step::Line(with_id(touch_request(), "r-1")),
        Step::Line(with_id(ask(), "r-2")),
        Step::Line(json!({"type": "keep_alive"})),
        Step::Command(answer_to(answer_approval("allow_always", None), "r-1")),
        Step::Line(echo("r-1")),
        Step::Command(answer_to(dismiss(), "r-2")),
        Step::Line(echo("r-2")),
        Step::Command(command(
            "cmd-3",
            CommandBody::SetEffort {
                effort: "low".to_owned(),
            },
        )),
        Step::Line(accepted(&request_of(6), json!({}))),
        Step::Line(accepted(
            &request_of(7),
            json!({"applied": {"model": "m", "effort": "low", "ultracode": false,
                "ultracodeRequested": false, "ultracodeAvailable": true}}),
        )),
        Step::Command(set_plan(true)),
        Step::Line(accepted(&request_of(8), json!({"mode": "plan"}))),
        Step::Line(status("plan")),
        Step::Command(set_level(AccessLevel::FullAccess)),
        Step::Line(plan_call),
        Step::Line(with_id(plan_request, "r-3")),
        Step::Line(with_id(touch_request(), "r-4")),
        Step::Command(answer_to(answer_approval("allow", None), "r-3")),
        Step::Line(echo("r-3")),
        Step::Line(status("default")),
        Step::Line(accepted(
            &request_of(9),
            json!({"mode": "bypassPermissions"}),
        )),
        Step::Line(status("bypassPermissions")),
        Step::Line(json!({"type": "control_cancel_request", "request_id": "r-4"})),
        Step::Line(success()),
    ]
}

#[test]
fn open_requests_and_modes_resume_at_every_record_boundary() {
    let run = |cut: Option<usize>| {
        let mut adapter = adapter();
        let mut outputs = adapter.drain_outputs();
        for (number, step) in controlled_session().into_iter().enumerate() {
            if cut == Some(number) {
                let open = adapter.open_requests();
                adapter = restart(&adapter);
                assert_eq!(adapter.open_requests(), open, "resuming at step {number}");
            }
            match step {
                Step::Line(line) => feed(&mut adapter, &[line]),
                Step::Command(command) => adapter.handle_command(command),
            }
            outputs.extend(adapter.drain_outputs());
        }
        outputs
    };
    let uninterrupted = run(None);
    let stray = uninterrupted.iter().find(|output| {
        matches!(output, AdapterOutput::Event { event } if matches!(
            event.kind,
            EventKind::Notice { .. } | EventKind::Unrecognized { .. }
        ))
    });
    assert_eq!(stray, None);
    for cut in 0..controlled_session().len() {
        assert_eq!(run(Some(cut)), uninterrupted, "resuming at step {cut}");
    }
}

/// A Claude process outlives an upgrade of Steady, so the state that the older one saved has to
/// load. Steady would otherwise end the process.
#[test]
fn a_state_saved_before_these_controls_existed_still_loads() {
    let mut adapter = ready();
    let mut blob = adapter.save_state().unwrap();
    let fields = blob.payload.as_object_mut().unwrap();
    for field in [
        "open_requests",
        "unechoed_answers",
        "modes",
        "marks_unanswered",
        "unsorted_commands",
        "skills",
    ] {
        assert!(fields.remove(field).is_some(), "{field}");
    }
    let mut restored = ClaudeAdapter::restore_state(&blob).unwrap();
    for adapter in [&mut adapter, &mut restored] {
        feed(adapter, &[touch_request()]);
        assert_eq!(events(adapter).len(), 1);
    }
    // It learns the mode again when the next Turn starts.
    feed(&mut restored, &[init_with(&[])]);
    assert_eq!(
        events(&mut restored),
        [mode_changed(Some(AccessLevel::FullAccess), false)]
    );
}

// --- Ultracode and startup settings -----------------------------------------------------------

const ULTRACODE_DESCRIPTION: &str =
    "Claude may run larger workflows on its own. Uses more tokens and time per task.";

fn ultracode_reported(value: bool) -> Event {
    use stead_harness::model_option::{ModelOption, ModelOptionValue, ReportedModelOption};
    Event::new(EventKind::ModelOptionsChanged {
        options: vec![ReportedModelOption {
            option: ModelOption {
                id: "ultracode".to_owned(),
                name: "Ultracode".to_owned(),
                description: ULTRACODE_DESCRIPTION.to_owned(),
                category: None,
                choices: Vec::new(),
            },
            value: ModelOptionValue::Switch(value),
            held_back: None,
        }],
    })
}

fn no_options() -> Event {
    Event::new(EventKind::ModelOptionsChanged {
        options: Vec::new(),
    })
}

#[test]
fn ultracode_is_declared_with_its_description_and_capability() {
    use stead_harness::model_option::{DeclaredModelOptions, ModelOption};
    let adapter = adapter();
    assert!(
        adapter
            .static_capabilities()
            .supports(Capability::SetModelOption)
    );
    assert_eq!(
        adapter.model_options(),
        DeclaredModelOptions::Known(vec![ModelOption {
            id: "ultracode".to_owned(),
            name: "Ultracode".to_owned(),
            description: ULTRACODE_DESCRIPTION.to_owned(),
            category: None,
            choices: Vec::new(),
        }])
    );
}

#[test]
fn launch_holds_option_and_prompt_until_initialize_and_get_settings_answer_across_restart() {
    use stead_harness::model_option::ModelOptionValue;
    let mut adapter = adapter();
    let [init_req, _, _, settings_req] = common::startup(&mut adapter);
    assert_eq!(init_req["request"]["subtype"], "initialize");
    assert_eq!(settings_req["request"], json!({"subtype": "get_settings"}));

    // Option command and first prompt arrive before initialize or get_settings is answered.
    let set_ultra = command(
        "cmd-opt",
        CommandBody::SetModelOption {
            option: "ultracode".to_owned(),
            value: ModelOptionValue::Switch(true),
        },
    );
    let prompt = Command::prompt_text(CommandId::new("cmd-prompt"), "hello");
    adapter.handle_command(set_ultra);
    adapter.handle_command(prompt);
    assert_eq!(adapter.drain_outputs(), []);
    assert_eq!(
        adapter.held_commands(),
        [CommandId::new("cmd-opt"), CommandId::new("cmd-prompt")]
    );

    // Held commands survive a Steady restart before either response arrives.
    let mut adapter = restart(&adapter);
    assert_eq!(
        adapter.held_commands(),
        [CommandId::new("cmd-opt"), CommandId::new("cmd-prompt")]
    );

    // After initialize alone, commands stay held waiting for get_settings.
    feed(
        &mut adapter,
        &[common::initialize_response(&init_req["request_id"])],
    );
    let init_events = events(&mut adapter);
    assert!(
        init_events
            .iter()
            .any(|event| matches!(event.kind, EventKind::SessionStarted { .. }))
    );
    assert_eq!(
        adapter.held_commands(),
        [CommandId::new("cmd-opt"), CommandId::new("cmd-prompt")]
    );

    // `effective.ultracode` says true, but `applied.ultracode` says false; read `applied` only.
    let answer = json!({
        "effective": {"ultracode": true, "env": {"SECRET": "hunter2"}},
        "applied": {
            "model": "claude-opus-5-5",
            "effort": "medium",
            "ultracode": false,
            "ultracodeRequested": false,
            "ultracodeAvailable": true
        }
    });
    feed(&mut adapter, &[accepted(&settings_req, answer)]);
    let (writes, emitted) = requested(&mut adapter);
    assert_eq!(emitted, [ultracode_reported(false)]);
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(
        writes[0]["request"],
        json!({"subtype": "apply_flag_settings", "settings": {"ultracode": true}})
    );
    // The prompt still waits for the option command's round trip.
    assert_eq!(adapter.held_commands(), [CommandId::new("cmd-prompt")]);

    feed(&mut adapter, &[accepted(&writes[0], json!({}))]);
    let opt_settings = own_request(&mut adapter, "get_settings");
    let opt_answer = json!({
        "effective": {"ultracode": false},
        "applied": {
            "model": "claude-opus-5-5",
            "effort": "medium",
            "ultracode": true,
            "ultracodeRequested": true,
            "ultracodeAvailable": true
        }
    });
    feed(&mut adapter, &[accepted(&opt_settings, opt_answer)]);
    let (writes, emitted) = requested(&mut adapter);
    assert_eq!(emitted, [ultracode_reported(true)]);
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(writes[0]["type"], "user");
    assert_eq!(adapter.held_commands(), Vec::<CommandId>::new());
}

fn ready_with(applied: Value) -> ClaudeAdapter {
    let mut adapter = adapter();
    let [initialize, _, _, settings] = common::startup(&mut adapter);
    feed(
        &mut adapter,
        &[
            common::initialize_response(&initialize["request_id"]),
            common::settings_response(&settings["request_id"], applied),
        ],
    );
    adapter.drain_outputs();
    adapter
}

#[test]
fn effort_change_resends_ultracode_when_on_including_from_user_settings() {
    let mut adapter = ready_with(json!({
        "model": "claude-opus-5-5",
        "effort": "medium",
        "ultracode": true,
        "ultracodeRequested": true,
        "ultracodeAvailable": true,
    }));

    adapter.handle_command(command(
        "cmd-1",
        CommandBody::SetEffort {
            effort: "low".to_owned(),
        },
    ));
    let (_, req) = written(&mut adapter);
    assert_eq!(
        req["request"],
        json!({
            "subtype": "apply_flag_settings",
            "settings": {"effortLevel": "low", "ultracode": true},
        })
    );
    feed(&mut adapter, &[accepted(&req, json!({}))]);
    let settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &settings,
            json!({"applied": {
                "model": "claude-opus-5-5",
                "effort": "low",
                "ultracode": true,
                "ultracodeRequested": true,
                "ultracodeAvailable": true,
            }}),
        )],
    );
    // Unchanged options after effort must not emit a duplicate ModelOptionsChanged.
    assert_eq!(
        events(&mut adapter),
        [model_changed("claude-opus-5-5", Some("low"))]
    );

    // If ultracode changed anyway, emit ModelOptionsChanged after ModelChanged.
    adapter.handle_command(command(
        "cmd-2",
        CommandBody::SetEffort {
            effort: "high".to_owned(),
        },
    ));
    let (_, req) = written(&mut adapter);
    feed(&mut adapter, &[accepted(&req, json!({}))]);
    let settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &settings,
            json!({"applied": {
                "model": "claude-opus-5-5",
                "effort": "high",
                "ultracode": false,
                "ultracodeRequested": false,
                "ultracodeAvailable": true,
            }}),
        )],
    );
    assert_eq!(
        events(&mut adapter),
        [
            model_changed("claude-opus-5-5", Some("high")),
            ultracode_reported(false),
        ]
    );
}

#[test]
fn model_without_ultracode_clears_requested_flag_before_switching_back_and_does_not_loop() {
    let mut adapter = ready_with(json!({
        "model": "claude-opus-5-5",
        "effort": "high",
        "ultracode": true,
        "ultracodeRequested": true,
        "ultracodeAvailable": true,
    }));

    adapter.handle_command(command(
        "cmd-haiku",
        CommandBody::SetModel {
            model: "claude-haiku-4-5".to_owned(),
        },
    ));
    adapter.handle_command(command(
        "cmd-opus",
        CommandBody::SetModel {
            model: "opus".to_owned(),
        },
    ));
    let (_, haiku_req) = written(&mut adapter);
    assert_eq!(
        haiku_req["request"]["settings"],
        json!({"model": "claude-haiku-4-5"})
    );
    assert_eq!(adapter.held_commands(), [CommandId::new("cmd-opus")]);

    feed(&mut adapter, &[accepted(&haiku_req, json!({}))]);
    let haiku_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &haiku_settings,
            json!({"applied": {
                "model": "claude-haiku-4-5",
                "effort": null,
                "ultracode": false,
                "ultracodeRequested": true,
                "ultracodeAvailable": false,
            }}),
        )],
    );
    let (writes, emitted) = requested(&mut adapter);
    assert_eq!(
        emitted,
        [model_changed("claude-haiku-4-5", None), no_options()]
    );
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(
        writes[0]["request"],
        json!({"subtype": "apply_flag_settings", "settings": {"ultracode": false}})
    );
    assert_eq!(adapter.held_commands(), [CommandId::new("cmd-opus")]);

    // Even if Claude still reports ultracodeRequested: true, Clear does not loop infinitely.
    feed(&mut adapter, &[accepted(&writes[0], json!({}))]);
    let clear_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &clear_settings,
            json!({"applied": {
                "model": "claude-haiku-4-5",
                "effort": null,
                "ultracode": false,
                "ultracodeRequested": true,
                "ultracodeAvailable": false,
            }}),
        )],
    );
    let (writes, emitted) = requested(&mut adapter);
    assert_eq!(emitted, []);
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(writes[0]["request"]["settings"], json!({"model": "opus"}));
    assert_eq!(adapter.held_commands(), Vec::<CommandId>::new());
}

#[test]
fn startup_settings_before_initialize_waits_for_initialize_and_clears_unavailable_ultracode() {
    let mut adapter = adapter();
    let [initialize, _, _, settings] = common::startup(&mut adapter);
    let prompt = Command::prompt_text(CommandId::new("cmd-p"), "hi");
    adapter.handle_command(prompt);

    feed(
        &mut adapter,
        &[common::settings_response(
            &settings["request_id"],
            json!({
                "model": "claude-haiku-4-5",
                "effort": null,
                "ultracode": false,
                "ultracodeRequested": true,
                "ultracodeAvailable": false,
            }),
        )],
    );
    assert_eq!(adapter.drain_outputs(), []);
    assert_eq!(adapter.held_commands(), [CommandId::new("cmd-p")]);

    feed(
        &mut adapter,
        &[common::initialize_response(&initialize["request_id"])],
    );
    let (writes, emitted) = requested(&mut adapter);
    assert!(
        matches!(emitted[0].kind, EventKind::SessionStarted { .. }),
        "{emitted:?}"
    );
    assert_eq!(emitted.last(), Some(&no_options()));
    assert_eq!(
        writes[0]["request"],
        json!({"subtype": "apply_flag_settings", "settings": {"ultracode": false}})
    );
    assert_eq!(adapter.held_commands(), [CommandId::new("cmd-p")]);
}

#[test]
fn refused_or_invalid_option_and_unreadable_settings_emit_exact_contract() {
    use stead_harness::model_option::ModelOptionValue;
    let mut adapter = ready_with(json!({
        "model": "claude-opus-5-5",
        "effort": "high",
        "ultracode": true,
        "ultracodeRequested": true,
        "ultracodeAvailable": true,
    }));

    // Unknown option warns and repeats the last report unchanged.
    adapter.handle_command(command(
        "cmd-unknown",
        CommandBody::SetModelOption {
            option: "fast".to_owned(),
            value: ModelOptionValue::Switch(true),
        },
    ));
    let reported = events(&mut adapter);
    assert!(matches!(reported[0].kind, EventKind::Notice { .. }));
    assert_eq!(reported[1..], [ultracode_reported(true)]);

    // Refused option still re-reads settings and emits exactly one ModelOptionsChanged.
    adapter.handle_command(command(
        "cmd-opt",
        CommandBody::SetModelOption {
            option: "ultracode".to_owned(),
            value: ModelOptionValue::Switch(false),
        },
    ));
    let (_, req) = written(&mut adapter);
    feed(&mut adapter, &[refused(&req, "locked")]);
    let (requests, reported) = requested(&mut adapter);
    assert!(matches!(reported[0].kind, EventKind::Notice { .. }));
    assert_eq!(requests[0]["request"], json!({"subtype": "get_settings"}));
    feed(&mut adapter, &[refused(&requests[0], "unavailable")]);
    let reported = events(&mut adapter);
    assert!(matches!(reported[0].kind, EventKind::Notice { .. }));
    assert_eq!(reported[1..], [ultracode_reported(true)]);

    // Unreadable effort settings still emits ModelChanged and no ModelOptionsChanged.
    adapter.handle_command(command(
        "cmd-eff",
        CommandBody::SetEffort {
            effort: "low".to_owned(),
        },
    ));
    let (_, req) = written(&mut adapter);
    feed(&mut adapter, &[accepted(&req, json!({}))]);
    let eff_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &eff_settings,
            json!({"effective": {"KEY": "s3cr3t"}}),
        )],
    );
    let reported = events(&mut adapter);
    let EventKind::Notice { text, .. } = &reported[0].kind else {
        panic!("expected warning notice, got {reported:?}");
    };
    assert!(!text.contains("s3cr3t"), "{text}");
    assert_eq!(
        reported[1..],
        [model_changed("claude-opus-5-5", Some("high"))]
    );
}

#[test]
fn withdrawing_a_held_prompt_removes_it_before_startup_finishes() {
    use stead_harness::event::WithdrawalOutcome;
    let mut adapter = adapter();
    let [initialize, _, _, settings] = common::startup(&mut adapter);
    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-p"), "hi"));
    adapter.handle_command(command(
        "cmd-w",
        CommandBody::WithdrawSteer {
            steer: CommandId::new("cmd-p"),
        },
    ));
    assert_eq!(
        events(&mut adapter),
        [Event::new(EventKind::SteerWithdrawalFinished {
            steer: CommandId::new("cmd-p"),
            outcome: WithdrawalOutcome::Withdrawn,
        })]
    );
    assert_eq!(adapter.held_commands(), Vec::<CommandId>::new());
    feed(
        &mut adapter,
        &[
            common::initialize_response(&initialize["request_id"]),
            common::settings_response(
                &settings["request_id"],
                json!({"model": "claude-haiku-5-5", "effort": "high"}),
            ),
        ],
    );
    let (writes, _) = requested(&mut adapter);
    assert_eq!(writes, Vec::<Value>::new());
}

#[test]
fn setting_ultracode_then_effort_holds_effort_until_ultracode_reads_back() {
    use stead_harness::model_option::ModelOptionValue;
    let mut adapter = ready_with(json!({
        "model": "claude-opus-5-5",
        "effort": "medium",
        "ultracode": false,
        "ultracodeRequested": false,
        "ultracodeAvailable": true,
    }));
    adapter.handle_command(command(
        "cmd-opt",
        CommandBody::SetModelOption {
            option: "ultracode".to_owned(),
            value: ModelOptionValue::Switch(true),
        },
    ));
    adapter.handle_command(command(
        "cmd-eff",
        CommandBody::SetEffort {
            effort: "low".to_owned(),
        },
    ));
    let (_, opt_req) = written(&mut adapter);
    assert_eq!(opt_req["request"]["settings"], json!({"ultracode": true}));
    assert_eq!(adapter.held_commands(), [CommandId::new("cmd-eff")]);

    feed(&mut adapter, &[accepted(&opt_req, json!({}))]);
    let opt_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &opt_settings,
            json!({"applied": {
                "model": "claude-opus-5-5",
                "effort": "medium",
                "ultracode": true,
                "ultracodeRequested": true,
                "ultracodeAvailable": true,
            }}),
        )],
    );
    let (writes, emitted) = requested(&mut adapter);
    assert_eq!(emitted, [ultracode_reported(true)]);
    assert_eq!(
        writes[0]["request"]["settings"],
        json!({"effortLevel": "low", "ultracode": true})
    );
}

#[test]
fn an_interrupt_follows_a_prompt_held_at_launch() {
    let mut adapter = adapter();
    let [initialize, _, _, settings] = common::startup(&mut adapter);
    adapter.handle_command(Command::prompt_text(CommandId::new("cmd-p"), "hi"));
    adapter.handle_command(Command::interrupt(CommandId::new("cmd-i")));
    assert_eq!(adapter.drain_outputs(), []);
    assert_eq!(
        adapter.held_commands(),
        [CommandId::new("cmd-p"), CommandId::new("cmd-i")]
    );
    feed(
        &mut adapter,
        &[
            common::initialize_response(&initialize["request_id"]),
            common::settings_response(
                &settings["request_id"],
                json!({"model": "claude-haiku-5-5", "effort": "high"}),
            ),
        ],
    );
    let (writes, _) = requested(&mut adapter);
    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(writes[0]["type"], "user");
    assert_eq!(writes[1]["request"], json!({"subtype": "interrupt"}));
}

#[test]
fn observed_model_switch_with_unchanged_options_re_reports_options_after_first_model_change() {
    let mut adapter = ready_with(json!({
        "model": "claude-opus-5-5",
        "effort": "high",
        "ultracode": false,
        "ultracodeRequested": false,
        "ultracodeAvailable": true,
    }));
    let typed = |name: &str| {
        format!("<command-name>/{name}</command-name>\n<command-message>{name}</command-message>")
    };

    // Before any ModelChanged has been emitted, an observed model switch does not repeat options.
    feed(
        &mut adapter,
        &[common::replay("u-1", json!(typed("model")))],
    );
    let (requests, _) = requested(&mut adapter);
    assert_eq!(requests.len(), 1);
    feed(
        &mut adapter,
        &[accepted(
            &requests[0],
            json!({"applied": {
                "model": "claude-sonnet-5-6",
                "effort": "high",
                "ultracode": false,
                "ultracodeRequested": false,
                "ultracodeAvailable": true,
            }}),
        )],
    );
    assert_eq!(
        events(&mut adapter),
        [model_changed("claude-sonnet-5-6", Some("high"))]
    );

    // After a ModelChanged (including across a Steady restart), an observed switch to another
    // model with unchanged options must follow ModelChanged with ModelOptionsChanged.
    let mut adapter = restart(&adapter);
    feed(
        &mut adapter,
        &[common::replay("u-2", json!(typed("model")))],
    );
    let (requests, _) = requested(&mut adapter);
    assert_eq!(requests.len(), 1);
    feed(
        &mut adapter,
        &[accepted(
            &requests[0],
            json!({"applied": {
                "model": "claude-opus-5-5",
                "effort": "high",
                "ultracode": false,
                "ultracodeRequested": false,
                "ultracodeAvailable": true,
            }}),
        )],
    );
    assert_eq!(
        events(&mut adapter),
        [
            model_changed("claude-opus-5-5", Some("high")),
            ultracode_reported(false),
        ]
    );

    // An observed effort change on the same model still omits an unchanged ModelOptionsChanged.
    feed(
        &mut adapter,
        &[common::replay("u-3", json!(typed("effort")))],
    );
    let (requests, _) = requested(&mut adapter);
    assert_eq!(requests.len(), 1);
    feed(
        &mut adapter,
        &[accepted(
            &requests[0],
            json!({"applied": {
                "model": "claude-opus-5-5",
                "effort": "low",
                "ultracode": false,
                "ultracodeRequested": false,
                "ultracodeAvailable": true,
            }}),
        )],
    );
    assert_eq!(
        events(&mut adapter),
        [model_changed("claude-opus-5-5", Some("low"))]
    );
}

#[test]
fn effort_side_effect_options_report_is_deferred_while_ultracode_or_model_is_pending() {
    use stead_harness::model_option::ModelOptionValue;

    // When `SetEffort` is in flight and `SetModelOption("ultracode", ...)` is queued behind it,
    // an option change observed on `SetEffort`'s `get_settings` must not emit an unsolicited
    // `ModelOptionsChanged` before the deferred `SetModelOption` runs and reports the updated
    // state.
    let mut adapter = ready_with(json!({
        "model": "claude-opus-5-5",
        "effort": "medium",
        "ultracode": true,
        "ultracodeRequested": true,
        "ultracodeAvailable": true,
    }));
    adapter.handle_command(command(
        "cmd-effort",
        CommandBody::SetEffort {
            effort: "high".to_owned(),
        },
    ));
    adapter.handle_command(command(
        "cmd-ultra",
        CommandBody::SetModelOption {
            option: "ultracode".to_owned(),
            value: ModelOptionValue::Switch(true),
        },
    ));
    let (_, effort_req) = written(&mut adapter);
    feed(&mut adapter, &[accepted(&effort_req, json!({}))]);
    let effort_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &effort_settings,
            json!({"applied": {
                "model": "claude-opus-5-5",
                "effort": "high",
                "ultracode": false,
                "ultracodeRequested": false,
                "ultracodeAvailable": true,
            }}),
        )],
    );
    let (writes, emitted) = requested(&mut adapter);
    assert_eq!(emitted, [model_changed("claude-opus-5-5", Some("high"))]);
    assert_eq!(writes.len(), 1);
    assert_eq!(
        writes[0]["request"],
        json!({
            "subtype": "apply_flag_settings",
            "settings": {"ultracode": true},
        })
    );
    feed(&mut adapter, &[accepted(&writes[0], json!({}))]);
    let ultra_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &ultra_settings,
            json!({"applied": {
                "model": "claude-opus-5-5",
                "effort": "high",
                "ultracode": true,
                "ultracodeRequested": true,
                "ultracodeAvailable": true,
            }}),
        )],
    );
    assert_eq!(events(&mut adapter), [ultracode_reported(true)]);

    // The same holds when both `SetModelOption("ultracode", ...)` and `SetModel` are queued behind
    // `SetEffort`, and when only `SetModel` is queued behind `SetEffort`.
    let mut adapter = ready_with(json!({
        "model": "claude-opus-5-5",
        "effort": "medium",
        "ultracode": true,
        "ultracodeRequested": true,
        "ultracodeAvailable": true,
    }));
    adapter.handle_command(command(
        "cmd-effort-2",
        CommandBody::SetEffort {
            effort: "low".to_owned(),
        },
    ));
    adapter.handle_command(command(
        "cmd-ultra-2",
        CommandBody::SetModelOption {
            option: "ultracode".to_owned(),
            value: ModelOptionValue::Switch(false),
        },
    ));
    adapter.handle_command(command(
        "cmd-model-2",
        CommandBody::SetModel {
            model: "claude-sonnet-5-6".to_owned(),
        },
    ));
    let (_, effort_req) = written(&mut adapter);
    feed(&mut adapter, &[accepted(&effort_req, json!({}))]);
    let effort_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &effort_settings,
            json!({"applied": {
                "model": "claude-opus-5-5",
                "effort": "low",
                "ultracode": false,
                "ultracodeRequested": false,
                "ultracodeAvailable": true,
            }}),
        )],
    );
    let (writes, emitted) = requested(&mut adapter);
    assert_eq!(emitted, [model_changed("claude-opus-5-5", Some("low"))]);
    assert_eq!(writes.len(), 1);
    feed(&mut adapter, &[accepted(&writes[0], json!({}))]);
    let ultra_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &ultra_settings,
            json!({"applied": {
                "model": "claude-opus-5-5",
                "effort": "low",
                "ultracode": false,
                "ultracodeRequested": false,
                "ultracodeAvailable": true,
            }}),
        )],
    );
    let (writes, emitted) = requested(&mut adapter);
    assert_eq!(emitted, [ultracode_reported(false)]);
    assert_eq!(writes.len(), 1);
    feed(&mut adapter, &[accepted(&writes[0], json!({}))]);
    let model_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &model_settings,
            json!({"applied": {
                "model": "claude-sonnet-5-6",
                "effort": "low",
                "ultracode": false,
                "ultracodeRequested": false,
                "ultracodeAvailable": false,
            }}),
        )],
    );
    assert_eq!(
        events(&mut adapter),
        [
            model_changed("claude-sonnet-5-6", Some("low")),
            no_options()
        ]
    );

    // And when only `SetModel` is queued behind `SetEffort`, `SetEffort`'s side-effect option
    // change is also held back until `SetModel`'s report.
    let mut adapter = ready_with(json!({
        "model": "claude-opus-5-5",
        "effort": "medium",
        "ultracode": true,
        "ultracodeRequested": true,
        "ultracodeAvailable": true,
    }));
    adapter.handle_command(command(
        "cmd-effort-3",
        CommandBody::SetEffort {
            effort: "low".to_owned(),
        },
    ));
    adapter.handle_command(command(
        "cmd-model-3",
        CommandBody::SetModel {
            model: "claude-sonnet-5-6".to_owned(),
        },
    ));
    let (_, effort_req) = written(&mut adapter);
    feed(&mut adapter, &[accepted(&effort_req, json!({}))]);
    let effort_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &effort_settings,
            json!({"applied": {
                "model": "claude-opus-5-5",
                "effort": "low",
                "ultracode": false,
                "ultracodeRequested": false,
                "ultracodeAvailable": true,
            }}),
        )],
    );
    let (writes, emitted) = requested(&mut adapter);
    assert_eq!(emitted, [model_changed("claude-opus-5-5", Some("low"))]);
    assert_eq!(writes.len(), 1);
    feed(&mut adapter, &[accepted(&writes[0], json!({}))]);
    let model_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &model_settings,
            json!({"applied": {
                "model": "claude-sonnet-5-6",
                "effort": "low",
                "ultracode": false,
                "ultracodeRequested": false,
                "ultracodeAvailable": false,
            }}),
        )],
    );
    assert_eq!(
        events(&mut adapter),
        [
            model_changed("claude-sonnet-5-6", Some("low")),
            no_options()
        ]
    );
}

#[test]
fn clear_ultracode_options_report_is_deferred_while_model_change_is_pending() {
    // When `SetModel` triggers `ClearUltracode` while another `SetModel` is deferred behind it,
    // `SettingsReason::Clear` must not emit an unsolicited `ModelOptionsChanged` even if options
    // changed in the meantime.
    let mut adapter = ready_with(json!({
        "model": "claude-opus-5-5",
        "effort": "high",
        "ultracode": true,
        "ultracodeRequested": true,
        "ultracodeAvailable": true,
    }));
    adapter.handle_command(command(
        "cmd-haiku",
        CommandBody::SetModel {
            model: "claude-haiku-4-5".to_owned(),
        },
    ));
    adapter.handle_command(command(
        "cmd-opus",
        CommandBody::SetModel {
            model: "opus".to_owned(),
        },
    ));
    let (_, haiku_req) = written(&mut adapter);
    feed(&mut adapter, &[accepted(&haiku_req, json!({}))]);
    let haiku_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &haiku_settings,
            json!({"applied": {
                "model": "claude-haiku-4-5",
                "effort": null,
                "ultracode": false,
                "ultracodeRequested": true,
                "ultracodeAvailable": false,
            }}),
        )],
    );
    let (writes, emitted) = requested(&mut adapter);
    assert_eq!(
        emitted,
        [model_changed("claude-haiku-4-5", None), no_options()]
    );
    assert_eq!(writes.len(), 1);
    feed(&mut adapter, &[accepted(&writes[0], json!({}))]);
    let clear_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &clear_settings,
            json!({"applied": {
                "model": "claude-haiku-4-5",
                "effort": null,
                "ultracode": false,
                "ultracodeRequested": false,
                "ultracodeAvailable": true,
            }}),
        )],
    );
    let (writes, emitted) = requested(&mut adapter);
    assert!(
        emitted.is_empty(),
        "Clear must not emit while SetModel is deferred: {emitted:?}"
    );
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0]["request"]["settings"], json!({"model": "opus"}));

    // The same holds when `SetModelOption("ultracode", ...)` is deferred behind `ClearUltracode`.
    use stead_harness::model_option::ModelOptionValue;
    let mut adapter = ready_with(json!({
        "model": "claude-opus-5-5",
        "effort": "high",
        "ultracode": true,
        "ultracodeRequested": true,
        "ultracodeAvailable": true,
    }));
    adapter.handle_command(command(
        "cmd-haiku-2",
        CommandBody::SetModel {
            model: "claude-haiku-4-5".to_owned(),
        },
    ));
    adapter.handle_command(command(
        "cmd-ultra-clear",
        CommandBody::SetModelOption {
            option: "ultracode".to_owned(),
            value: ModelOptionValue::Switch(true),
        },
    ));
    let (_, haiku_req) = written(&mut adapter);
    feed(&mut adapter, &[accepted(&haiku_req, json!({}))]);
    let haiku_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &haiku_settings,
            json!({"applied": {
                "model": "claude-haiku-4-5",
                "effort": null,
                "ultracode": false,
                "ultracodeRequested": true,
                "ultracodeAvailable": false,
            }}),
        )],
    );
    let (writes, emitted) = requested(&mut adapter);
    assert_eq!(
        emitted,
        [model_changed("claude-haiku-4-5", None), no_options()]
    );
    assert_eq!(writes.len(), 1);
    feed(&mut adapter, &[accepted(&writes[0], json!({}))]);
    let clear_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &clear_settings,
            json!({"applied": {
                "model": "claude-haiku-4-5",
                "effort": null,
                "ultracode": false,
                "ultracodeRequested": false,
                "ultracodeAvailable": true,
            }}),
        )],
    );
    let (writes, emitted) = requested(&mut adapter);
    assert!(
        emitted.is_empty(),
        "Clear must not emit while SetModelOption(\"ultracode\") is deferred: {emitted:?}"
    );
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0]["request"]["settings"], json!({"ultracode": true}));
}

#[test]
fn effort_side_effect_options_report_is_deferred_for_invalid_ultracode_and_preserves_unknown_order()
{
    use stead_harness::model_option::ModelOptionValue;

    // Even when a deferred `SetModelOption("ultracode", ...)` carries an invalid value (so it
    // answers synchronously without a new `get_settings`), `SetEffort` must hold back its
    // side-effect `ModelOptionsChanged` and let the invalid `ultracode` answer carry the latest
    // observed state once (never twice).
    let mut adapter = ready_with(json!({
        "model": "claude-opus-5-5",
        "effort": "medium",
        "ultracode": true,
        "ultracodeRequested": true,
        "ultracodeAvailable": true,
    }));
    adapter.handle_command(command(
        "cmd-effort",
        CommandBody::SetEffort {
            effort: "high".to_owned(),
        },
    ));
    adapter.handle_command(command(
        "cmd-bad-ultra",
        CommandBody::SetModelOption {
            option: "ultracode".to_owned(),
            value: ModelOptionValue::Choice("invalid".to_owned()),
        },
    ));
    let (_, effort_req) = written(&mut adapter);
    feed(&mut adapter, &[accepted(&effort_req, json!({}))]);
    let effort_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &effort_settings,
            json!({"applied": {
                "model": "claude-opus-5-5",
                "effort": "high",
                "ultracode": false,
                "ultracodeRequested": false,
                "ultracodeAvailable": true,
            }}),
        )],
    );
    let emitted = events(&mut adapter);
    assert_eq!(emitted.len(), 3, "{emitted:?}");
    assert_eq!(emitted[0], model_changed("claude-opus-5-5", Some("high")));
    assert!(matches!(emitted[1].kind, EventKind::Notice { .. }));
    assert_eq!(emitted[2], ultracode_reported(false));

    // When an unknown option is queued ahead of that invalid `ultracode`, the unknown option's
    // synchronous answer repeats the previously reported `[ultracode=true]` (so Steady sees
    // `before == now` and drains the unknown option), and the invalid `ultracode` answer then
    // carries the updated `[ultracode=false]`.
    let mut adapter = ready_with(json!({
        "model": "claude-opus-5-5",
        "effort": "medium",
        "ultracode": true,
        "ultracodeRequested": true,
        "ultracodeAvailable": true,
    }));
    adapter.handle_command(command(
        "cmd-effort-2",
        CommandBody::SetEffort {
            effort: "low".to_owned(),
        },
    ));
    adapter.handle_command(command(
        "cmd-unknown",
        CommandBody::SetModelOption {
            option: "fast".to_owned(),
            value: ModelOptionValue::Switch(true),
        },
    ));
    adapter.handle_command(command(
        "cmd-bad-ultra-2",
        CommandBody::SetModelOption {
            option: "ultracode".to_owned(),
            value: ModelOptionValue::Choice("invalid".to_owned()),
        },
    ));
    let (_, effort_req) = written(&mut adapter);
    feed(&mut adapter, &[accepted(&effort_req, json!({}))]);
    let effort_settings = own_request(&mut adapter, "get_settings");
    feed(
        &mut adapter,
        &[accepted(
            &effort_settings,
            json!({"applied": {
                "model": "claude-opus-5-5",
                "effort": "low",
                "ultracode": false,
                "ultracodeRequested": false,
                "ultracodeAvailable": true,
            }}),
        )],
    );
    let emitted = events(&mut adapter);
    assert_eq!(emitted.len(), 5, "{emitted:?}");
    assert_eq!(emitted[0], model_changed("claude-opus-5-5", Some("low")));
    assert!(matches!(emitted[1].kind, EventKind::Notice { .. }));
    assert_eq!(emitted[2], ultracode_reported(true));
    assert!(matches!(emitted[3].kind, EventKind::Notice { .. }));
    assert_eq!(emitted[4], ultracode_reported(false));
}
