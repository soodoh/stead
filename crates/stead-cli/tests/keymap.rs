//! The keymap: what each key comes to in each context, in both presets and under a `config.toml`.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use stead_cli::config::{ConfigError, LoadedConfig};
use stead_cli::keymap::{
    Action, ComposerMode, Context, KeyCommand, Keymap, KeysConfig, OnExit, OptionHint, Pending,
    Preset, Resolution, RunIn,
};
use stead_protocol::request::Page;

const INSERT: Context = Context::Composer(ComposerMode::Insert);
const NORMAL: Context = Context::Composer(ComposerMode::Normal);
const EMACS: Context = Context::Composer(ComposerMode::Emacs);

const PAGES: [Context; 4] = [
    Context::OnPage(Page::Workflows),
    Context::OnPage(Page::PullRequests),
    Context::OnPage(Page::Issues),
    Context::OnPage(Page::Usage),
];

const CONTEXTS: [Context; 17] = [
    Context::Global,
    Context::Sidebar,
    Context::Conversation,
    INSERT,
    NORMAL,
    EMACS,
    Context::Page,
    PAGES[0],
    PAGES[1],
    PAGES[2],
    PAGES[3],
    Context::Settings,
    Context::Diff,
    Context::Popup,
    Context::Terminal,
    Context::EndedTerminal,
    Context::Resize,
];

fn keymap(config_toml: &str) -> Keymap {
    let loaded: LoadedConfig = config_toml.parse().expect("it is fine");
    loaded.keymap
}

fn vim() -> Keymap {
    Keymap::default()
}

fn emacs() -> Keymap {
    keymap("keys.preset = 'emacs'")
}

/// Why a `config.toml` is refused.
fn refusal(config_toml: &str) -> String {
    let loaded: Result<LoadedConfig, ConfigError> = config_toml.parse();
    loaded.expect_err("it is refused").to_string()
}

/// The event a terminal without enhanced keys sends for `key`, such as `C-Space`.
fn press(key: &str) -> KeyEvent {
    let mut modifiers = KeyModifiers::NONE;
    let mut rest = key;
    for (prefix, modifier) in [("C-", KeyModifiers::CONTROL), ("A-", KeyModifiers::ALT)] {
        if let Some(after) = rest.strip_prefix(prefix) {
            rest = after;
            modifiers |= modifier;
        }
    }
    let code = match rest {
        "Space" => KeyCode::Char(' '),
        "Enter" => KeyCode::Enter,
        "Esc" => KeyCode::Esc,
        "Tab" => KeyCode::Tab,
        "S-Tab" => return KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        "S-Enter" => return KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
        "Left" => KeyCode::Left,
        "Down" => KeyCode::Down,
        "Up" => KeyCode::Up,
        "Right" => KeyCode::Right,
        "F1" => KeyCode::F(1),
        // The byte of C-\ is what crossterm calls C-4.
        "\\" if modifiers == KeyModifiers::CONTROL => KeyCode::Char('4'),
        character => {
            let character: char = character.parse().expect("a key this test knows");
            if character.is_uppercase() {
                modifiers |= KeyModifiers::SHIFT;
            }
            KeyCode::Char(character)
        }
    };
    KeyEvent::new(code, modifiers)
}

/// Presses `keys`, which have spaces between them, and returns what the last one comes to. Every
/// one before it has to be pending.
fn resolve(keymap: &Keymap, focus: Context, keys: &str) -> Resolution {
    let mut pending = Pending::default();
    let mut keys = keys.split(' ').peekable();
    loop {
        let key = keys.next().expect("there is a key");
        let resolution = keymap.resolve(&mut pending, focus, press(key));
        if keys.peek().is_none() {
            return resolution;
        }
        assert_eq!(resolution, Resolution::Pending, "after {key}");
    }
}

fn passed(keys: &str) -> Resolution {
    Resolution::PassThrough {
        keys: keys.split(' ').map(press).collect(),
        option_hint: None,
    }
}

#[track_caller]
fn assert_global(keymap: &Keymap, expected: &[(&str, Action)]) {
    for (keys, action) in expected {
        for focus in CONTEXTS {
            assert_eq!(
                resolve(keymap, focus, keys),
                Resolution::Action(*action),
                "{keys} in {focus}"
            );
        }
    }
}

#[test]
fn the_vim_global_layer_acts_whatever_has_the_focus() {
    assert_global(
        &vim(),
        &[
            ("A-J", Action::NextThread),
            ("A-K", Action::PreviousThread),
            ("A-a", Action::NextNeedsYou),
            ("A-A", Action::PreviousNeedsYou),
            ("A-1", Action::OpenThread(1)),
            ("A-9", Action::OpenThread(9)),
            ("C-Space ' 9", Action::OpenThread(9)),
            ("C-Space l", Action::LastThread),
            ("A-w", Action::PickThread),
            ("A-n", Action::NewThread),
            ("A-H", Action::PreviousProject),
            ("A-L", Action::NextProject),
            ("C-Space s", Action::PickProject),
            ("A-B", Action::ToggleSidebar),
            ("C-Space b", Action::ToggleSidebar),
            ("F1", Action::Help),
            ("C-Space ?", Action::Help),
            ("C-Space o", Action::ThreadOptions),
            ("C-Space d", Action::Quit),
            ("C-Space F", Action::PickFile),
        ],
    );
}

/// The prefix table that both presets have, from #128 and #130.
const PANE_KEYS: &[(&str, Action)] = &[
    ("Left", Action::FocusPaneLeft),
    ("Down", Action::FocusPaneDown),
    ("Up", Action::FocusPaneUp),
    ("Right", Action::FocusPaneRight),
    ("c", Action::NewTab),
    ("%", Action::SplitBeside),
    ("\"", Action::SplitBelow),
    ("x", Action::ClosePane),
    ("<", Action::MoveTabLeft),
    (">", Action::MoveTabRight),
    ("!", Action::MovePaneToNewTab),
    ("1", Action::ShowTab(1)),
    ("9", Action::ShowTab(9)),
    ("z", Action::ZoomPane),
    ("[", Action::CopyMode),
    ("Enter", Action::CopyMode),
    ("t", Action::ToggleTerminalPane),
    ("T", Action::RenameTab),
    ("X", Action::CloseTab),
    ("r", Action::ResizeMode),
    ("f", Action::QuickSelect),
    ("E", Action::EditScrollback),
    ("p", Action::PreviousTab),
    ("n", Action::NextTab),
    ("Tab", Action::LastPane),
    ("H", Action::SwapPaneLeft),
    ("J", Action::SwapPaneDown),
    ("K", Action::SwapPaneUp),
    ("L", Action::SwapPaneRight),
];

#[test]
fn both_presets_have_the_keys_of_stead_terminals() {
    for (keymap, prefix) in [(vim(), "C-Space"), (emacs(), "C-z")] {
        for (key, action) in PANE_KEYS {
            assert_global(&keymap, &[(&format!("{prefix} {key}"), *action)]);
        }
    }
    assert_global(
        &vim(),
        &[
            ("A-h", Action::FocusPaneLeft),
            ("A-j", Action::FocusPaneDown),
            ("A-k", Action::FocusPaneUp),
            ("A-l", Action::FocusPaneRight),
            ("A-t", Action::NewTab),
            ("A-T", Action::MovePaneToNewTab),
            ("A-v", Action::SplitBeside),
            ("A-s", Action::SplitBelow),
            ("A-x", Action::ClosePane),
            ("A-i", Action::MoveTabLeft),
            ("A-o", Action::MoveTabRight),
        ],
    );
}

#[test]
fn a_terminal_can_be_left_and_an_ended_one_restarted_or_closed() {
    for keymap in [vim(), emacs()] {
        let action = |focus, keys| match resolve(&keymap, focus, keys) {
            Resolution::Action(action) => action,
            other => panic!("{keys} came to {other:?}"),
        };
        for focus in [Context::Terminal, Context::EndedTerminal] {
            assert_eq!(action(focus, "C-\\ C-n"), Action::LeaveTerminal);
        }
        assert_eq!(action(Context::EndedTerminal, "R"), Action::RestartTerminal);
        assert_eq!(
            action(Context::EndedTerminal, "Enter"),
            Action::RestartTerminal
        );
        assert_eq!(action(Context::EndedTerminal, "x"), Action::CloseTerminal);
        for key in ["R", "Enter", "x"] {
            assert_eq!(resolve(&keymap, Context::Terminal, key), passed(key));
        }
    }
}

#[test]
fn emacs_has_its_window_keys_and_leaves_alt_to_editing() {
    let emacs = emacs();
    assert_eq!(emacs.preset(), Preset::Emacs);
    assert_global(
        &emacs,
        &[
            ("C-z 2", Action::SplitBelow),
            ("C-z 3", Action::SplitBeside),
            ("C-z 0", Action::ClosePane),
            ("C-z o", Action::NextPane),
            ("C-z O", Action::ThreadOptions),
            ("C-z j", Action::NextThread),
            ("C-z ' 2", Action::OpenThread(2)),
            ("C-z ?", Action::Help),
            ("F1", Action::Help),
        ],
    );
    for focus in [
        Context::Sidebar,
        Context::Conversation,
        EMACS,
        Context::Page,
    ] {
        let quit = resolve(&emacs, focus, "C-x C-c");
        assert_eq!(quit, Resolution::Action(Action::Quit), "{focus}");
        let next = resolve(&emacs, focus, "C-x o");
        assert_eq!(next, Resolution::Action(Action::NextRegion), "{focus}");
    }
    for key in ["A-w", "A-f", "A-J", "A-1", "C-Space"] {
        assert_eq!(resolve(&emacs, EMACS, key), passed(key));
    }
    assert_eq!(resolve(&emacs, Context::Terminal, "C-x"), passed("C-x"));
}

#[test]
fn every_vim_alt_chord_has_a_prefix_form() {
    let mut chords = 0;
    for entry in vim().help(Context::Global).remove(0).entries {
        chords += entry.keys.iter().filter(|it| it.starts_with("A-")).count();
        if entry.keys.iter().any(|it| it.starts_with("A-")) {
            let has_prefix_form = entry.keys.iter().any(|it| it.starts_with("C-Space "));
            assert!(has_prefix_form, "{entry:?}");
        }
    }
    assert_eq!(chords, 29);
}

#[test]
fn the_prefix_twice_sends_the_prefix_key() {
    for (keymap, prefix) in [
        (vim(), "C-Space"),
        (emacs(), "C-z"),
        (keymap("keys.prefix = 'C-b'"), "C-b"),
    ] {
        let twice = resolve(&keymap, Context::Terminal, &format!("{prefix} {prefix}"));
        assert_eq!(twice, passed(prefix));
    }
}

#[test]
fn a_key_goes_to_the_global_layer_then_the_focused_region_then_through() {
    let keymap = keymap(
        "[keys.global]\n'C-t' = 'new_thread'\n\
         [keys.conversation]\n'C-t' = 'find'\n'x' = 'fork_thread'\n'prefix x' = 'find'\n'prefix y' = 'find'",
    );
    let action = |keys, focus| match resolve(&keymap, focus, keys) {
        Resolution::Action(action) => Some(action),
        _ => None,
    };
    assert_eq!(
        action("C-t", Context::Conversation),
        Some(Action::NewThread)
    );
    assert_eq!(action("x", Context::Conversation), Some(Action::ForkThread));
    assert_eq!(resolve(&keymap, Context::Page, "x"), passed("x"));
    // The same holds after the prefix.
    let after_prefix = action("C-Space x", Context::Conversation);
    assert_eq!(after_prefix, Some(Action::ClosePane));
    assert_eq!(
        action("C-Space y", Context::Conversation),
        Some(Action::Find)
    );
    let elsewhere = resolve(&keymap, Context::Page, "C-Space y");
    assert_eq!(elsewhere, Resolution::Unbound);
}

#[test]
fn the_composer_keeps_its_text_and_its_modes_differ() {
    let vim = vim();
    for key in ["j", "J", "?", "/", "1", "Space"] {
        assert_eq!(resolve(&vim, INSERT, key), passed(key));
    }
    for (focus, key, action) in [
        (INSERT, "Esc", Action::NormalMode),
        (NORMAL, "Esc", Action::FocusConversation),
        (INSERT, "Enter", Action::Send),
        (INSERT, "C-j", Action::Newline),
        (INSERT, "S-Enter", Action::Newline),
        (INSERT, "S-Tab", Action::CycleMode),
        (INSERT, "C-o", Action::ThreadOptions),
        (INSERT, "C-c", Action::Cancel),
        (INSERT, "C-d", Action::QuitIfEmpty),
        (EMACS, "C-d", Action::QuitIfEmpty),
    ] {
        let resolution = resolve(&vim, focus, key);
        assert_eq!(resolution, Resolution::Action(action), "{key} in {focus}");
    }
    assert_eq!(resolve(&vim, EMACS, "Esc"), passed("Esc"));
}

#[test]
fn a_terminal_gets_every_key_but_the_global_layers() {
    for key in ["Esc", "C-c", "C-w", "C-o", "S-Tab", "Enter", "A-f", "j"] {
        assert_eq!(resolve(&vim(), Context::Terminal, key), passed(key));
    }
}

#[test]
fn a_sequence_that_comes_to_nothing_reaches_only_those_it_cannot_harm() {
    let terminal = resolve(&vim(), Context::Terminal, "C-\\ x");
    assert_eq!(terminal, passed("C-\\ x"));
    // The `f` would be written in the composer.
    assert_eq!(resolve(&emacs(), EMACS, "C-x f"), Resolution::Unbound);
    assert_eq!(resolve(&vim(), INSERT, "C-Space Esc"), Resolution::Unbound);
}

#[test]
fn the_global_layer_acts_even_after_a_half_typed_sequence() {
    let vim = vim();
    for (focus, keys, action) in [
        (Context::Conversation, "g A-J", Action::NextThread),
        (Context::Conversation, "g F1", Action::Help),
        // Not the conversation's own `f`.
        (Context::Conversation, "g C-Space f", Action::QuickSelect),
    ] {
        let resolution = resolve(&vim, focus, keys);
        assert_eq!(resolution, Resolution::Action(action), "{keys}");
    }
    let composer = resolve(&emacs(), EMACS, "C-x C-z l");
    assert_eq!(composer, Resolution::Action(Action::LastThread));
    // A Terminal's program gets both keys, whatever the second is (#130).
    let terminal = resolve(&vim, Context::Terminal, "C-\\ A-J");
    assert_eq!(terminal, passed("C-\\ A-J"));
}

#[test]
fn a_pending_sequence_says_whether_it_began_with_the_prefix_and_can_be_given_up() {
    let mut pending = Pending::default();
    assert!(!pending.after_prefix());
    vim().resolve(&mut pending, INSERT, press("C-Space"));
    assert!(pending.after_prefix());
    vim().resolve(&mut pending, INSERT, press("l"));
    assert_eq!(pending, Pending::default());

    vim().resolve(&mut pending, Context::Terminal, press("C-\\"));
    assert!(!pending.after_prefix());
    assert_eq!(pending.take(), [press("C-\\")]);
    assert_eq!(pending, Pending::default());
}

#[test]
fn enhanced_key_reports_mean_the_same_keys() {
    let vim = vim();
    let alt_shift = KeyModifiers::ALT | KeyModifiers::SHIFT;
    for (event, action) in [
        // With enhanced keys, crossterm leaves the letter small.
        (
            KeyEvent::new(KeyCode::Char('j'), alt_shift),
            Action::NextThread,
        ),
        (
            KeyEvent::new(KeyCode::Char('J'), KeyModifiers::ALT),
            Action::NextThread,
        ),
    ] {
        let resolution = vim.resolve(&mut Pending::default(), INSERT, event);
        assert_eq!(resolution, Resolution::Action(action));
    }

    let mut pending = Pending::default();
    let backslash = KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::CONTROL);
    let first = vim.resolve(&mut pending, Context::Terminal, backslash);
    assert_eq!(first, Resolution::Pending);
    let second = vim.resolve(&mut pending, Context::Terminal, press("C-n"));
    assert_eq!(second, Resolution::Action(Action::LeaveTerminal));
}

#[test]
fn keys_with_other_modifiers_are_other_keys() {
    let vim = vim();
    let shift = KeyModifiers::SHIFT;
    for (focus, code, modifiers) in [
        (Context::Conversation, 'r', KeyModifiers::SUPER),
        (Context::Sidebar, 'd', KeyModifiers::SUPER | shift),
        (Context::Conversation, 'y', KeyModifiers::HYPER),
        (Context::Conversation, 'y', KeyModifiers::META),
        // With enhanced keys, A-! on a US keyboard. Nothing tells which character it is.
        (Context::Conversation, '1', KeyModifiers::ALT | shift),
    ] {
        let event = KeyEvent::new(KeyCode::Char(code), modifiers);
        let resolution = vim.resolve(&mut Pending::default(), focus, event);
        let expected = Resolution::PassThrough {
            keys: vec![event],
            option_hint: None,
        };
        assert_eq!(resolution, expected);
    }
}

#[test]
fn the_file_remaps_per_context_over_the_preset() {
    let keymap = keymap(
        "keys.prefix = 'C-a'\n\
         [keys.global]\n'A-w' = 'none'\n'A-n' = 'pick_thread'\n'A-z' = 'zoom_pane'\n\
         [keys.sidebar]\n'n' = 'new_thread'\n\
         [keys.composer.insert]\n'C-s' = 'send'\n\
         [keys.composer.normal]\n'Esc' = 'none'\n\
         [keys.terminal]\n'C-\\ C-n' = 'none'\n'C-\\' = 'leave_terminal'",
    );
    assert_global(
        &keymap,
        &[
            ("A-n", Action::PickThread),
            ("A-z", Action::ZoomPane),
            ("C-a l", Action::LastThread),
        ],
    );
    for (focus, key, action) in [
        (Context::Sidebar, "n", Action::NewThread),
        (INSERT, "C-s", Action::Send),
        (INSERT, "Enter", Action::Send),
        (Context::Terminal, "C-\\", Action::LeaveTerminal),
    ] {
        assert_eq!(resolve(&keymap, focus, key), Resolution::Action(action));
    }
    let next = Resolution::Action(Action::FindNext);
    assert_eq!(resolve(&keymap, Context::Conversation, "n"), next);
    // A freed key reaches the program, and so does the preset's prefix.
    assert_eq!(resolve(&keymap, Context::Terminal, "A-w"), passed("A-w"));
    let old_prefix = resolve(&keymap, Context::Terminal, "C-Space");
    assert_eq!(old_prefix, passed("C-Space"));
    assert_eq!(resolve(&keymap, NORMAL, "Esc"), passed("Esc"));
}

#[test]
fn a_page_has_the_keys_of_every_page_and_its_own() {
    let vim = vim();
    for page in PAGES {
        for (key, action) in [
            ("j", Action::SelectNext),
            ("Tab", Action::NextPageTab),
            ("/", Action::SearchPage),
            ("F", Action::FilterPage),
            ("o", Action::OpenLink),
            ("Esc", Action::Close),
        ] {
            let resolution = resolve(&vim, page, key);
            assert_eq!(resolution, Resolution::Action(action), "{key} in {page}");
        }
    }
    // Needs you and Settings have nothing to filter.
    assert_eq!(resolve(&vim, Context::Page, "/"), passed("/"));
}

#[test]
fn the_file_remaps_every_page_or_one() {
    let keymap = keymap(
        "[keys.page.usage]\n's' = 'search_page'\n'/' = 'none'\n'x' = 'open_link'\n\
         [keys.page]\n'x' = 'fold'\n'o' = 'none'\n'j' = 'none'",
    );
    let [workflows, _, _, usage] = PAGES;
    let action = |focus, key| match resolve(&keymap, focus, key) {
        Resolution::Action(action) => Some(action),
        _ => None,
    };
    // Every page has what `[keys.page]` says, unless its own table says something else.
    assert_eq!(action(Context::Page, "x"), Some(Action::Fold));
    assert_eq!(action(workflows, "x"), Some(Action::Fold));
    assert_eq!(action(usage, "x"), Some(Action::OpenLink));
    for focus in [Context::Page, workflows, usage] {
        assert_eq!(action(focus, "o"), None, "{focus}");
        assert_eq!(action(focus, "j"), None, "{focus}");
    }
    // Its own keys are nobody else's.
    assert_eq!(action(usage, "s"), Some(Action::SearchPage));
    assert_eq!(action(usage, "/"), None);
    assert_eq!(action(workflows, "s"), None);
    assert_eq!(action(workflows, "/"), Some(Action::SearchPage));
    assert_eq!(
        keymap.key_for(usage, Action::SearchPage).as_deref(),
        Some("s")
    );
}

#[test]
fn every_action_can_be_bound_by_its_name() {
    for action in Action::all().filter(|it| *it != Action::SendPrefix) {
        let keymap = keymap(&format!("[keys.page]\n'F5' = '{}'", action.name()));
        // `F5` isn't one of the keys that `press` knows.
        let event = KeyEvent::from(KeyCode::F(5));
        let resolution = keymap.resolve(&mut Pending::default(), Context::Page, event);
        assert_eq!(resolution, Resolution::Action(action));
    }
}

#[test]
fn keys_commands_parse_with_their_defaults_and_run_from_anywhere() {
    let keymap = keymap(
        "[[keys.command]]\nkey = 'prefix g'\ncommand = 'lazygit'\n\
         [[keys.command]]\nkey = 'A-n'\ncommand = 'just test'\nrun = 'split'\non_exit = 'keep'\n\
         [[keys.command]]\nkey = 'prefix e'\ncommand = 'yazi'\nrun = 'tab'\non_exit = 'close'",
    );
    let command = |key: &str, command: &str, run, on_exit| {
        Resolution::Command(KeyCommand {
            key: key.to_owned(),
            command: command.to_owned(),
            run,
            on_exit,
        })
    };
    for focus in CONTEXTS {
        assert_eq!(
            resolve(&keymap, focus, "C-Space g"),
            command("prefix g", "lazygit", RunIn::Popup, OnExit::Close)
        );
        // It takes the preset's key.
        assert_eq!(
            resolve(&keymap, focus, "A-n"),
            command("A-n", "just test", RunIn::Split, OnExit::Keep)
        );
        assert_eq!(
            resolve(&keymap, focus, "C-Space e"),
            command("prefix e", "yazi", RunIn::Tab, OnExit::Close)
        );
    }
}

#[test]
fn a_file_with_anything_wrong_is_refused_whole() {
    let wrong = [
        "[keys.sidebar]\n'j' = 'select_next'\n'q' = 'frobnicate'",
        "[keys.global]\n'A-0' = 'open_thread_10'",
        "[keys.side_bar]\n'j' = 'select_next'",
        "keys.preset = 'nano'",
        "[[keys.command]]\nkey = 'prefix g'",
        "[[keys.command]]\nkey = 'prefix g'\ncommand = 'lazygit'\nrun = 'window'",
        "[[keys.command]]\nkey = 'prefix g'\ncommand = 'lazygit'\nonexit = 'keep'",
        "[[keys.command]]\nkey = 'prefix g'\ncommand = ' '",
        "[[keys.command]]\nkey = 'g'\ncommand = 'lazygit'",
        "[keys.sidebar]\n'Ctrl-j' = 'select_next'",
        "[keys.sidebar]\n'S-j' = 'select_next'",
        "[keys.sidebar]\n'C-' = 'select_next'",
        "[keys.sidebar]\n'' = 'select_next'",
        "[keys.page]\n'j' = 'select_next'\n'q' = 'frobnicate'",
        "[keys.page.usage]\n'q' = 'frobnicate'",
        "[keys.page.projects]\n'j' = 'select_next'",
        "[keys.page]\n'F F' = 'fold'",
        "[keys.composer.insert]\n'j k' = 'normal_mode'",
        "[keys.global]\n'x' = 'close_pane'",
        "[keys.terminal]\n'q' = 'leave_terminal'",
        "keys.prefix = 'a'",
        "keys.prefix = 'C-Space l'",
        "[keys.conversation]\n'g' = 'select_first'",
        "[keys.conversation]\n'G G' = 'select_last'",
        "keys.prefix = 'A-a'",
        "[keys.sidebar]\n'C-A-x' = 'fold'\n'A-C-x' = 'open'",
        "[keys.global]\n'prefix g' = 'new_thread'\n[[keys.command]]\nkey = 'C-Space g'\ncommand = 'lazygit'",
    ];
    let refusals: Vec<String> = wrong
        .iter()
        .map(|it| {
            format!(
                "{it}\n=> {}\n",
                refusal(it).trim_end().replace('\n', "\n   ")
            )
        })
        .collect();
    insta::assert_snapshot!("refusals", refusals.join("\n"));
}

/// The help for `focus`, as lines.
fn help(keymap: &Keymap, focus: Context) -> String {
    let mut lines = String::new();
    for group in keymap.help(focus) {
        lines += &format!("[{}]\n", group.context);
        for entry in group.entries {
            lines += &format!("{:<24}{}\n", entry.keys.join(", "), entry.description);
        }
    }
    lines
}

#[test]
fn the_help_lists_what_each_focus_can_do() {
    for (preset, keymap, composers) in [
        ("vim", vim(), &[INSERT, NORMAL][..]),
        ("emacs", emacs(), &[EMACS]),
    ] {
        let mut listing = help(&keymap, Context::Global);
        let regions = [
            Context::Sidebar,
            Context::Conversation,
            Context::Pending,
            Context::Page,
            PAGES[3],
            Context::Diff,
            Context::Popup,
            Context::Terminal,
            Context::EndedTerminal,
            Context::Resize,
        ];
        for focus in regions.iter().chain(composers) {
            let help = help(&keymap, *focus);
            let own = help.strip_suffix(&self::help(&keymap, Context::Global));
            listing += "\n";
            listing += own.expect("the global layer comes after the region's keys");
        }
        insta::assert_snapshot!(format!("help_{preset}"), listing);
    }
}

#[test]
fn the_help_follows_the_file_and_leaves_out_keys_that_cannot_act() {
    let keymap = keymap(
        "[keys.global]\n'C-o' = 'new_thread'\n'A-w' = 'none'\n\
         [keys.composer.normal]\n'Esc' = 'none'\n'Q' = 'stop_turn'\n\
         [[keys.command]]\nkey = 'prefix g'\ncommand = 'lazygit'",
    );
    let help = help(&keymap, NORMAL);
    let line = |what: &str| help.lines().find(|it| it.ends_with(what));
    assert_eq!(
        line("Stop the Turn"),
        Some("Q                       Stop the Turn")
    );
    assert_eq!(line("lazygit"), Some("C-Space g               lazygit"));
    assert_eq!(
        line("New Thread"),
        Some("A-n, C-Space N, C-o     New Thread")
    );
    assert_eq!(
        line("Pick a Thread"),
        Some("C-Space w               Pick a Thread")
    );
    // The global C-o hides the composer's own.
    assert_eq!(
        line("Thread options"),
        Some("C-Space o               Thread options")
    );
    assert_eq!(line("Focus the conversation"), None);
}

#[test]
fn a_character_that_option_composed_carries_a_hint() {
    let hint = |typed: char, chord: &str, prefix_form: Option<&str>| {
        Some(OptionHint {
            typed,
            chord: chord.to_owned(),
            prefix_form: prefix_form.map(str::to_owned),
        })
    };
    let hint_of = |keymap: &Keymap, focus, typed: &str| match resolve(keymap, focus, typed) {
        // The character still goes where it would have gone.
        Resolution::PassThrough { keys, option_hint } => {
            assert_eq!(keys, [press(typed)]);
            option_hint
        }
        other => panic!("{typed} came to {other:?}"),
    };

    let vim = vim();
    for focus in [INSERT, Context::Conversation, Context::Terminal] {
        let down = hint_of(&vim, focus, "∆");
        assert_eq!(down, hint('∆', "A-j", Some("C-Space Down")));
        let up = hint_of(&vim, focus, "˚");
        assert_eq!(up, hint('˚', "A-k", Some("C-Space Up")));
        let picker = hint_of(&vim, focus, "∑");
        assert_eq!(picker, hint('∑', "A-w", Some("C-Space w")));
    }

    // A letter of some language is likely meant where text goes, and not elsewhere.
    for (typed, chord, prefix_form) in [
        ("Ô", "A-J", "C-Space j"),
        ("å", "A-a", "C-Space a"),
        ("£", "A-3", "C-Space ' 3"),
    ] {
        assert_eq!(hint_of(&vim, INSERT, typed), None);
        let character = typed.parse().expect("one character");
        let elsewhere = hint_of(&vim, Context::Conversation, typed);
        assert_eq!(elsewhere, hint(character, chord, Some(prefix_form)));
    }

    // Only for chords that are bound.
    assert_eq!(hint_of(&vim, Context::Conversation, "∫"), None);
    assert_eq!(hint_of(&vim, Context::Conversation, "日"), None);
    assert_eq!(hint_of(&emacs(), EMACS, "∆"), None);
    let freed = keymap("[keys.global]\n'A-j' = 'none'\n'prefix Up' = 'none'");
    assert_eq!(hint_of(&freed, INSERT, "∆"), None);
    assert_eq!(hint_of(&freed, INSERT, "˚"), hint('˚', "A-k", None));
}

#[test]
fn the_schema_describes_the_keys() {
    let schema = schemars::schema_for!(KeysConfig).to_value();
    let actions = schema["$defs"]["Action"]["oneOf"]
        .as_array()
        .expect("the action names");
    assert_eq!(actions.len(), Action::all().count() + 1);
    assert!(actions.iter().any(|it| it["const"] == "open_thread_9"));
    assert!(actions.iter().any(|it| it["const"] == "none"));
    let command = &schema["$defs"]["KeyCommand"];
    assert_eq!(command["required"], serde_json::json!(["key", "command"]));
    assert_eq!(command["properties"]["run"]["default"], "popup");
    assert_eq!(command["properties"]["on_exit"]["default"], "close");
    for table in [
        "global",
        "sidebar",
        "conversation",
        "composer",
        "page",
        "diff",
        "popup",
        "terminal",
        "ended_terminal",
        "resize",
        "command",
    ] {
        assert!(schema["properties"][table].is_object(), "{table}");
    }
    let page = &schema["$defs"]["PageBindings"];
    assert_eq!(
        page["additionalProperties"],
        serde_json::json!({ "$ref": "#/$defs/Action" })
    );
    for own in ["workflows", "pull_requests", "issues", "usage"] {
        assert!(page["properties"][own].is_object(), "{own}");
    }
}

#[test]
fn resize_mode_has_its_own_keys_in_both_presets() {
    for (keymap, prefix) in [(vim(), "C-Space"), (emacs(), "C-z")] {
        assert_global(&keymap, &[(&format!("{prefix} r"), Action::ResizeMode)]);
        for (key, action) in [
            ("h", Action::ResizeLeft),
            ("j", Action::ResizeDown),
            ("k", Action::ResizeUp),
            ("l", Action::ResizeRight),
            ("H", Action::ResizeLeftBy5),
            ("J", Action::ResizeDownBy5),
            ("K", Action::ResizeUpBy5),
            ("L", Action::ResizeRightBy5),
            ("Esc", Action::LeaveResizeMode),
            ("Enter", Action::LeaveResizeMode),
        ] {
            let resolved = resolve(&keymap, Context::Resize, key);
            assert_eq!(resolved, Resolution::Action(action), "{key}");
        }
    }
}

#[test]
fn the_settings_view_has_keys_of_its_own() {
    let expected = [
        ("o", Action::OverrideSetting),
        ("x", Action::ClearSetting),
        ("a", Action::AddProfile),
        ("r", Action::RenameProfile),
        ("s", Action::SignIn),
        ("Enter", Action::Open),
        ("Tab", Action::NextPageTab),
    ];
    for keymap in [vim(), emacs()] {
        for (keys, action) in expected {
            let resolved = resolve(&keymap, Context::Settings, keys);
            assert_eq!(resolved, Resolution::Action(action), "{keys}");
        }
    }
    let opens = Resolution::Action(Action::ConversationSettings);
    assert_eq!(resolve(&vim(), Context::Conversation, "Space a"), opens);
    assert_eq!(resolve(&emacs(), Context::Conversation, "C-c a"), opens);
    assert_eq!(resolve(&emacs(), EMACS, "C-c a"), opens);

    let keymap = keymap("[keys.page.settings]\n'x' = 'none'\n'd' = 'clear_setting'\n");
    let clears = Resolution::Action(Action::ClearSetting);
    assert_eq!(resolve(&keymap, Context::Settings, "d"), clears);
    assert_eq!(resolve(&keymap, Context::Settings, "x"), passed("x"));
}

#[test]
fn the_diff_view_has_keys_of_its_own_in_both_presets() {
    for (keymap, next_region, cancel) in [
        (vim(), "C-w w", ("C-c", Action::Cancel)),
        (emacs(), "C-x o", ("C-x C-c", Action::Quit)),
    ] {
        for (keys, action) in [
            ("j", Action::SelectNext),
            ("k", Action::SelectPrevious),
            ("Down", Action::SelectNext),
            ("Up", Action::SelectPrevious),
            ("g g", Action::SelectFirst),
            ("G", Action::SelectLast),
            ("Enter", Action::Open),
            ("z", Action::Fold),
            ("Tab", Action::NextPageTab),
            ("Right", Action::NextPageTab),
            ("S-Tab", Action::PreviousPageTab),
            ("Left", Action::PreviousPageTab),
            ("P", Action::OpenDiffInPager),
            ("Esc", Action::Close),
            (next_region, Action::NextRegion),
            cancel,
        ] {
            assert_eq!(
                resolve(&keymap, Context::Diff, keys),
                Resolution::Action(action),
                "{keys}"
            );
        }
    }
    assert_eq!(
        resolve(&vim(), Context::Diff, "L"),
        Resolution::Action(Action::NextPageTab)
    );
    assert_eq!(
        resolve(&vim(), Context::Diff, "H"),
        Resolution::Action(Action::PreviousPageTab)
    );
    let custom = keymap("[keys.diff]\n'P' = 'none'\n'v' = 'open_diff_in_pager'\n");
    assert_eq!(
        resolve(&custom, Context::Diff, "v"),
        Resolution::Action(Action::OpenDiffInPager)
    );
    assert_eq!(resolve(&custom, Context::Diff, "P"), passed("P"));
}
