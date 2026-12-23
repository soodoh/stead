//! The layout document's rules and edits. Worked examples for `validate` and each operation
//! come first, then re-applying one after a conflict, then Steady's check of a client's edit, then
//! the properties that hold for any sequence of edits.

use proptest::prelude::*;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use stead_protocol::layout::{
    ClientEditRefusal, LayoutOp, LayoutRefusal, LayoutViolation, MAX_SPLIT_DEPTH, MoveDirection,
    Reapplied, SplitDirection, Tab, TabId, TabKind, TabPosition, TerminalId, ThreadLayout, Weight,
};

fn trm(id: &str) -> TerminalId {
    TerminalId::new(id)
}

fn tab(id: &str) -> TabId {
    TabId::new(id)
}

fn weight(value: f64) -> Weight {
    Weight::new(value).unwrap()
}

fn pane(terminal: &str) -> Value {
    json!({ "pane": terminal })
}

fn split<const N: usize>(direction: &str, children: [(f64, Value); N]) -> Value {
    let children = children.map(|(weight, node)| json!({ "weight": weight, "node": node }));
    json!({ "split": direction, "children": children.as_slice() })
}

fn beside<const N: usize>(children: [(f64, Value); N]) -> Value {
    split("beside", children)
}

fn below<const N: usize>(children: [(f64, Value); N]) -> Value {
    split("below", children)
}

fn terminal_tab(id: &str, root: Value) -> Value {
    json!({ "id": id, "kind": "terminal", "name": null, "root": root })
}

/// A Tab of a kind this build doesn't know. Its other fields are named like a terminal Tab's,
/// but don't mean the same.
fn browser_tab(id: &str) -> Value {
    json!({
        "id": id,
        "kind": "browser",
        "name": ["docs"],
        "root": { "pane": "a", "zoom": 1.0 },
        "url": "http://localhost:3000/",
    })
}

/// A document at revision 12.
fn layout<const N: usize>(conversation_pane: Value, tabs: [Value; N]) -> ThreadLayout {
    let document = json!({
        "version": 1,
        "revision": 12,
        "conversation_pane": conversation_pane,
        "tabs": tabs.as_slice(),
    });
    serde_json::from_value(document).unwrap()
}

/// A document with only these Tabs.
fn tabs<const N: usize>(tabs: [Value; N]) -> ThreadLayout {
    layout(Value::Null, tabs)
}

/// The spec's example: the conversation Pane holds `c`, Tab `one` holds `a` beside `b` above
/// `d`, and Tab `two` holds `t`.
fn example() -> ThreadLayout {
    let one = beside([
        (1.0, pane("a")),
        (1.0, below([(2.0, pane("b")), (1.0, pane("d"))])),
    ]);
    layout(
        json!({ "terminal": "c", "visible": false }),
        [terminal_tab("one", one), terminal_tab("two", pane("t"))],
    )
}

/// `op` turns the valid `before` into the valid `after`.
#[track_caller]
fn applies(before: &ThreadLayout, op: LayoutOp, after: ThreadLayout) {
    assert_eq!(before.validate(|_| true), Ok(()));
    assert_eq!(after.validate(|_| true), Ok(()));
    assert_eq!(op.apply(before), Ok(after), "{op:?}");
}

#[track_caller]
fn refuses(before: &ThreadLayout, op: LayoutOp, refusal: LayoutRefusal) {
    assert_eq!(op.apply(before), Err(refusal), "{op:?}");
}

// `validate`

#[test]
fn validate_accepts_the_example_and_asks_about_every_terminal() {
    let mut asked = Vec::new();
    let result = example().validate(|terminal| {
        asked.push(terminal.to_string());
        true
    });
    assert_eq!(result, Ok(()));
    assert_eq!(asked, ["c", "a", "b", "d", "t"]);
}

#[test]
fn validate_rejects_a_terminal_that_the_caller_does_not_allow() {
    for id in ["c", "b", "t"] {
        assert_eq!(
            example().validate(|terminal| *terminal != trm(id)),
            Err(LayoutViolation::TerminalNotAllowed(trm(id)))
        );
    }
}

#[test]
fn validate_rejects_a_terminal_that_appears_twice() {
    let conversation = json!({ "terminal": "a", "visible": true });
    let twice = Err(LayoutViolation::DuplicateTerminal(trm("a")));
    for document in [
        layout(conversation, [terminal_tab("one", pane("a"))]),
        tabs([terminal_tab(
            "one",
            beside([(1.0, pane("a")), (1.0, pane("a"))]),
        )]),
        tabs([
            terminal_tab("one", pane("a")),
            terminal_tab("two", pane("a")),
        ]),
    ] {
        assert_eq!(document.validate(|_| true), twice);
    }
}

#[test]
fn validate_rejects_a_split_with_fewer_than_two_children() {
    for root in [
        beside([]),
        beside([(1.0, pane("a"))]),
        beside([(1.0, pane("a")), (1.0, below([(1.0, pane("b"))]))]),
    ] {
        assert_eq!(
            tabs([terminal_tab("one", root)]).validate(|_| true),
            Err(LayoutViolation::TooFewChildren(tab("one")))
        );
    }
}

#[test]
fn validate_rejects_a_weight_that_is_not_above_zero() {
    for weight in [0.0, -0.0, -1.0] {
        let root = beside([(1.0, pane("a")), (weight, pane("b"))]);
        assert_eq!(
            tabs([terminal_tab("one", root)]).validate(|_| true),
            Err(LayoutViolation::WeightNotPositive(tab("one")))
        );
    }
    assert_eq!(Weight::new(f64::NAN), None);
    assert_eq!(Weight::new(f64::INFINITY), None);
}

#[test]
fn validate_rejects_a_repeated_tab_id() {
    assert_eq!(
        tabs([
            terminal_tab("one", pane("a")),
            terminal_tab("one", pane("b"))
        ])
        .validate(|_| true),
        Err(LayoutViolation::DuplicateTab(tab("one")))
    );
}

#[test]
fn validate_checks_only_the_id_of_an_unknown_tab() {
    let mut asked = Vec::new();
    let document = tabs([browser_tab("web"), terminal_tab("one", pane("a"))]);
    let result = document.validate(|terminal| {
        asked.push(terminal.to_string());
        true
    });
    assert_eq!(result, Ok(()));
    assert_eq!(asked, ["a"]);

    for other in [browser_tab("web"), terminal_tab("web", pane("a"))] {
        assert_eq!(
            tabs([browser_tab("web"), other]).validate(|_| true),
            Err(LayoutViolation::DuplicateTab(tab("web")))
        );
    }
}

/// A document whose only Tab nests `depth` splits, with Pane `p` in the innermost.
fn nested(depth: usize) -> ThreadLayout {
    let root = (0..depth).fold(pane("p"), |inner, level| {
        let direction = if level % 2 == 0 { "beside" } else { "below" };
        split(
            direction,
            [(1.0, pane(&format!("side{level}"))), (1.0, inner)],
        )
    });
    tabs([terminal_tab("one", root)])
}

#[test]
fn the_deepest_layout_still_decodes_inside_a_frame() {
    let deepest = nested(MAX_SPLIT_DEPTH);
    assert_eq!(deepest.validate(|_| true), Ok(()));
    let json = serde_json::to_string(&deepest).unwrap();
    let wrapped = format!("{}{json}{}", "[".repeat(20), "]".repeat(20));
    assert!(serde_json::from_str::<Value>(&wrapped).is_ok());

    assert_eq!(
        nested(MAX_SPLIT_DEPTH + 1).validate(|_| true),
        Err(LayoutViolation::TooDeep(tab("one")))
    );
    for direction in [SplitDirection::Beside, SplitDirection::Below] {
        let op = split_pane("p", direction, "new");
        // The innermost split runs `beside`, so splitting that way adds no level.
        match direction {
            SplitDirection::Beside => {
                assert_eq!(op.apply(&deepest).unwrap().validate(|_| true), Ok(()));
            }
            SplitDirection::Below => refuses(&deepest, op, LayoutRefusal::TooDeep(trm("p"))),
        }
    }
}

// Opening Tabs and splitting Panes

fn open_tab(id: &str, terminal: &str, position: TabPosition) -> LayoutOp {
    LayoutOp::OpenTab {
        tab: tab(id),
        terminal: trm(terminal),
        position,
    }
}

fn split_pane(pane: &str, direction: SplitDirection, terminal: &str) -> LayoutOp {
    LayoutOp::SplitPane {
        pane: trm(pane),
        direction,
        terminal: trm(terminal),
    }
}

#[test]
fn a_tab_opens_after_the_conversation_tab_after_a_tab_or_at_the_end() {
    let [one, two, new] = ["one", "two", "new"].map(|id| terminal_tab(id, pane(id)));
    let before = tabs([one.clone(), two.clone()]);
    for (position, after) in [
        (
            TabPosition::AfterConversation,
            [new.clone(), one.clone(), two.clone()],
        ),
        (
            TabPosition::After(tab("one")),
            [one.clone(), new.clone(), two.clone()],
        ),
        (TabPosition::End, [one, two, new]),
    ] {
        applies(&before, open_tab("new", "new", position), tabs(after));
    }
}

#[test]
fn a_tab_needs_a_new_id_a_new_terminal_and_a_tab_to_go_after() {
    let end = TabPosition::End;
    let cases = [
        (
            open_tab("one", "new", end.clone()),
            LayoutRefusal::TabInUse(tab("one")),
        ),
        (
            open_tab("new", "c", end.clone()),
            LayoutRefusal::TerminalInUse(trm("c")),
        ),
        (
            open_tab("new", "t", end),
            LayoutRefusal::TerminalInUse(trm("t")),
        ),
        (
            open_tab("new", "new", TabPosition::After(tab("gone"))),
            LayoutRefusal::UnknownTab(tab("gone")),
        ),
    ];
    for (op, refusal) in cases {
        refuses(&example(), op, refusal);
    }
}

#[test]
fn splitting_a_pane_puts_a_new_split_in_its_place() {
    let before = tabs([terminal_tab("one", pane("a"))]);
    applies(
        &before,
        split_pane("a", SplitDirection::Below, "new"),
        tabs([terminal_tab(
            "one",
            below([(1.0, pane("a")), (1.0, pane("new"))]),
        )]),
    );
    // Across the split that holds it, and with that split's weight.
    let before = tabs([terminal_tab(
        "one",
        beside([(3.0, pane("a")), (1.0, pane("b"))]),
    )]);
    applies(
        &before,
        split_pane("a", SplitDirection::Below, "new"),
        tabs([terminal_tab(
            "one",
            beside([
                (3.0, below([(1.0, pane("a")), (1.0, pane("new"))])),
                (1.0, pane("b")),
            ]),
        )]),
    );
}

#[test]
fn splitting_along_a_split_adds_a_child_and_halves_only_the_panes_share() {
    let before = tabs([terminal_tab(
        "one",
        beside([(3.0, pane("a")), (1.0, pane("b"))]),
    )]);
    applies(
        &before,
        split_pane("a", SplitDirection::Beside, "new"),
        tabs([terminal_tab(
            "one",
            beside([(1.5, pane("a")), (1.5, pane("new")), (1.0, pane("b"))]),
        )]),
    );
}

#[test]
fn a_share_too_small_to_halve_still_splits() {
    let least = f64::from_bits(1);
    let before = tabs([terminal_tab(
        "one",
        beside([(least, pane("a")), (1.0, pane("b"))]),
    )]);
    applies(
        &before,
        split_pane("a", SplitDirection::Beside, "new"),
        tabs([terminal_tab(
            "one",
            beside([
                (least, beside([(1.0, pane("a")), (1.0, pane("new"))])),
                (1.0, pane("b")),
            ]),
        )]),
    );
}

#[test]
fn the_conversation_pane_never_splits() {
    for (id, terminal, refusal) in [
        ("c", "new", LayoutRefusal::ConversationPaneNeverSplits),
        ("gone", "new", LayoutRefusal::UnknownTerminal(trm("gone"))),
        ("a", "b", LayoutRefusal::TerminalInUse(trm("b"))),
    ] {
        refuses(
            &example(),
            split_pane(id, SplitDirection::Beside, terminal),
            refusal,
        );
    }
}

// Removing Terminals

fn remove(terminal: &str) -> LayoutOp {
    LayoutOp::RemoveTerminal {
        terminal: trm(terminal),
    }
}

#[test]
fn removing_a_terminal_collapses_a_split_left_with_one_child() {
    let conversation = json!({ "terminal": "c", "visible": false });
    let two = terminal_tab("two", pane("t"));
    // The inner split goes, and `d` takes its place.
    applies(
        &example(),
        remove("b"),
        layout(
            conversation.clone(),
            [
                terminal_tab("one", beside([(1.0, pane("a")), (1.0, pane("d"))])),
                two.clone(),
            ],
        ),
    );
    // The root split goes, and the inner split becomes the root.
    applies(
        &example(),
        remove("a"),
        layout(
            conversation,
            [
                terminal_tab("one", below([(2.0, pane("b")), (1.0, pane("d"))])),
                two,
            ],
        ),
    );
}

#[test]
fn a_collapsed_split_keeps_its_own_weight_and_a_larger_split_stays() {
    let before = tabs([terminal_tab(
        "one",
        beside([
            (5.0, below([(2.0, pane("a")), (3.0, pane("b"))])),
            (1.0, pane("d")),
            (4.0, pane("e")),
        ]),
    )]);
    applies(
        &before,
        remove("a"),
        tabs([terminal_tab(
            "one",
            beside([(5.0, pane("b")), (1.0, pane("d")), (4.0, pane("e"))]),
        )]),
    );
    applies(
        &before,
        remove("d"),
        tabs([terminal_tab(
            "one",
            beside([
                (5.0, below([(2.0, pane("a")), (3.0, pane("b"))])),
                (4.0, pane("e")),
            ]),
        )]),
    );
}

#[test]
fn removing_the_last_terminal_of_a_tab_or_pane_removes_that_too() {
    let before = layout(
        json!({ "terminal": "c", "visible": true }),
        [
            terminal_tab("one", pane("a")),
            terminal_tab("two", pane("t")),
        ],
    );
    let after_a = without(&before, "a");
    let after_c = without(&after_a, "c");
    let after_t = without(&after_c, "t");
    assert_eq!(
        after_a,
        layout(
            json!({ "terminal": "c", "visible": true }),
            [terminal_tab("two", pane("t"))]
        )
    );
    assert_eq!(after_c, tabs([terminal_tab("two", pane("t"))]));
    assert_eq!(after_t, tabs([]));
    refuses(
        &after_t,
        remove("a"),
        LayoutRefusal::UnknownTerminal(trm("a")),
    );
}

fn without(before: &ThreadLayout, terminal: &str) -> ThreadLayout {
    remove(terminal).apply(before).unwrap()
}

// Moving Panes and Tabs

fn swap(pane: &str, with: &str) -> LayoutOp {
    LayoutOp::SwapPanes {
        pane: trm(pane),
        with: trm(with),
    }
}

fn to_new_tab(pane: &str, id: &str) -> LayoutOp {
    LayoutOp::MovePaneToNewTab {
        pane: trm(pane),
        tab: tab(id),
    }
}

#[test]
fn swapping_panes_leaves_splits_and_weights_alone() {
    let before = tabs([
        terminal_tab(
            "one",
            beside([
                (3.0, json!({ "pane": "a", "name": "api" })),
                (1.0, below([(2.0, pane("b")), (1.0, pane("d"))])),
            ]),
        ),
        terminal_tab("two", pane("e")),
    ]);
    applies(
        &before,
        swap("a", "d"),
        tabs([
            terminal_tab(
                "one",
                beside([
                    (3.0, pane("d")),
                    (
                        1.0,
                        below([
                            (2.0, pane("b")),
                            (1.0, json!({ "pane": "a", "name": "api" })),
                        ]),
                    ),
                ]),
            ),
            terminal_tab("two", pane("e")),
        ]),
    );
    let across = swap("e", "b").apply(&before).unwrap();
    assert_eq!(
        across.tabs[1],
        tabs([terminal_tab("two", pane("b"))]).tabs[0]
    );
    applies(&before, swap("a", "a"), before.clone());
}

#[test]
fn swapping_with_the_conversation_pane_exchanges_the_terminals() {
    let before = layout(
        json!({ "terminal": "c", "visible": false, "side": "right" }),
        [terminal_tab("one", json!({ "pane": "a", "name": "api" }))],
    );
    let after = layout(
        json!({ "terminal": "a", "visible": false, "side": "right" }),
        [terminal_tab("one", json!({ "pane": "c", "name": "api" }))],
    );
    applies(&before, swap("a", "c"), after.clone());
    applies(&before, swap("c", "a"), after);
}

#[test]
fn a_pane_that_is_not_there_never_swaps_or_moves() {
    let gone = LayoutRefusal::UnknownTerminal(trm("gone"));
    refuses(&example(), swap("a", "gone"), gone.clone());
    refuses(&example(), to_new_tab("gone", "new"), gone);
}

#[test]
fn a_pane_moves_to_a_new_tab_after_its_own() {
    let before = tabs([
        terminal_tab(
            "one",
            beside([
                (1.0, json!({ "pane": "a", "name": "api" })),
                (1.0, pane("b")),
            ]),
        ),
        terminal_tab("two", pane("d")),
    ]);
    applies(
        &before,
        to_new_tab("a", "new"),
        tabs([
            terminal_tab("one", pane("b")),
            terminal_tab("new", json!({ "pane": "a", "name": "api" })),
            terminal_tab("two", pane("d")),
        ]),
    );
    refuses(
        &before,
        to_new_tab("a", "two"),
        LayoutRefusal::TabInUse(tab("two")),
    );
    refuses(
        &before,
        to_new_tab("d", "new"),
        LayoutRefusal::OnlyPane(trm("d")),
    );
}

#[test]
fn the_conversation_pane_moves_to_the_first_tab_and_leaves_none_behind() {
    let before = layout(
        json!({ "terminal": "c", "visible": true }),
        [terminal_tab("one", pane("a"))],
    );
    applies(
        &before,
        to_new_tab("c", "new"),
        tabs([
            terminal_tab("new", pane("c")),
            terminal_tab("one", pane("a")),
        ]),
    );
}

fn move_tab(id: &str, direction: MoveDirection) -> LayoutOp {
    LayoutOp::MoveTab {
        tab: tab(id),
        direction,
    }
}

#[test]
fn a_tab_moves_one_place_and_stops_at_the_edges() {
    let (left, right) = (MoveDirection::Left, MoveDirection::Right);
    let one = terminal_tab("one", pane("a"));
    let two = terminal_tab("two", pane("t"));
    let three = terminal_tab("three", pane("b"));
    let before = tabs([one.clone(), two.clone(), three.clone()]);
    applies(
        &before,
        move_tab("two", left),
        tabs([two.clone(), one.clone(), three.clone()]),
    );
    applies(&before, move_tab("two", right), tabs([one, three, two]));
    for (id, direction, refusal) in [
        ("one", left, LayoutRefusal::AtEdge(tab("one"))),
        ("three", right, LayoutRefusal::AtEdge(tab("three"))),
        ("gone", left, LayoutRefusal::UnknownTab(tab("gone"))),
    ] {
        refuses(&before, move_tab(id, direction), refusal);
    }
}

// Weights and names

fn set_weights<const N: usize>(split: SplitDirection, weights: [(&str, f64); N]) -> LayoutOp {
    LayoutOp::SetWeights {
        split,
        weights: weights
            .into_iter()
            .map(|(pane, value)| (trm(pane), weight(value)))
            .collect(),
    }
}

#[test]
fn weights_go_to_the_split_that_holds_the_panes_in_different_children() {
    let document = |a, inner, b, d, e| {
        tabs([terminal_tab(
            "one",
            beside([
                (a, pane("a")),
                (inner, below([(b, pane("b")), (d, pane("d"))])),
                (e, pane("e")),
            ]),
        )])
    };
    let before = document(1.0, 1.0, 2.0, 1.0, 1.0);
    // `d` stands for the child it is in, and `e` keeps its weight.
    applies(
        &before,
        set_weights(SplitDirection::Beside, [("a", 1.25), ("d", 0.75)]),
        document(1.25, 0.75, 2.0, 1.0, 1.0),
    );
    applies(
        &before,
        set_weights(SplitDirection::Below, [("d", 4.0), ("b", 3.0)]),
        document(1.0, 1.0, 3.0, 4.0, 1.0),
    );
}

#[test]
fn weights_need_panes_in_different_children_of_one_split_and_must_be_above_zero() {
    let mut before = example();
    before
        .tabs
        .extend(tabs([terminal_tab("three", pane("e"))]).tabs);
    let not_one_split = LayoutRefusal::NotOneSplit;
    for (op, refusal) in [
        (
            set_weights(SplitDirection::Beside, []),
            not_one_split.clone(),
        ),
        (
            set_weights(SplitDirection::Beside, [("a", 1.0)]),
            not_one_split.clone(),
        ),
        (
            set_weights(SplitDirection::Beside, [("a", 1.0), ("a", 2.0)]),
            not_one_split.clone(),
        ),
        // `b` and `d` share a split, but it runs `below`.
        (
            set_weights(SplitDirection::Beside, [("b", 1.0), ("d", 2.0)]),
            not_one_split.clone(),
        ),
        // `b` and `d` are in the same child of the split that also holds `a`.
        (
            set_weights(SplitDirection::Beside, [("a", 1.0), ("b", 2.0), ("d", 2.0)]),
            not_one_split.clone(),
        ),
        (
            set_weights(SplitDirection::Beside, [("a", 1.0), ("e", 2.0)]),
            not_one_split.clone(),
        ),
        (
            set_weights(SplitDirection::Beside, [("c", 1.0), ("a", 2.0)]),
            not_one_split,
        ),
        (
            set_weights(SplitDirection::Beside, [("a", 1.0), ("gone", 2.0)]),
            LayoutRefusal::UnknownTerminal(trm("gone")),
        ),
        (
            set_weights(SplitDirection::Beside, [("a", 1.0), ("b", 0.0)]),
            LayoutRefusal::WeightNotPositive,
        ),
    ] {
        refuses(&before, op, refusal);
    }
}

fn rename(id: &str, name: Option<&str>) -> LayoutOp {
    LayoutOp::RenameTab {
        tab: tab(id),
        name: name.map(str::to_owned),
    }
}

#[test]
fn a_terminal_tab_takes_a_name_and_loses_it() {
    let plain = tabs([terminal_tab("one", pane("a"))]);
    let named = tabs([
        json!({ "id": "one", "kind": "terminal", "name": "servers", "root": { "pane": "a" } }),
    ]);
    applies(&plain, rename("one", Some("servers")), named.clone());
    applies(&named, rename("one", None), plain);
    refuses(
        &example(),
        rename("gone", None),
        LayoutRefusal::UnknownTab(tab("gone")),
    );
}

// The conversation Pane

#[test]
fn the_conversation_pane_opens_visible_then_hides_and_shows() {
    let set = |terminal: &str| LayoutOp::SetConversationPane {
        terminal: trm(terminal),
    };
    let show = |visible| LayoutOp::ShowConversationPane { visible };
    let with = |visible: bool| {
        layout(
            json!({ "terminal": "c", "visible": visible }),
            [terminal_tab("one", pane("a"))],
        )
    };
    let without = tabs([terminal_tab("one", pane("a"))]);
    applies(&without, set("c"), with(true));
    applies(&with(true), show(false), with(false));
    applies(&with(false), show(true), with(true));
    refuses(&without, show(true), LayoutRefusal::NoConversationPane);
    refuses(&without, set("a"), LayoutRefusal::TerminalInUse(trm("a")));
    refuses(
        &with(true),
        set("new"),
        LayoutRefusal::ConversationPaneInUse,
    );
}

// Unknown Tabs

/// The conversation Pane holds `c`, and unknown Tabs `web` and `sim` are on either side of Tab
/// `one`, which holds `a` beside `b`.
fn with_unknown_tabs() -> ThreadLayout {
    around_unknown_tabs(beside([(1.0, pane("a")), (1.0, pane("b"))]))
}

/// The same document, with `root` in Tab `one`.
fn around_unknown_tabs(root: Value) -> ThreadLayout {
    layout(
        json!({ "terminal": "c", "visible": true }),
        [
            browser_tab("web"),
            terminal_tab("one", root),
            browser_tab("sim"),
        ],
    )
}

#[test]
fn an_unknown_tab_moves_and_a_tab_moves_past_it() {
    let before = with_unknown_tabs();
    let [web, one, sim] = [0, 1, 2].map(|at| before.tabs[at].clone());
    let ordered = |tabs: [&Tab; 3]| ThreadLayout {
        tabs: tabs.map(Tab::clone).to_vec(),
        ..before.clone()
    };
    let (left, right) = (MoveDirection::Left, MoveDirection::Right);
    applies(&before, move_tab("web", right), ordered([&one, &web, &sim]));
    applies(&before, move_tab("sim", left), ordered([&web, &sim, &one]));
    applies(&before, move_tab("one", right), ordered([&web, &sim, &one]));
    refuses(
        &before,
        move_tab("web", left),
        LayoutRefusal::AtEdge(tab("web")),
    );
}

#[test]
fn a_tab_opens_after_an_unknown_tab_but_not_with_its_id() {
    let before = tabs([browser_tab("web"), terminal_tab("one", pane("b"))]);
    // The unknown Tab's JSON says `a`, but it doesn't show that Terminal.
    applies(
        &before,
        open_tab("new", "a", TabPosition::After(tab("web"))),
        tabs([
            browser_tab("web"),
            terminal_tab("new", pane("a")),
            terminal_tab("one", pane("b")),
        ]),
    );
    let in_use = LayoutRefusal::TabInUse(tab("web"));
    refuses(
        &before,
        open_tab("web", "new", TabPosition::End),
        in_use.clone(),
    );
    refuses(&before, to_new_tab("b", "web"), in_use);
}

#[test]
fn an_unknown_tab_cannot_be_renamed_and_its_json_names_no_pane() {
    refuses(
        &with_unknown_tabs(),
        rename("web", Some("docs")),
        LayoutRefusal::NotTerminalTab(tab("web")),
    );
    let only_unknown = tabs([browser_tab("web")]);
    let no_pane = LayoutRefusal::UnknownTerminal(trm("a"));
    refuses(&only_unknown, remove("a"), no_pane.clone());
    refuses(
        &only_unknown,
        split_pane("a", SplitDirection::Beside, "new"),
        no_pane,
    );
}

#[test]
fn every_other_operation_leaves_unknown_tabs_as_and_where_they_are() {
    let before = with_unknown_tabs();
    applies(
        &before,
        split_pane("b", SplitDirection::Below, "new"),
        around_unknown_tabs(beside([
            (1.0, pane("a")),
            (1.0, below([(1.0, pane("b")), (1.0, pane("new"))])),
        ])),
    );
    applies(&before, remove("a"), around_unknown_tabs(pane("b")));
    applies(
        &before,
        swap("a", "b"),
        around_unknown_tabs(beside([(1.0, pane("b")), (1.0, pane("a"))])),
    );
    applies(
        &before,
        set_weights(SplitDirection::Beside, [("a", 3.0), ("b", 2.0)]),
        around_unknown_tabs(beside([(3.0, pane("a")), (2.0, pane("b"))])),
    );

    let [web, one, sim] = [0, 1, 2].map(|at| before.tabs[at].clone());
    let mut moved = around_unknown_tabs(pane("b"));
    moved
        .tabs
        .insert(2, tabs([terminal_tab("new", pane("a"))]).tabs.remove(0));
    applies(&before, to_new_tab("a", "new"), moved);

    let mut swapped = around_unknown_tabs(beside([(1.0, pane("c")), (1.0, pane("b"))]));
    swapped.conversation_pane.as_mut().unwrap().terminal = trm("a");
    applies(&before, swap("a", "c"), swapped);

    let mut renamed = before.clone();
    let TabKind::Terminal { name, .. } = &mut renamed.tabs[1].kind else {
        panic!("{one:?}");
    };
    *name = Some("servers".to_owned());
    applies(&before, rename("one", Some("servers")), renamed);

    let mut hidden = before.clone();
    hidden.conversation_pane.as_mut().unwrap().visible = false;
    let show = LayoutOp::ShowConversationPane { visible: false };
    applies(&before, show, hidden);

    let mut no_conversation_pane = before.clone();
    no_conversation_pane.conversation_pane = None;
    applies(&before, remove("c"), no_conversation_pane.clone());
    let set = LayoutOp::SetConversationPane { terminal: trm("c") };
    applies(&no_conversation_pane, set, before.clone());

    // Tab `one` closes with its last Pane.
    let only_unknown = ThreadLayout {
        tabs: vec![web, sim],
        ..before.clone()
    };
    applies(&around_unknown_tabs(pane("a")), remove("a"), only_unknown);
}

// Re-applying after a conflict

#[test]
fn an_operation_re_applies_next_to_an_unknown_tab_that_got_there_first() {
    let two = || terminal_tab("two", pane("t"));
    let one = || terminal_tab("one", pane("a"));
    // The operation was first applied to a document with only `one` and `two`. Meanwhile
    // Steady put an unknown Tab between them.
    let latest = tabs([one(), browser_tab("web"), two()]);
    assert_eq!(
        open_tab("new", "new", TabPosition::After(tab("one"))).reapply(&latest),
        Reapplied::Changed(tabs([
            one(),
            terminal_tab("new", pane("new")),
            browser_tab("web"),
            two(),
        ]))
    );
    assert_eq!(
        move_tab("two", MoveDirection::Left).reapply(&latest),
        Reapplied::Changed(tabs([one(), two(), browser_tab("web")]))
    );
    assert_eq!(
        remove("a").reapply(&latest),
        Reapplied::Changed(tabs([browser_tab("web"), two()]))
    );
    assert_eq!(rename("one", None).reapply(&latest), Reapplied::Unchanged);
}

#[test]
fn an_operation_is_dropped_when_its_tab_is_unknown_or_an_unknown_tab_is_gone() {
    assert_eq!(
        rename("web", None).reapply(&with_unknown_tabs()),
        Reapplied::Dropped(LayoutRefusal::NotTerminalTab(tab("web")))
    );
    assert_eq!(
        move_tab("web", MoveDirection::Right).reapply(&example()),
        Reapplied::Dropped(LayoutRefusal::UnknownTab(tab("web")))
    );
    assert_eq!(
        open_tab("new", "new", TabPosition::After(tab("web"))).reapply(&example()),
        Reapplied::Dropped(LayoutRefusal::UnknownTab(tab("web")))
    );
}

#[test]
fn an_operation_re_applies_on_top_of_the_edit_that_got_there_first() {
    let op = set_weights(SplitDirection::Beside, [("a", 3.0), ("b", 1.0)]);
    // Meanwhile another Device split `a`, and Steady stored that as revision 13.
    let mut latest = split_pane("a", SplitDirection::Below, "new")
        .apply(&example())
        .unwrap();
    latest.revision = 13;
    let mut expected = layout(
        json!({ "terminal": "c", "visible": false }),
        [
            terminal_tab(
                "one",
                beside([
                    (3.0, below([(1.0, pane("a")), (1.0, pane("new"))])),
                    (1.0, below([(2.0, pane("b")), (1.0, pane("d"))])),
                ]),
            ),
            terminal_tab("two", pane("t")),
        ],
    );
    expected.revision = 13;
    assert_eq!(op.reapply(&latest), Reapplied::Changed(expected));
}

#[test]
fn an_operation_is_dropped_when_its_pane_or_tab_is_gone() {
    let without_b = remove("b").apply(&example()).unwrap();
    let gone = || Reapplied::Dropped(LayoutRefusal::UnknownTerminal(trm("b")));
    for op in [
        split_pane("b", SplitDirection::Beside, "new"),
        remove("b"),
        swap("a", "b"),
        to_new_tab("b", "new"),
        set_weights(SplitDirection::Below, [("b", 1.0), ("d", 2.0)]),
    ] {
        assert_eq!(op.reapply(&without_b), gone(), "{op:?}");
    }

    let no_tabs = ThreadLayout::new();
    let tab_gone = |id| Reapplied::Dropped(LayoutRefusal::UnknownTab(tab(id)));
    for (op, dropped) in [
        (
            LayoutOp::MoveTab {
                tab: tab("one"),
                direction: MoveDirection::Right,
            },
            tab_gone("one"),
        ),
        (
            LayoutOp::RenameTab {
                tab: tab("one"),
                name: None,
            },
            tab_gone("one"),
        ),
        (
            LayoutOp::ShowConversationPane { visible: false },
            Reapplied::Dropped(LayoutRefusal::NoConversationPane),
        ),
    ] {
        assert_eq!(op.reapply(&no_tabs), dropped, "{op:?}");
    }
}

#[test]
fn weights_are_dropped_when_a_swap_leaves_the_panes_in_a_split_that_runs_the_other_way() {
    let op = set_weights(SplitDirection::Beside, [("a", 3.0), ("b", 1.0)]);
    let latest = swap("a", "d").apply(&example()).unwrap();
    assert_eq!(
        op.reapply(&latest),
        Reapplied::Dropped(LayoutRefusal::NotOneSplit)
    );
}

#[test]
fn an_operation_that_is_already_in_effect_changes_nothing() {
    let hide = LayoutOp::ShowConversationPane { visible: false };
    assert_eq!(hide.reapply(&example()), Reapplied::Unchanged);
}

// Checking a client's edit

/// The browser Tab `web`, with the field at `pointer` replaced.
fn browser_tab_with(pointer: &str, value: Value) -> Value {
    let mut tab = browser_tab("web");
    *tab.pointer_mut(pointer).unwrap() = value;
    tab
}

#[test]
fn a_client_may_move_unknown_tabs_and_edit_everything_else() {
    let stored = with_unknown_tabs();
    assert_eq!(stored.check_client_edit(&stored), Ok(()));
    let edited = layout(
        Value::Null,
        [
            browser_tab("sim"),
            terminal_tab("new", pane("a")),
            browser_tab("web"),
            terminal_tab("other", pane("b")),
        ],
    );
    assert_eq!(stored.check_client_edit(&edited), Ok(()));
    let edited = tabs([browser_tab("web"), browser_tab("sim")]);
    assert_eq!(stored.check_client_edit(&edited), Ok(()));
}

#[test]
fn a_client_cannot_add_or_remove_an_unknown_tab() {
    let without = tabs([terminal_tab("one", pane("a"))]);
    let with = tabs([terminal_tab("one", pane("a")), browser_tab("web")]);
    assert_eq!(
        without.check_client_edit(&with),
        Err(ClientEditRefusal::TabAdded(tab("web")))
    );
    assert_eq!(
        with.check_client_edit(&without),
        Err(ClientEditRefusal::TabRemoved(tab("web")))
    );
    // A new id makes it another Tab.
    let refusal = tabs([browser_tab("web")]).check_client_edit(&tabs([browser_tab("new")]));
    assert_eq!(refusal, Err(ClientEditRefusal::TabAdded(tab("new"))));
}

#[test]
fn a_client_cannot_change_an_unknown_tab() {
    let stored = tabs([browser_tab("web")]);
    let mut more = browser_tab("web");
    more["pinned"] = Value::Null;
    let mut fewer = browser_tab("web");
    fewer.as_object_mut().unwrap().remove("url");
    for edited in [
        more,
        fewer,
        browser_tab_with("/kind", json!("device")),
        browser_tab_with("/url", json!("http://localhost:4000/")),
        browser_tab_with("/name", json!([])),
        browser_tab_with("/name", json!(["docs", "docs"])),
        browser_tab_with("/name/0", json!("api")),
        browser_tab_with("/root/zoom", json!(1.5)),
        browser_tab_with("/root", json!({ "pane": "a" })),
    ] {
        assert_eq!(
            stored.check_client_edit(&tabs([edited.clone()])),
            Err(ClientEditRefusal::TabChanged(tab("web"))),
            "{edited}"
        );
    }
}

#[test]
fn a_client_cannot_turn_an_unknown_tab_into_a_terminal_tab_or_back() {
    let unknown = tabs([browser_tab("web")]);
    let terminal = tabs([terminal_tab("web", pane("a"))]);
    let changed = Err(ClientEditRefusal::TabChanged(tab("web")));
    assert_eq!(unknown.check_client_edit(&terminal), changed);
    assert_eq!(terminal.check_client_edit(&unknown), changed);
}

/// JavaScript has one number type, so its `JSON.stringify` writes `1.0` as `1`.
#[test]
fn a_whole_number_that_lost_its_decimal_point_is_no_change() {
    let float = tabs([browser_tab_with("/root/zoom", json!(1.0))]);
    let integer = tabs([browser_tab_with("/root/zoom", json!(1))]);
    assert_eq!(float.check_client_edit(&integer), Ok(()));
    // `JSON.stringify` rounds the digits of a large float, but they read as the same float.
    let large = tabs([browser_tab_with("/root/zoom", json!(9223372036854775808.0))]);
    let rounded = tabs([browser_tab_with(
        "/root/zoom",
        json!(9223372036854776000_u64),
    )]);
    assert_eq!(large.check_client_edit(&rounded), Ok(()));
    // The other way isn't harmless: a build that knows the kind may only take an integer there.
    assert_eq!(
        integer.check_client_edit(&float),
        Err(ClientEditRefusal::TabChanged(tab("web")))
    );
}

// Properties

fn any_terminal() -> impl Strategy<Value = TerminalId> {
    (0..8).prop_map(|n| trm(&format!("trm{n}")))
}

fn any_tab() -> impl Strategy<Value = TabId> {
    (0..5).prop_map(|n| tab(&format!("tab{n}")))
}

fn split_direction() -> impl Strategy<Value = SplitDirection> {
    prop_oneof![Just(SplitDirection::Beside), Just(SplitDirection::Below)]
}

fn any_op() -> impl Strategy<Value = LayoutOp> {
    let position = prop_oneof![
        Just(TabPosition::AfterConversation),
        any_tab().prop_map(TabPosition::After),
        Just(TabPosition::End),
    ];
    let weights = prop::collection::vec((any_terminal(), 0.001..1000.0_f64), 2..4);
    prop_oneof![
        3 => (any_tab(), any_terminal(), position)
            .prop_map(|(tab, terminal, position)| LayoutOp::OpenTab { tab, terminal, position }),
        6 => (any_terminal(), split_direction(), any_terminal())
            .prop_map(|(pane, direction, terminal)| LayoutOp::SplitPane {
                pane,
                direction,
                terminal,
            }),
        2 => any_terminal().prop_map(|terminal| LayoutOp::RemoveTerminal { terminal }),
        1 => (any_terminal(), any_terminal())
            .prop_map(|(pane, with)| LayoutOp::SwapPanes { pane, with }),
        1 => (any_terminal(), any_tab())
            .prop_map(|(pane, tab)| LayoutOp::MovePaneToNewTab { pane, tab }),
        1 => (any_tab(), prop_oneof![Just(MoveDirection::Left), Just(MoveDirection::Right)])
            .prop_map(|(tab, direction)| LayoutOp::MoveTab { tab, direction }),
        8 => (split_direction(), weights).prop_map(|(split, weights)| LayoutOp::SetWeights {
            split,
            weights: weights.into_iter().map(|(pane, value)| (pane, weight(value))).collect(),
        }),
        1 => (any_tab(), prop::option::of("[a-z]{0,3}"))
            .prop_map(|(tab, name)| LayoutOp::RenameTab { tab, name }),
        1 => any_terminal().prop_map(|terminal| LayoutOp::SetConversationPane { terminal }),
        1 => any::<bool>().prop_map(|visible| LayoutOp::ShowConversationPane { visible }),
    ]
}

/// The Terminals that a successful `op` adds to and removes from `before`.
fn expected_terminals(before: &ThreadLayout, op: &LayoutOp) -> BTreeSet<TerminalId> {
    let mut terminals: BTreeSet<_> = before.terminals().into_iter().cloned().collect();
    match op {
        LayoutOp::OpenTab { terminal, .. }
        | LayoutOp::SplitPane { terminal, .. }
        | LayoutOp::SetConversationPane { terminal } => {
            terminals.insert(terminal.clone());
        }
        LayoutOp::RemoveTerminal { terminal } => {
            terminals.remove(terminal);
        }
        _ => {}
    }
    terminals
}

proptest! {
    #[test]
    fn every_edit_of_a_valid_layout_is_valid_and_keeps_every_other_terminal(
        ops in prop::collection::vec(any_op(), 1..60),
    ) {
        let mut current = ThreadLayout::new();
        current.revision = 7;
        current.extra.insert("later".to_owned(), json!([1, 2]));
        current.tabs = tabs([browser_tab("tab0"), browser_tab("web")]).tabs;
        for op in ops {
            let Ok(next) = op.apply(&current) else { continue };
            prop_assert_eq!(current.check_client_edit(&next), Ok(()), "{:?}", op);
            prop_assert_eq!(next.validate(|_| true), Ok(()), "{:?} on {:?}", op, current);
            let terminals: BTreeSet<_> = next.terminals().into_iter().cloned().collect();
            prop_assert_eq!(terminals, expected_terminals(&current, &op));
            prop_assert_eq!(next.revision, 7);
            prop_assert_eq!(&next.extra, &current.extra);
            let json = serde_json::to_string(&next).unwrap();
            prop_assert_eq!(&serde_json::from_str::<ThreadLayout>(&json).unwrap(), &next);
            current = next;
        }
    }

    #[test]
    fn swapping_twice_changes_nothing(
        ops in prop::collection::vec(any_op(), 1..30),
        pane in any_terminal(),
        with in any_terminal(),
    ) {
        let layout = ops.iter().fold(ThreadLayout::new(), |layout, op| {
            op.apply(&layout).unwrap_or(layout)
        });
        let swap = LayoutOp::SwapPanes { pane, with };
        if let Ok(swapped) = swap.apply(&layout) {
            prop_assert_eq!(swap.apply(&swapped), Ok(layout));
        }
    }
}
