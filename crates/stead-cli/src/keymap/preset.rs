//! The bindings each preset starts with.
//!
//! The Alt chords and most prefix forms are the owner's (#37, #52, #53, #128, #130). The spec wants
//! a prefix form for every Alt chord but doesn't name one for some Thread and Project chords. Those
//! are chosen here from what is free: `j` and `k` are the chords' own letters, `N` stands in for
//! `n`, which is the next Tab, and `(`, `)`, `w` and `'` are tmux's keys for the same moves between
//! its sessions and windows.

use super::action::Action;
use super::config::Preset;
use super::{ComposerMode, Context};

const INSERT: Context = Context::Composer(ComposerMode::Insert);
const NORMAL: Context = Context::Composer(ComposerMode::Normal);
const EMACS: Context = Context::Composer(ComposerMode::Emacs);

/// The global layer's Alt chords. Only vim has them: in emacs, Meta is for editing.
const ALT_CHORDS: &[(&str, Action)] = &[
    ("A-J", Action::NextThread),
    ("A-K", Action::PreviousThread),
    ("A-a", Action::NextNeedsYou),
    ("A-A", Action::PreviousNeedsYou),
    ("A-w", Action::PickThread),
    ("A-n", Action::NewThread),
    ("A-L", Action::NextProject),
    ("A-H", Action::PreviousProject),
    ("A-B", Action::ToggleSidebar),
    ("A-h", Action::FocusPaneLeft),
    ("A-j", Action::FocusPaneDown),
    ("A-k", Action::FocusPaneUp),
    ("A-l", Action::FocusPaneRight),
    ("A-t", Action::NewTab),
    ("A-v", Action::SplitBeside),
    ("A-s", Action::SplitBelow),
    ("A-x", Action::ClosePane),
    ("A-i", Action::MoveTabLeft),
    ("A-o", Action::MoveTabRight),
    ("A-T", Action::MovePaneToNewTab),
];

/// The rest of the global layer, which both presets have.
const GLOBAL: &[(&str, Action)] = &[
    ("prefix j", Action::NextThread),
    ("prefix k", Action::PreviousThread),
    ("prefix a", Action::NextNeedsYou),
    ("prefix A", Action::PreviousNeedsYou),
    ("prefix l", Action::LastThread),
    ("prefix w", Action::PickThread),
    ("prefix N", Action::NewThread),
    ("prefix )", Action::NextProject),
    ("prefix (", Action::PreviousProject),
    ("prefix s", Action::PickProject),
    ("prefix b", Action::ToggleSidebar),
    ("prefix o", Action::ThreadOptions),
    ("prefix F", Action::PickFile),
    ("F1", Action::Help),
    ("prefix ?", Action::Help),
    ("prefix prefix", Action::SendPrefix),
    ("prefix d", Action::Quit),
    ("prefix Left", Action::FocusPaneLeft),
    ("prefix Down", Action::FocusPaneDown),
    ("prefix Up", Action::FocusPaneUp),
    ("prefix Right", Action::FocusPaneRight),
    ("prefix Tab", Action::LastPane),
    ("prefix %", Action::SplitBeside),
    ("prefix \"", Action::SplitBelow),
    ("prefix x", Action::ClosePane),
    ("prefix z", Action::ZoomPane),
    ("prefix r", Action::ResizeMode),
    ("prefix H", Action::SwapPaneLeft),
    ("prefix J", Action::SwapPaneDown),
    ("prefix K", Action::SwapPaneUp),
    ("prefix L", Action::SwapPaneRight),
    ("prefix !", Action::MovePaneToNewTab),
    ("prefix t", Action::ToggleTerminalPane),
    ("prefix c", Action::NewTab),
    ("prefix n", Action::NextTab),
    ("prefix p", Action::PreviousTab),
    ("prefix <", Action::MoveTabLeft),
    ("prefix >", Action::MoveTabRight),
    ("prefix T", Action::RenameTab),
    ("prefix X", Action::CloseTab),
    ("prefix [", Action::CopyMode),
    ("prefix Enter", Action::CopyMode),
    ("prefix f", Action::QuickSelect),
    ("prefix E", Action::EditScrollback),
];

/// What emacs has instead of some of [`GLOBAL`]: emacs's own window keys. They take the keys of
/// Tabs 2 and 3, which the next and previous Tab still reach, and of the Thread options, which
/// move to `O`.
const EMACS_GLOBAL: &[(&str, Action)] = &[
    ("prefix 2", Action::SplitBelow),
    ("prefix 3", Action::SplitBeside),
    ("prefix 0", Action::ClosePane),
    ("prefix o", Action::NextPane),
    ("prefix O", Action::ThreadOptions),
];

/// The regions' bindings that both presets have. The composer's editing keys are its own.
const REGIONS: &[(&[Context], &str, Action)] = &[
    (
        &[Context::Sidebar, Context::Conversation, Context::Page],
        "j",
        Action::SelectNext,
    ),
    (
        &[Context::Sidebar, Context::Conversation, Context::Page],
        "k",
        Action::SelectPrevious,
    ),
    (
        &[
            Context::Sidebar,
            Context::Conversation,
            Context::Page,
            Context::Popup,
        ],
        "Down",
        Action::SelectNext,
    ),
    (
        &[
            Context::Sidebar,
            Context::Conversation,
            Context::Page,
            Context::Popup,
        ],
        "Up",
        Action::SelectPrevious,
    ),
    (
        &[
            Context::Sidebar,
            Context::Conversation,
            Context::Page,
            Context::Popup,
        ],
        "Enter",
        Action::Open,
    ),
    (&[Context::Sidebar, Context::Page], "z", Action::Fold),
    (&[Context::Sidebar], "D", Action::CloseThread),
    (&[Context::Popup], "Esc", Action::Close),
    (&[Context::Conversation], "g g", Action::SelectFirst),
    (&[Context::Conversation], "G", Action::SelectLast),
    (&[Context::Conversation], "/", Action::Find),
    (&[Context::Conversation], "y", Action::CopyItem),
    (&[Context::Conversation], "Y", Action::CopyThreadId),
    (&[Context::Conversation], "f", Action::ForkThread),
    (&[Context::Conversation], "r", Action::RewindThread),
    (&[INSERT, NORMAL, EMACS], "Enter", Action::Send),
    (&[INSERT, EMACS], "C-j", Action::Newline),
    (&[INSERT, EMACS], "S-Enter", Action::Newline),
    (
        &[Context::Conversation, INSERT, NORMAL, EMACS],
        "C-o",
        Action::ThreadOptions,
    ),
    (
        &[Context::Conversation, INSERT, NORMAL, EMACS],
        "S-Tab",
        Action::CycleMode,
    ),
    (&[INSERT, NORMAL, EMACS], "C-d", Action::QuitIfEmpty),
    (&[INSERT], "Esc", Action::NormalMode),
    (&[NORMAL], "Esc", Action::FocusConversation),
    (&[Context::Terminal], "C-\\ C-n", Action::LeaveTerminal),
];

const VIM_REGIONS: &[(&[Context], &str, Action)] = &[(
    &[
        Context::Sidebar,
        Context::Conversation,
        INSERT,
        NORMAL,
        Context::Page,
    ],
    "C-c",
    Action::Cancel,
)];

/// In emacs `C-c` starts sequences, so it can't cancel as well.
const EMACS_REGIONS: &[(&[Context], &str, Action)] = &[
    (
        &[
            Context::Sidebar,
            Context::Conversation,
            EMACS,
            Context::Page,
        ],
        "C-x o",
        Action::NextRegion,
    ),
    (
        &[
            Context::Sidebar,
            Context::Conversation,
            EMACS,
            Context::Page,
        ],
        "C-x C-c",
        Action::Quit,
    ),
    (&[Context::Conversation, EMACS], "C-c C-s", Action::StopTurn),
];

/// The preset's prefix key.
pub(super) fn prefix(preset: Preset) -> &'static str {
    match preset {
        Preset::Vim => "C-Space",
        Preset::Emacs => "C-z",
    }
}

/// The preset's bindings. A later one replaces an earlier one for the same keys.
pub(super) fn bindings(preset: Preset) -> Vec<(Context, String, Action)> {
    let mut bindings = Vec::new();
    let mut global = |keys: &str, action| bindings.push((Context::Global, keys.to_owned(), action));
    let mut all = |table: &[(&str, Action)]| {
        for (keys, action) in table {
            global(keys, *action);
        }
    };
    if preset == Preset::Vim {
        all(ALT_CHORDS);
    }
    all(GLOBAL);
    for number in 1..=9 {
        if preset == Preset::Vim {
            global(&format!("A-{number}"), Action::OpenThread(number));
        }
        global(&format!("prefix ' {number}"), Action::OpenThread(number));
        global(&format!("prefix {number}"), Action::ShowTab(number));
    }
    let own_regions = match preset {
        Preset::Vim => VIM_REGIONS,
        Preset::Emacs => {
            for (keys, action) in EMACS_GLOBAL {
                global(keys, *action);
            }
            EMACS_REGIONS
        }
    };
    for (contexts, keys, action) in REGIONS.iter().chain(own_regions) {
        for context in *contexts {
            bindings.push((*context, (*keys).to_owned(), *action));
        }
    }
    bindings
}
