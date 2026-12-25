//! Cutting items short, and the text that streams into them, so that each fits in one frame.

use serde_json::{Value, json};
use stead_protocol::ControlFrame;
use stead_protocol::codec::{Frame, length_prefixed};
use stead_protocol::stream::ThreadLogSnapshotChunk;
use stead_protocol::thread_log::limit::{MAX_ITEM_LEN, TextBudget, cut_item, cut_new_item};
use stead_protocol::thread_log::{Item, ItemKind, Resolution};

// Spelled out rather than taken from `limit::CUT_MARKER`, so the tests pin what users see.
const MARKER: &str = "\n[Steady cut this short: it was too long to send]";

fn item(kind: Value) -> Item {
    let mut item = json!({ "id": "item-1", "session_index": 0, "anchor": "a", "origin": "live" });
    let fields = kind.as_object().unwrap().clone();
    item.as_object_mut().unwrap().extend(fields);
    serde_json::from_value(item).unwrap()
}

fn message(text: &str) -> Item {
    item(json!({ "type": "assistant_message", "text": text }))
}

fn text(item: &Item) -> &str {
    match &item.kind {
        ItemKind::AssistantMessage { text } => text,
        other => panic!("not a message: {other:?}"),
    }
}

fn json_len(item: &Item) -> usize {
    serde_json::to_string(item).unwrap().len()
}

/// Cuts `item` to `max`, checking that the length it is said to take is right and fits.
fn cut(item: Item, max: usize) -> Item {
    let (cut, len) = cut_item(item, max);
    assert_eq!(len, json_len(&cut));
    assert!(len <= max, "{len} bytes are over {max}");
    cut
}

#[test]
fn an_item_at_the_limit_is_unchanged_and_one_a_byte_over_is_cut() {
    let whole = message(&"x".repeat(5000));
    let len = json_len(&whole);
    assert_eq!(cut(whole.clone(), len), whole);

    let shorter = cut(whole, len - 1);
    assert!(text(&shorter).starts_with("xxxx"));
    assert!(text(&shorter).ends_with(MARKER));
}

#[test]
fn a_cut_counts_what_json_escapes_and_keeps_characters_whole() {
    for char in ["\u{1}", "\"", "\n", "é", "🦀", "\u{7f}"] {
        let shorter = cut(message(&char.repeat(20_000)), 10_000);
        let kept = text(&shorter).strip_suffix(MARKER).unwrap();
        assert_eq!(kept, char.repeat(kept.len() / char.len()));
        // It keeps as much as fits, to within one character.
        assert!(json_len(&shorter) > 10_000 - 6, "{char:?}");
    }
}

#[test]
fn only_the_longest_strings_of_a_tool_call_are_cut() {
    let call = item(json!({
        "type": "tool_call",
        "call_id": "call-1",
        "tool_name": "Edit",
        "tool_kind": "edit",
        "input": { "path": "/a", "count": 1.5, "edits": [{ "old": "o".repeat(900), "new": "n".repeat(50_000) }] },
        "title": "Edit /a",
        "output": "p".repeat(60_000),
        "status": "completed",
    }));
    let shorter = cut(call.clone(), 20_000);
    let (mut before, mut after) = (json!(call), json!(shorter));
    for path in ["/input/edits/0/new", "/output"] {
        let cut = after.pointer_mut(path).unwrap().take();
        assert!(cut.as_str().unwrap().ends_with(MARKER), "{path}");
        before.pointer_mut(path).unwrap().take();
    }
    assert_eq!(after, before);
}

#[test]
fn an_item_of_too_many_short_strings_becomes_a_placeholder_in_its_place() {
    let todo = json!({ "text": "Run the tests", "status": "pending" });
    let list = item(json!({ "type": "todo_list", "todos": vec![todo; 1000] }));
    let placeholder = cut(list.clone(), 10_000);
    let ItemKind::Unknown { name, raw } = &placeholder.kind else {
        panic!("not a placeholder: {placeholder:?}");
    };
    assert_eq!(name, "todo_list");
    assert_eq!(raw, MARKER.trim_start());
    assert_eq!(
        Item {
            kind: list.kind.clone(),
            ..placeholder
        },
        list
    );
}

#[test]
fn an_input_of_too_many_short_strings_is_replaced_and_the_rest_of_its_tool_call_kept() {
    let call = |input: Value| {
        item(json!({
            "type": "tool_call",
            "call_id": "call-1",
            "tool_name": "Edit",
            "tool_kind": "edit",
            "input": input,
            "title": "Edit /a",
            "output": "done",
            "status": "completed",
        }))
    };
    let shorter = cut(call(json!(vec!["a file"; 2000])), 10_000);
    assert_eq!(shorter, call(json!(MARKER.trim_start())));
}

#[test]
fn a_new_item_at_the_limit_is_unchanged_and_one_over_it_leaves_room_for_more() {
    let besides_text = json_len(&message(""));
    let at_the_limit = message(&"x".repeat(MAX_ITEM_LEN - besides_text));
    let (item, mut budget) = cut_new_item(at_the_limit.clone());
    assert!(item == at_the_limit);
    assert_eq!(budget.take("x").unwrap(), MARKER);

    let (item, mut budget) = cut_new_item(message(&"x".repeat(MAX_ITEM_LEN)));
    assert!(text(&item).ends_with(MARKER));
    let more = "x".repeat(1024 * 1024);
    assert!(budget.take(&more).unwrap() == more);
}

#[test]
fn streamed_text_is_appended_until_the_item_is_full_and_marked_once() {
    let mut budget = TextBudget::for_item_len(MAX_ITEM_LEN - 10);
    assert_eq!(budget.take("12345").unwrap(), "12345");
    assert_eq!(budget.take("").unwrap(), "");
    // Two characters that take two bytes each as JSON leave room for one byte.
    assert_eq!(budget.take("\"\"éé").unwrap(), format!("\"\"{MARKER}"));
    assert_eq!(budget.take("more"), None);
    // The budget is kept as JSON between entries.
    let mut kept: TextBudget = serde_json::from_value(json!(budget)).unwrap();
    assert_eq!(kept.take("more"), None);
}

#[test]
fn an_item_cut_to_the_limit_fits_in_a_frame() {
    let (item, _) = cut_item(message(&"\u{1}".repeat(4 * 1024 * 1024)), MAX_ITEM_LEN);
    let frame = Frame::Control(ControlFrame::ThreadLogSnapshotChunk(
        ThreadLogSnapshotChunk {
            subscription_id: u32::MAX,
            items: vec![item],
        },
    ));
    assert!(length_prefixed::encode(&frame).is_ok());
}

#[test]
fn an_answer_as_long_as_can_be_still_fits_beside_what_it_answers() {
    use stead_protocol::request::MAX_MESSAGE_LEN;

    let long = "x".repeat(MAX_ITEM_LEN - 1024);
    let approval = json!({ "type": "approval_request", "request_id": "r", "tool_name": "Write",
        "tool_kind": "edit", "input": { "content": long }, "title": "Write",
        "can_always_allow": false });
    let question = json!({ "type": "question", "request_id": "r", "blocking": true,
        "prompts": [{ "id": "p", "text": long, "choices": [], "multi_select": false,
            "free_text": true, "required": true }] });
    // Each of these takes six bytes as JSON.
    let answer = "\u{1}".repeat(MAX_MESSAGE_LEN);
    for kind in [approval, question] {
        let (mut item, _) = cut_new_item(item(kind));
        item.resolution = Some(Resolution {
            answer: json!({ "message": answer }),
            device_id: None,
            thread_id: None,
        });
        assert!(json_len(&item) <= MAX_ITEM_LEN);
    }
}
