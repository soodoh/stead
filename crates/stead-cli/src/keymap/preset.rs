//! The bindings each preset starts with.
//!
//! The Alt chords and most prefix forms are the owner's (#37, #52, #53, #128, #130). The spec wants
//! a prefix form for every Alt chord but doesn't name one for some Thread and Project chords. Those
//! are chosen here from what is free: `j` and `k` are the chords' own letters, `N` stands in for
//! `n`, which is the next Tab, and `(`, `)`, `w` and `'` are tmux's keys for the same moves between
//! its sessions and windows.

use stead_protocol::request::Page;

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
    ("prefix g", Action::ShowRunningWork),
    ("F1", Action::Help),
    ("prefix ?", Action::Help),
    ("prefix prefix", Action::SendPrefix),
    ("prefix d", Action::Quit),
    ("prefix S", Action::StartSteady),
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
    ("prefix u", Action::EditPending),
    ("prefix U", Action::EditNewerPending),
    ("prefix q", Action::SendOtherWay),
    ("prefix Backspace", Action::PreviousQuestion),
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

/// Contexts that share a binding.
type Contexts = &'static [Context];

const LISTS: Contexts = &[
    Context::Sidebar,
    Context::Conversation,
    Context::Page,
    Context::Diff,
];
const LISTS_AND_POPUPS: Contexts = &[
    Context::Sidebar,
    Context::Conversation,
    Context::Page,
    Context::Diff,
    Context::Popup,
];
/// The pages that have a search, filters and links.
const PAGES: Contexts = &[
    Context::OnPage(Page::Workflows),
    Context::OnPage(Page::PullRequests),
    Context::OnPage(Page::Issues),
    Context::OnPage(Page::Usage),
];
const COMPOSER: Contexts = &[INSERT, NORMAL, EMACS];
const WRITING: Contexts = &[INSERT, EMACS];
const THREAD: Contexts = &[Context::Conversation, INSERT, NORMAL, EMACS];
/// Where the Alt chords for Pending messages are. A program in a Terminal gets them, since many use
/// `A-Enter`.
const MESSAGES: Contexts = &[
    Context::Conversation,
    INSERT,
    NORMAL,
    EMACS,
    Context::Pending,
];
const PENDING: Contexts = &[Context::Pending];
const TERMINALS: Contexts = &[Context::Terminal, Context::EndedTerminal];
const RESIZE: Contexts = &[Context::Resize];
const VIM_REGIONS: Contexts = &[
    Context::Sidebar,
    Context::Conversation,
    INSERT,
    NORMAL,
    Context::Pending,
    Context::Page,
    Context::Diff,
];
const EMACS_REGIONS: Contexts = &[
    Context::Sidebar,
    Context::Conversation,
    EMACS,
    Context::Pending,
    Context::Page,
    Context::Diff,
];

/// The regions' bindings that both presets have. The composer's editing keys are its own.
const REGIONAL: &[(Contexts, &str, Action)] = &[
    (LISTS, "j", Action::SelectNext),
    (LISTS, "k", Action::SelectPrevious),
    (LISTS_AND_POPUPS, "Down", Action::SelectNext),
    (LISTS_AND_POPUPS, "Up", Action::SelectPrevious),
    (LISTS_AND_POPUPS, "Enter", Action::Open),
    (LISTS, "z", Action::Fold),
    (&[Context::Page], "Tab", Action::NextPageTab),
    (&[Context::Page], "Right", Action::NextPageTab),
    (&[Context::Page], "S-Tab", Action::PreviousPageTab),
    (&[Context::Page], "Left", Action::PreviousPageTab),
    (&[Context::Page], "e", Action::EditInEditor),
    (PAGES, "/", Action::SearchPage),
    (PAGES, "F", Action::FilterPage),
    (PAGES, "o", Action::OpenLink),
    (PAGES, "Esc", Action::Close),
    (
        &[Context::OnPage(Page::Usage)],
        "%",
        Action::ToggleUsageShow,
    ),
    (
        &[Context::OnPage(Page::Usage)],
        "t",
        Action::ToggleUsageUnit,
    ),
    (
        &[Context::OnPage(Page::Usage)],
        "m",
        Action::ToggleUsageBreakdown,
    ),
    (&[Context::Settings], "o", Action::OverrideSetting),
    (&[Context::Settings], "x", Action::ClearSetting),
    (&[Context::Settings], "a", Action::AddProfile),
    (&[Context::Settings], "r", Action::RenameProfile),
    (&[Context::Settings], "s", Action::SignIn),
    (&[Context::Diff], "g g", Action::SelectFirst),
    (&[Context::Diff], "G", Action::SelectLast),
    (&[Context::Diff], "Tab", Action::NextPageTab),
    (&[Context::Diff], "Right", Action::NextPageTab),
    (&[Context::Diff], "S-Tab", Action::PreviousPageTab),
    (&[Context::Diff], "Left", Action::PreviousPageTab),
    (&[Context::Diff], "P", Action::OpenDiffInPager),
    (&[Context::Diff], "Esc", Action::Close),
    (&[Context::Sidebar], "p", Action::PinThread),
    (&[Context::Sidebar], "r", Action::RenameThread),
    (&[Context::Sidebar], "R", Action::RegenerateThreadTitle),
    (&[Context::Sidebar], "a", Action::ArchiveThread),
    (&[Context::Sidebar], "Y", Action::CopyThreadId),
    (&[Context::Sidebar], "D", Action::ArchiveOrDeleteThread),
    (&[Context::Popup], "Esc", Action::Close),
    (&[Context::Conversation], "g g", Action::SelectFirst),
    (&[Context::Conversation], "G", Action::SelectLast),
    (&[Context::Conversation], "/", Action::Find),
    (&[Context::Conversation], "n", Action::FindNext),
    (&[Context::Conversation], "N", Action::FindPrevious),
    (&[Context::Conversation], "O", Action::OpenAll),
    (&[Context::Conversation], "o", Action::Peek),
    (&[Context::Conversation], "+", Action::MoreOutputLines),
    (&[Context::Conversation], "-", Action::FewerOutputLines),
    (&[Context::Conversation], "h", Action::LeaveSubagent),
    (&[Context::Conversation], "x", Action::StopSubagent),
    (&[Context::Conversation], "b", Action::BackgroundSubagent),
    (&[Context::Conversation], "s", Action::SteerSubagent),
    (&[Context::Conversation], "y", Action::CopyItem),
    (&[Context::Conversation], "Y", Action::CopyThreadId),
    (&[Context::Conversation], "f", Action::ForkThread),
    (&[Context::Conversation], "r", Action::RewindThread),
    (&[Context::Conversation], "e", Action::EditFromHere),
    (&[Context::Conversation], "Left", Action::PreviousQuestion),
    (&[NORMAL, Context::Pending], "y", Action::Approve),
    (&[NORMAL, Context::Pending], "Y", Action::AlwaysAllow),
    (&[NORMAL, Context::Pending], "n", Action::Deny),
    (THREAD, "Tab", Action::SkipQuestion),
    (THREAD, "C-g", Action::DismissQuestion),
    (COMPOSER, "Enter", Action::Send),
    (MESSAGES, "A-Enter", Action::SendOtherWay),
    (MESSAGES, "C-Enter", Action::SendOtherWay),
    (MESSAGES, "A-Up", Action::EditPending),
    (MESSAGES, "A-Down", Action::EditNewerPending),
    (&[NORMAL], "Q", Action::SelectPending),
    (PENDING, "j", Action::SelectNext),
    (PENDING, "k", Action::SelectPrevious),
    (PENDING, "Down", Action::SelectNext),
    (PENDING, "Up", Action::SelectPrevious),
    (PENDING, "g g", Action::SelectFirst),
    (PENDING, "G", Action::SelectLast),
    (PENDING, "e", Action::EditMessage),
    (PENDING, "Enter", Action::EditMessage),
    (PENDING, "d", Action::CancelMessage),
    (PENDING, "J", Action::MoveMessageDown),
    (PENDING, "K", Action::MoveMessageUp),
    (PENDING, "!", Action::SendMessageNow),
    (PENDING, "i", Action::FocusComposer),
    (PENDING, "Esc", Action::FocusComposer),
    (WRITING, "C-j", Action::Newline),
    (WRITING, "S-Enter", Action::Newline),
    (THREAD, "C-o", Action::ThreadOptions),
    (THREAD, "S-Tab", Action::CycleMode),
    (COMPOSER, "C-d", Action::QuitIfEmpty),
    (COMPOSER, "C-v", Action::PasteClipboard),
    (&[NORMAL], "g x", Action::OpenChip),
    (&[INSERT], "Esc", Action::NormalMode),
    (&[NORMAL], "Esc", Action::FocusConversation),
    (TERMINALS, "C-\\ C-n", Action::LeaveTerminal),
    (&[Context::EndedTerminal], "R", Action::RestartTerminal),
    (&[Context::EndedTerminal], "Enter", Action::RestartTerminal),
    (&[Context::EndedTerminal], "x", Action::CloseTerminal),
    (RESIZE, "h", Action::ResizeLeft),
    (RESIZE, "j", Action::ResizeDown),
    (RESIZE, "k", Action::ResizeUp),
    (RESIZE, "l", Action::ResizeRight),
    (RESIZE, "H", Action::ResizeLeftBy5),
    (RESIZE, "J", Action::ResizeDownBy5),
    (RESIZE, "K", Action::ResizeUpBy5),
    (RESIZE, "L", Action::ResizeRightBy5),
    (RESIZE, "Esc", Action::LeaveResizeMode),
    (RESIZE, "Enter", Action::LeaveResizeMode),
];

/// `C-w w` is vim's own key for the next window. In INSERT, `C-w` is for editing.
const VIM_REGIONAL: &[(Contexts, &str, Action)] = &[
    (VIM_REGIONS, "C-c", Action::Cancel),
    (&[Context::Conversation], "i", Action::FocusComposer),
    (&[Context::Conversation], "Space y", Action::ImplementPlan),
    (
        &[Context::Conversation],
        "Space a",
        Action::ConversationSettings,
    ),
    (&[Context::Page], "L", Action::NextPageTab),
    (&[Context::Page], "H", Action::PreviousPageTab),
    (&[Context::Diff], "L", Action::NextPageTab),
    (&[Context::Diff], "H", Action::PreviousPageTab),
    (
        &[
            Context::Sidebar,
            Context::Conversation,
            NORMAL,
            Context::Pending,
            Context::Page,
            Context::Diff,
        ],
        "C-w w",
        Action::NextRegion,
    ),
];

/// In emacs `C-c` starts sequences (#52), so it can't cancel as well. `C-c C-s` is the prototype's
/// key to stop a Turn (#37), and `C-c y` and `C-c a` are vim's `Space y` and `Space a`.
const EMACS_REGIONAL: &[(Contexts, &str, Action)] = &[
    (EMACS_REGIONS, "C-x o", Action::NextRegion),
    (EMACS_REGIONS, "C-x C-c", Action::Quit),
    (&[Context::Conversation, EMACS], "C-c C-s", Action::StopTurn),
    (
        &[Context::Conversation, EMACS],
        "C-c y",
        Action::ImplementPlan,
    ),
    (
        &[Context::Conversation, EMACS],
        "C-c a",
        Action::ConversationSettings,
    ),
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
    let (alt_chords, own_global, own_regional) = match preset {
        Preset::Vim => (ALT_CHORDS, &[][..], VIM_REGIONAL),
        Preset::Emacs => (&[][..], EMACS_GLOBAL, EMACS_REGIONAL),
    };
    let mut global: Vec<(String, Action)> = Vec::new();
    global.extend(alt_chords.iter().chain(GLOBAL).map(owned));
    for number in 1..=9 {
        if preset == Preset::Vim {
            global.push((format!("A-{number}"), Action::OpenThread(number)));
        }
        global.push((format!("prefix ' {number}"), Action::OpenThread(number)));
        global.push((format!("prefix {number}"), Action::ShowTab(number)));
    }
    global.extend(own_global.iter().map(owned));

    let regional = REGIONAL.iter().chain(own_regional);
    let regional = regional.flat_map(|(contexts, keys, action)| {
        contexts
            .iter()
            .map(|context| (*context, (*keys).to_owned(), *action))
    });
    global
        .into_iter()
        .map(|(keys, action)| (Context::Global, keys, action))
        .chain(regional)
        .collect()
}

fn owned((keys, action): &(&str, Action)) -> (String, Action) {
    ((*keys).to_owned(), *action)
}
