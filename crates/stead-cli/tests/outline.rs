//! The outline page widget, which Needs you, Settings and the pages of #132 are drawn with: tabs,
//! foldable groups of rows, the detail under the selected row and that row's keys, by keyboard and
//! by mouse. The page here is scripted, as each of those is a View's own.

mod common;

use common::app_driver::SIZES;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::{Position, Rect, Size};
use ratatui::style::Stylize;
use stead_cli::app::outline::{Group, Hint, Move, Outcome, Outline, Part, Row, TabLabel, Target};
use stead_cli::render::outline;

fn hint(key: &str, label: &str) -> Hint {
    Hint {
        key: key.to_owned(),
        label: label.to_owned(),
    }
}

fn tab(name: &str, short: &str) -> TabLabel {
    TabLabel {
        name: name.to_owned(),
        short: short.to_owned(),
    }
}

fn row(id: &str, title: &str, right: &str, detail: &[&str]) -> Row {
    Row {
        id: id.to_owned(),
        mark: "●".green(),
        title: title.to_owned(),
        right: right.to_owned(),
        detail: detail.iter().map(|it| (*it).to_owned()).collect(),
        hints: vec![hint("Enter", &format!("open {id}")), hint("o", "override")],
        ..Row::default()
    }
}

fn group(name: &str, folded: bool, rows: Vec<Row>) -> Group {
    Group {
        name: name.to_owned(),
        title: name.to_owned(),
        folded,
        rows,
    }
}

/// A page with two tabs, an open group and a folded one.
fn settings() -> Outline {
    let detail = [
        "Which model a new Thread of this Project starts with, unless its profile names one.",
        "Set in the Project.",
    ];
    Outline {
        tabs: vec![tab("Environment", "Env"), tab("Project", "Proj")],
        tab: 0,
        groups: vec![
            group(
                "Threads",
                false,
                vec![
                    row("follow_up", "Follow-up", "steer", &["Steer or queue."]),
                    row("model", "Model", "opus", &detail),
                ],
            ),
            group("Terminals", true, vec![row("shell", "Shell", "fish", &[])]),
        ],
        empty: "Nothing here.".to_owned(),
        fold_hints: vec![hint("z", "fold or unfold")],
        ..Outline::default()
    }
}

fn screen(page: &Outline, selection: Option<&Target>, size: Size) -> String {
    let mut terminal = Terminal::new(TestBackend::new(size.width, size.height)).unwrap();
    terminal
        .draw(|frame| outline::draw(frame, page, selection, frame.area()))
        .unwrap();
    terminal.backend().to_string()
}

#[track_caller]
fn assert_page_snapshots(page: &Outline, selection: Option<&Target>, name: &str) {
    for size in SIZES {
        let suffix = format!("{}x{}", size.width, size.height);
        insta::with_settings!({ snapshot_suffix => suffix, omit_expression => true }, {
            insta::assert_snapshot!(name, screen(page, selection, size));
        });
    }
}

fn row_target(id: &str) -> Option<Target> {
    Some(Target::Row(id.to_owned()))
}

fn group_target(name: &str) -> Option<Target> {
    Some(Target::Group(name.to_owned()))
}

/// The part that was drawn on the first line with `text`, on a screen of 80×24.
#[track_caller]
fn part_on(page: &Outline, selection: Option<&Target>, text: &str) -> Option<Part> {
    let shown = screen(page, selection, Size::new(80, 24));
    let found = shown.lines().enumerate().find_map(|(row, line)| {
        let line = line.trim_start_matches('"');
        let column = line[..line.find(text)?].chars().count();
        Some(Position::new(column as u16, row as u16))
    });
    let at = found.unwrap_or_else(|| panic!("no {text:?} in:\n{shown}"));
    outline::part_at(page, selection, Rect::new(0, 0, 80, 24), at)
}

#[test]
fn the_tabs_the_groups_the_detail_and_the_keys_show() {
    let page = settings();
    assert_page_snapshots(&page, None, "first_row");
    assert_page_snapshots(&page, row_target("model").as_ref(), "detail");
    assert_page_snapshots(&page, group_target("Terminals").as_ref(), "folded_group");
}

#[test]
fn the_keyboard_moves_folds_opens_and_turns_tabs() {
    let mut page = settings();
    let mut selection = None;
    assert_eq!(page.selected(selection.as_ref()), row_target("follow_up"));
    // Down over the rows and the folded group, which keeps its own, and no further.
    for expected in [
        row_target("model"),
        group_target("Terminals"),
        group_target("Terminals"),
    ] {
        page.go(&mut selection, Move::Next);
        assert_eq!(selection, expected);
    }
    page.go(&mut selection, Move::First);
    assert_eq!(selection, group_target("Threads"));
    page.go(&mut selection, Move::Previous);
    assert_eq!(selection, group_target("Threads"));
    page.go(&mut selection, Move::Last);
    assert_eq!(selection, group_target("Terminals"));

    // Opening a group folds or unfolds it, and opening a row is the page's.
    let fold = |name: &str| Some(Outcome::Fold(name.to_owned()));
    assert_eq!(page.open(&mut selection), fold("Terminals"));
    selection = row_target("model");
    assert_eq!(
        page.open(&mut selection),
        Some(Outcome::Open("model".to_owned()))
    );
    // Folding from a row leaves the group's own line selected.
    assert_eq!(page.fold(&mut selection), fold("Threads"));
    assert_eq!(selection, group_target("Threads"));
    page.groups[0].folded = true;
    assert_eq!(
        page.selected(row_target("model").as_ref()),
        group_target("Threads")
    );

    assert_eq!(page.turn(1), Some(Outcome::Tab(1)));
    assert_eq!(page.turn(-1), Some(Outcome::Tab(1)));
    page.tabs.truncate(1);
    assert_eq!(page.turn(1), None);
}

#[test]
fn the_mouse_picks_a_tab_a_group_and_a_row() {
    let page = settings();
    assert_eq!(part_on(&page, None, "Project"), Some(Part::Tab(1)));
    let threads = Some(Part::Group("Threads".to_owned()));
    assert_eq!(part_on(&page, None, "Threads"), threads);
    let model = Some(Part::Row("model".to_owned()));
    assert_eq!(part_on(&page, None, "Model"), model);
    // The detail under a row is the row's.
    assert_eq!(
        part_on(&page, row_target("model").as_ref(), "Set in the Project."),
        model
    );
    // The bottom line is no part.
    assert_eq!(part_on(&page, None, "override"), None);

    let mut selection = None;
    let click = |selection: &mut Option<Target>, part: Part| page.click(selection, part);
    let row = Part::Row("model".to_owned());
    // A first click selects, and a second opens.
    assert_eq!(click(&mut selection, row.clone()), None);
    assert_eq!(selection, row_target("model"));
    assert_eq!(
        click(&mut selection, row),
        Some(Outcome::Open("model".to_owned()))
    );
    assert_eq!(click(&mut selection, Part::Tab(0)), None);
    assert_eq!(click(&mut selection, Part::Tab(1)), Some(Outcome::Tab(1)));
    assert_eq!(
        click(&mut selection, Part::Group("Terminals".to_owned())),
        Some(Outcome::Fold("Terminals".to_owned()))
    );
    assert_eq!(selection, group_target("Terminals"));
}

#[test]
fn a_long_page_scrolls_to_keep_the_selected_row_and_its_detail_in_sight() {
    let rows = (0..40)
        .map(|at| {
            row(
                &format!("r{at}"),
                &format!("Row {at}"),
                "",
                &["Its detail."],
            )
        })
        .collect();
    let page = Outline {
        groups: vec![group("Many", false, rows)],
        ..settings()
    };
    let shown = screen(&page, row_target("r30").as_ref(), Size::new(60, 20));
    assert!(shown.contains("›   ● Row 30"), "{shown}");
    assert!(shown.contains("Its detail."), "{shown}");
    assert!(!shown.contains("Row 0"), "{shown}");
    assert_eq!(
        part_on(&page, row_target("r30").as_ref(), "Row 30"),
        Some(Part::Row("r30".to_owned()))
    );
}

#[test]
fn keys_that_do_not_fit_on_one_line_take_another() {
    let page = Outline {
        hints: vec![hint("/", "search"), hint("F", "filter")],
        ..settings()
    };
    let bottom = |width| -> Vec<String> {
        let shown = screen(&page, None, Size::new(width, 20));
        let lines = shown.lines().skip(18);
        lines
            .map(|line| line.trim_matches(['"', ' ']).to_owned())
            .collect()
    };
    let all = "Enter open follow_up · o override · / search · F filter";
    assert_eq!(bottom(80), ["", all]);
    let two = ["Enter open follow_up · o override", "/ search · F filter"];
    assert_eq!(bottom(40), two);
}

#[test]
fn an_empty_page_says_so_and_no_size_is_too_small() {
    let page = Outline {
        empty: "Nothing here.".to_owned(),
        ..Outline::default()
    };
    assert!(screen(&page, None, Size::new(40, 5)).contains("Nothing here."));
    assert_eq!(page.selected(None), None);
    for width in [1, 2, 5, 20] {
        for height in [0, 1, 2, 3, 6] {
            screen(&settings(), None, Size::new(width, height));
        }
    }
}

/// The seven tabs of Settings, with the one at `tab` open.
fn seven_tabs(tab: usize) -> Outline {
    let names = [
        "Environment",
        "Project",
        "Harness profiles",
        "Conversation",
        "Appearance",
        "Keys",
        "This Device",
    ];
    Outline {
        tabs: names.map(|name| self::tab(name, name)).into(),
        tab,
        ..settings()
    }
}

#[test]
fn tabs_that_do_not_fit_scroll_to_the_open_one() {
    let line = |tab, width| {
        let shown = screen(&seven_tabs(tab), None, Size::new(width, 10));
        shown.lines().next().unwrap().to_owned()
    };
    // Whichever is open, all of it shows, and the marks say that there is more.
    for (tab, name) in seven_tabs(0).tabs.iter().enumerate() {
        let shown = line(tab, 40);
        assert!(shown.contains(&name.name), "{shown}");
        assert_eq!(
            shown.contains('‹'),
            !shown.contains("Environment"),
            "{shown}"
        );
        assert_eq!(
            shown.contains('›'),
            !shown.contains("This Device"),
            "{shown}"
        );
    }
    assert!(!line(3, 100).contains(['‹', '›']), "all of them fit");
}

#[test]
fn a_click_on_a_scrolled_tab_is_on_the_one_that_shows_there() {
    for open in 0..7 {
        let page = seven_tabs(open);
        let size = Size::new(40, 10);
        let shown = screen(&page, None, size);
        let line = shown.lines().next().unwrap().trim_matches('"').to_owned();
        for (tab, label) in page.tabs.iter().enumerate() {
            let Some(at) = line.find(&label.name) else {
                continue;
            };
            let column = line[..at].chars().count() as u16;
            let part = outline::part_at(
                &page,
                None,
                Rect::new(0, 0, 40, 10),
                Position::new(column, 0),
            );
            assert_eq!(part, Some(Part::Tab(tab)), "{line}");
        }
    }
}

#[test]
fn a_long_right_side_leaves_the_title_in_sight() {
    let long = row(
        "model",
        "default_model",
        "claude, opus, with a lot more · Environment",
        &[],
    );
    let mut page = settings();
    page.groups = vec![group("Threads", false, vec![long])];
    let shown = screen(&page, None, Size::new(44, 10));
    let line = shown.lines().find(|line| line.contains("default_model"));
    let line = line.unwrap_or_else(|| panic!("no title in:\n{shown}"));
    assert!(line.contains("· Environment"), "{line}");
}
