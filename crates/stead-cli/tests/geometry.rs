//! Seam 3 of a Tab's geometry: a layout document and an area in, the places of its Panes and their
//! neighbours out.

use ratatui::layout::Rect;
use serde_json::{Value, json};
use stead_cli::config::TerminalEdge;
use stead_cli::geometry::{Direction, Geometry, Neighbour, Pane};
use stead_protocol::layout::{SplitDirection, TabId, ThreadLayout};
use stead_protocol::terminal::TerminalId;

use Direction::{Down, Left, Right, Up};

fn layout(conversation_pane: Value, tabs: &[(&str, Value)]) -> ThreadLayout {
    let tabs: Vec<Value> = tabs
        .iter()
        .map(|(id, root)| json!({ "id": id, "kind": "terminal", "name": null, "root": root }))
        .collect();
    let layout = json!({
        "version": 1,
        "revision": 1,
        "conversation_pane": conversation_pane,
        "tabs": tabs,
    });
    serde_json::from_value(layout).unwrap()
}

fn pane(id: &str) -> Value {
    json!({ "pane": id })
}

fn split(direction: &str, children: &[(f64, Value)]) -> Value {
    let children: Vec<Value> = children
        .iter()
        .map(|(weight, node)| json!({ "weight": weight, "node": node }))
        .collect();
    json!({ "split": direction, "children": children })
}

fn terminal(id: &str) -> Pane {
    Pane::Terminal(TerminalId::new(id))
}

fn geometry(layout: &ThreadLayout, width: u16, height: u16) -> Geometry<'_> {
    Geometry {
        layout,
        // Not at the origin, so that nothing takes the area for the whole screen.
        area: Rect::new(3, 2, width, height),
        side: SplitDirection::Below,
        zoomed: None,
        edge: TerminalEdge::Tab,
    }
}

/// The Tab as text: each Pane filled with the last letter of its Terminal's id, or `.` for the
/// conversation, and with its borders. What no Pane covers stays blank.
#[track_caller]
fn drawn(geometry: &Geometry<'_>, tab: Option<&str>) -> String {
    let area = geometry.area;
    let mut rows = vec![vec![' '; area.width.into()]; area.height.into()];
    let mut fill = |part: Rect, mark: char| {
        for at in part.positions() {
            let cell = &mut rows[usize::from(at.y - area.y)][usize::from(at.x - area.x)];
            assert_eq!(*cell, ' ', "two Panes cover {at}");
            *cell = mark;
        }
    };
    for placed in geometry.panes(tab.map(TabId::new).as_ref()) {
        let mark = match &placed.pane {
            Pane::Conversation => '.',
            Pane::Terminal(id) => id.as_str().chars().last().unwrap(),
            Pane::Placeholder => '?',
        };
        fill(placed.inner, mark);
        fill(placed.top, '─');
        fill(placed.left, '│');
        let parts = [placed.inner, placed.top, placed.left].map(Rect::area);
        assert_eq!(parts.iter().sum::<u32>(), placed.area.area());
    }
    let rows: Vec<String> = rows.into_iter().map(String::from_iter).collect();
    rows.join("\n")
}

fn with_pane() -> ThreadLayout {
    layout(json!({ "terminal": "t", "visible": true }), &[])
}

#[test]
fn the_conversation_keeps_sixty_percent_of_the_height_over_its_pane() {
    let layout = with_pane();
    assert_eq!(
        drawn(&geometry(&layout, 12, 10), None),
        "\
............
............
............
............
............
............
────────────
tttttttttttt
tttttttttttt
tttttttttttt"
    );
}

#[test]
fn the_conversation_keeps_fifty_five_percent_of_the_width_beside_its_pane() {
    let layout = with_pane();
    let geometry = Geometry {
        side: SplitDirection::Beside,
        ..geometry(&layout, 20, 4)
    };
    assert_eq!(
        drawn(&geometry, None),
        "\
...........│────────
...........│tttttttt
...........│tttttttt
...........│tttttttt"
    );
}

#[test]
fn without_a_pane_that_shows_the_conversation_has_its_tab() {
    let hidden = json!({ "terminal": "t", "visible": false });
    for pane in [Value::Null, hidden] {
        let layout = layout(pane, &[]);
        assert_eq!(drawn(&geometry(&layout, 4, 2), None), "....\n....");
    }
}

/// A Pane beside two others, of which the lower is split again the same way as the Tab.
fn nested() -> ThreadLayout {
    let lower = split("beside", &[(1.0, pane("c")), (1.0, pane("d"))]);
    let right = split("below", &[(2.0, pane("b")), (1.0, lower)]);
    let root = split("beside", &[(1.0, pane("a")), (2.0, right)]);
    layout(
        json!({ "terminal": "t", "visible": true }),
        &[("nested", root), ("one", pane("e"))],
    )
}

#[test]
fn nested_splits_divide_their_own_area_by_weight() {
    let layout = nested();
    assert_eq!(
        drawn(&geometry(&layout, 24, 9), Some("nested")),
        "\
────────│───────────────
aaaaaaaa│bbbbbbbbbbbbbbb
aaaaaaaa│bbbbbbbbbbbbbbb
aaaaaaaa│bbbbbbbbbbbbbbb
aaaaaaaa│bbbbbbbbbbbbbbb
aaaaaaaa│bbbbbbbbbbbbbbb
aaaaaaaa│───────│───────
aaaaaaaa│ccccccc│ddddddd
aaaaaaaa│ccccccc│ddddddd"
    );
}

#[test]
fn weights_are_relative_and_a_split_may_hold_one_that_runs_the_same_way() {
    let inner = split("beside", &[(1.0, pane("b")), (1.0, pane("c"))]);
    let root = split(
        "beside",
        &[(0.5, pane("a")), (1.0, inner), (0.5, pane("d"))],
    );
    let layout = layout(Value::Null, &[("tab", root)]);
    assert_eq!(
        drawn(&geometry(&layout, 16, 2), Some("tab")),
        "\
────│───│───│───
aaaa│bbb│ccc│ddd"
    );
    // Together they are more than a number can be.
    let root = split("beside", &[(f64::MAX, pane("a")), (f64::MAX, pane("b"))]);
    let layout = self::layout(Value::Null, &[("tab", root)]);
    assert_eq!(
        drawn(&geometry(&layout, 8, 2), Some("tab")),
        "────│───\naaaa│bbb"
    );
}

#[test]
fn what_does_not_divide_evenly_leaves_no_gap() {
    let root = split(
        "below",
        &[(1.0, pane("a")), (1.0, pane("b")), (1.0, pane("c"))],
    );
    let layout = layout(Value::Null, &[("tab", root)]);
    assert_eq!(
        drawn(&geometry(&layout, 2, 8), Some("tab")),
        "──\naa\naa\n──\nbb\n──\ncc\ncc"
    );
}

#[test]
fn a_light_pane_keeps_room_for_its_border_and_a_row() {
    let root = split(
        "below",
        &[(1.0, pane("a")), (0.001, pane("b")), (1.0, pane("c"))],
    );
    let layout = layout(Value::Null, &[("tab", root)]);
    let geometry = |height| geometry(&layout, 2, height);
    assert_eq!(
        drawn(&geometry(8), Some("tab")),
        "──\naa\naa\n──\nbb\n──\ncc\ncc"
    );
    // Without that much room for each there is nothing to do, but nothing breaks.
    for height in 0..6 {
        assert_eq!(
            geometry(height)
                .panes(Some(&TabId::new("tab")))
                .iter()
                .map(|placed| placed.area.height)
                .sum::<u16>(),
            height
        );
    }
}

#[test]
fn a_zoomed_pane_covers_its_tab() {
    let layout = nested();
    let zoomed = terminal("c");
    let zoom = Geometry {
        zoomed: Some(&zoomed),
        ..geometry(&layout, 6, 3)
    };
    assert_eq!(drawn(&zoom, Some("nested")), "──────\ncccccc\ncccccc");
    // The other Tabs don't have it.
    assert_eq!(drawn(&zoom, Some("one")), "──────\neeeeee\neeeeee");

    for (zoomed, expected) in [
        (Pane::Conversation, "......\n......\n......"),
        (terminal("t"), "──────\ntttttt\ntttttt"),
    ] {
        let zoom = Geometry {
            zoomed: Some(&zoomed),
            side: SplitDirection::Beside,
            ..geometry(&layout, 6, 3)
        };
        assert_eq!(drawn(&zoom, None), expected);
    }
}

#[test]
fn a_tab_that_is_unknown_or_gone_has_no_terminals() {
    let layout: ThreadLayout = serde_json::from_value(json!({
        "version": 1,
        "revision": 1,
        "conversation_pane": null,
        "tabs": [{ "id": "new", "kind": "notes", "text": "of a newer stead" }],
    }))
    .unwrap();
    assert_eq!(drawn(&geometry(&layout, 3, 1), Some("new")), "???");
    assert_eq!(drawn(&geometry(&layout, 3, 1), Some("gone")), "   ");
}

/// Where each of these moves leads, as `Tab:Pane`.
#[track_caller]
fn assert_moves(geometry: &Geometry<'_>, moves: &[(Option<&str>, Pane, Direction, &str)]) {
    for (tab, from, towards, expected) in moves {
        let tab = tab.map(TabId::new);
        let to = geometry.neighbour(tab.as_ref(), from, *towards);
        let to = to.map_or_else(
            || "nowhere".to_owned(),
            |Neighbour { tab, pane }| {
                let tab = tab.map_or("conversation".to_owned(), |tab| tab.to_string());
                let pane = match pane {
                    Pane::Conversation => "conversation".to_owned(),
                    Pane::Terminal(id) => id.to_string(),
                    Pane::Placeholder => "?".to_owned(),
                };
                format!("{tab}:{pane}")
            },
        );
        assert_eq!(to, *expected, "{towards:?} from {from:?} in {tab:?}");
    }
}

#[test]
fn a_neighbour_is_the_nearest_pane_in_that_direction() {
    let layout = nested();
    let zoomed = terminal("a");
    let unzoomed = geometry(&layout, 24, 9);
    // Zoomed, they are where they would be without the zoom.
    let zoomed = Geometry {
        zoomed: Some(&zoomed),
        ..unzoomed
    };
    for geometry in [unzoomed, zoomed] {
        let tab = Some("nested");
        assert_moves(
            &geometry,
            &[
                // `b` is beside more of it than `c`.
                (tab, terminal("a"), Right, "nested:b"),
                (tab, terminal("b"), Left, "nested:a"),
                // Both are as wide, so it is the first.
                (tab, terminal("b"), Down, "nested:c"),
                (tab, terminal("c"), Right, "nested:d"),
                (tab, terminal("c"), Left, "nested:a"),
                (tab, terminal("d"), Left, "nested:c"),
                (tab, terminal("d"), Up, "nested:b"),
                (None, Pane::Conversation, Down, "conversation:t"),
                (None, terminal("t"), Up, "conversation:conversation"),
                (tab, terminal("e"), Left, "nowhere"),
            ],
        );
    }
    let beside = Geometry {
        side: SplitDirection::Beside,
        ..unzoomed
    };
    assert_moves(
        &beside,
        &[
            (None, Pane::Conversation, Right, "conversation:t"),
            (None, terminal("t"), Left, "conversation:conversation"),
            (None, Pane::Conversation, Down, "nowhere"),
        ],
    );
}

#[test]
fn at_the_edge_a_move_goes_to_the_next_tabs_nearest_pane() {
    let layout = nested();
    let geometry = geometry(&layout, 24, 9);
    let tab = Some("nested");
    assert_moves(
        &geometry,
        &[
            (None, Pane::Conversation, Right, "nested:a"),
            (None, terminal("t"), Right, "nested:a"),
            // It is as high as both of them, and the conversation is the higher one.
            (tab, terminal("a"), Left, "conversation:conversation"),
            (tab, terminal("b"), Right, "one:e"),
            (tab, terminal("d"), Right, "one:e"),
            (Some("one"), terminal("e"), Left, "nested:b"),
            // The Tabs don't go around.
            (None, Pane::Conversation, Left, "nowhere"),
            (Some("one"), terminal("e"), Right, "nowhere"),
            // Up and down never leave the Tab.
            (tab, terminal("a"), Up, "nowhere"),
            (tab, terminal("d"), Down, "nowhere"),
            (None, terminal("t"), Down, "nowhere"),
        ],
    );
    // It lands at the height it came from.
    let lower = split("below", &[(2.0, pane("x")), (1.0, pane("y"))]);
    let layout = self::layout(
        json!({ "terminal": "t", "visible": true }),
        &[("two", lower)],
    );
    assert_moves(
        &self::geometry(&layout, 24, 9),
        &[
            (
                Some("two"),
                terminal("x"),
                Left,
                "conversation:conversation",
            ),
            (Some("two"), terminal("y"), Left, "conversation:t"),
            (None, terminal("t"), Right, "two:y"),
            (None, Pane::Conversation, Right, "two:x"),
        ],
    );
}

#[test]
fn with_wrap_a_move_at_the_edge_comes_back_on_the_other_side_of_the_tab() {
    let layout = nested();
    let geometry = Geometry {
        edge: TerminalEdge::Wrap,
        ..geometry(&layout, 24, 9)
    };
    let tab = Some("nested");
    assert_moves(
        &geometry,
        &[
            (tab, terminal("a"), Left, "nested:b"),
            (tab, terminal("b"), Right, "nested:a"),
            (tab, terminal("d"), Right, "nested:a"),
            (tab, terminal("b"), Up, "nested:c"),
            (tab, terminal("d"), Down, "nested:b"),
            (tab, terminal("c"), Right, "nested:d"),
            (None, terminal("t"), Down, "conversation:conversation"),
            (None, Pane::Conversation, Up, "conversation:t"),
            // There is nothing else in that row or Tab.
            (tab, terminal("a"), Up, "nowhere"),
            (None, Pane::Conversation, Left, "nowhere"),
            (Some("one"), terminal("e"), Right, "nowhere"),
        ],
    );
}

#[test]
fn a_tab_of_an_unknown_kind_is_gone_through_like_any_other() {
    let layout: ThreadLayout = serde_json::from_value(json!({
        "version": 1,
        "revision": 1,
        "conversation_pane": null,
        "tabs": [
            { "id": "new", "kind": "notes" },
            { "id": "one", "kind": "terminal", "name": null, "root": { "pane": "e" } },
        ],
    }))
    .unwrap();
    let new = Some("new");
    assert_moves(
        &geometry(&layout, 24, 9),
        &[
            (None, Pane::Conversation, Right, "new:?"),
            (new, Pane::Placeholder, Right, "one:e"),
            (new, Pane::Placeholder, Left, "conversation:conversation"),
            (Some("one"), terminal("e"), Left, "new:?"),
        ],
    );
}
